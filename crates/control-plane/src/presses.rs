//! Buttons that people press on GitHub.
//!
//! Each comes once from the webhook, if that works. What GitHub has sent is
//! also read back every few minutes, so one that was missed is only late. A
//! press that has been dealt with is noted for a day, so it counts once.

use ::github::Repository;
use links::Refused;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::files::source_key;
use crate::github::{Hub, blocking};
use crate::look;
use crate::show::{AGAIN, CANCEL};
use crate::store::{before_now, now};
use crate::{Platform, Result};

/// How far back to look for those that were missed.
const MISSED_SECONDS: u64 = 3600;
const NOTED_SECONDS: u64 = 24 * 3600;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Press {
    /// GitHub's, the same however often it's sent.
    id: String,
    login: String,
    user: u64,
    on: On,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum On {
    /// GitHub's own "Re-run", which is for all that didn't succeed.
    Commit(String),
    /// One of our checks, by our name for it.
    Check { name: String, button: String },
}

/// Whether an event is someone pressing a button.
pub fn is_press(event: &str, action: Option<&str>) -> bool {
    matches!(
        (event, action),
        ("check_run", Some("requested_action" | "rerequested"))
            | ("check_suite", Some("rerequested"))
    )
}

/// The repository, and what was pressed there.
pub fn read(id: &str, event: &str, sent: &Value) -> Option<(u64, Press)> {
    let text = |value: &Value| value.as_str().map(String::from);
    let on = match (event, sent["action"].as_str()?) {
        ("check_suite", "rerequested") => On::Commit(text(&sent["check_suite"]["head_sha"])?),
        ("check_run", action) => On::Check {
            name: text(&sent["check_run"]["external_id"])?,
            button: match action {
                "requested_action" => text(&sent["requested_action"]["identifier"])?,
                "rerequested" => AGAIN.identifier.into(),
                _ => return None,
            },
        },
        _ => return None,
    };
    let press = Press {
        id: id.into(),
        login: text(&sent["sender"]["login"])?,
        user: sent["sender"]["id"].as_u64()?,
        on,
    };
    Some((sent["repository"]["id"].as_u64()?, press))
}

/// Finds presses in GitHub's record of what it sent.
pub async fn missed(platform: &Platform, hub: &Hub) -> Result<()> {
    let (app, since) = (hub.app.clone(), before_now(MISSED_SECONDS));
    let sent = match blocking(move || app.deliveries(&since)).await? {
        Ok(sent) => sent,
        Err(why) => return later(why),
    };
    for one in sent {
        let ours = |id: &u64| hub.installed.repositories.iter().any(|r| r.id == *id);
        let Some(repository) = one.repository_id.filter(ours) else {
            continue;
        };
        if !is_press(&one.event, one.action.as_deref())
            || is_noted(platform, repository, &one.guid).await?
        {
            continue;
        }
        let app = hub.app.clone();
        let sent = match blocking(move || app.delivered(one.id)).await? {
            Ok(sent) => sent,
            Err(why) => return later(why),
        };
        if let Some((from, press)) = read(&one.guid, &one.event, &sent)
            && from == repository
        {
            let message = json!({ "repository": repository, "press": press });
            platform.queue_look(repository, &message).await?;
        }
    }
    Ok(())
}

fn later(why: Refused) -> Result<()> {
    println!("GitHub can't say what it sent: {}", String::from(why));
    Ok(())
}

fn note(id: &str) -> String {
    format!("PRESS#{id}")
}

async fn is_noted(platform: &Platform, repository: u64, id: &str) -> Result<bool> {
    let noted: Vec<(String, String)> = platform.notes(repository, &note(id)).await?;
    Ok(!noted.is_empty())
}

/// Does what a button is for, if whoever pressed it may push to the
/// repository.
pub async fn act(
    platform: &Platform,
    hub: &Hub,
    repository: &Repository,
    press: Press,
) -> Result<()> {
    if is_noted(platform, repository.id, &press.id).await? {
        return Ok(());
    }
    let token = match hub.token(repository).await? {
        Ok(token) => token,
        Err(why) => return later(why),
    };
    let (login, user) = (press.login.clone(), press.user);
    let may = match blocking(move || token.can_write(&login, user)).await? {
        Ok(may) => may,
        // Read back from GitHub's record, it comes again.
        Err(why @ Refused::ForNow(_)) => return later(why),
        // Someone that it doesn't know.
        Err(Refused::Final(_)) => false,
    };
    let (id, by) = (repository.id, format!("{} on GitHub", press.login));
    if may {
        let mut looks = false;
        match &press.on {
            On::Commit(head) => {
                let runs: Vec<(String, Value)> =
                    platform.notes(id, &format!("COMMIT#{head}#")).await?;
                for (run, _) in runs {
                    again(platform, id, &run, None, &by).await?;
                }
                looks = look::again(platform, id, |_, seen| seen.head == *head, &by).await?;
            }
            On::Check { name, button } => match name.split_once('/') {
                Some(("pipe", _)) => {
                    let named = |target: &str, _: &look::Seen| look::check_id(target) == *name;
                    looks = look::again(platform, id, named, &by).await?;
                }
                Some((run, job)) if *button == CANCEL.identifier => {
                    if is_ours(platform, id, run).await?.is_some() {
                        let message = json!({ "run": run, "cancel": by, "job": job });
                        platform.tell_scheduler(message).await?;
                    }
                }
                Some((run, job)) if *button == AGAIN.identifier => {
                    again(platform, id, run, Some(job), &by).await?;
                }
                _ => {}
            },
        }
        if looks {
            platform.tell_github(id, None).await?;
        }
    } else {
        println!("{by} may not do that to {}", repository.full_name);
    }
    // Last: to do any of it twice changes nothing.
    platform.note(id, &note(&press.id), &now()).await?;
    let noted: Vec<(String, String)> = platform.notes(id, "PRESS#").await?;
    let old = before_now(NOTED_SECONDS);
    for (press, _) in noted.iter().filter(|(_, when)| *when < old) {
        platform.forget(id, &note(press)).await?;
    }
    Ok(())
}

/// The source of a run, if it came from this repository.
async fn is_ours(platform: &Platform, repository: u64, run: &str) -> Result<Option<String>> {
    let run = platform.run(run).await?.map(|(run, _)| run);
    let ours = run.filter(|run| {
        let origin = run.origin.as_ref();
        origin.is_some_and(|origin| origin.repository == repository)
    });
    Ok(ours.map(|run| run.source))
}

/// Has a run's jobs that didn't succeed run again, or one of them.
async fn again(
    platform: &Platform,
    repository: u64,
    run: &str,
    job: Option<&str>,
    by: &str,
) -> Result<()> {
    let Some(source) = is_ours(platform, repository, run).await? else {
        return Ok(());
    };
    if !platform.is_there(source_key(&source)).await? {
        println!("{run} can't run again, as its source has been deleted");
        return Ok(());
    }
    let message = json!({ "run": run, "again": by, "job": job });
    platform.tell_scheduler(message).await
}
