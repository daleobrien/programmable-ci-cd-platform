//! Showing on GitHub how things go, as checks on a commit.
//!
//! What was last shown is noted, so that GitHub is only told what is new. If
//! it can't be told for now, it is the next time that anyone looks. No run
//! waits for that.

use std::collections::BTreeMap;

use ::github::{Button, Check, Conclusion, Repository, State, Token};
use aws_sdk_cloudwatchlogs::operation::get_log_events::GetLogEventsError;
use links::Refused;
use pipeline_ir::Id;
use serde::{Deserialize, Serialize};

use crate::github::{Hub, blocking};
use crate::worker::stream;
use crate::{Job, JobStatus, Platform, Result, Run, RunStatus, aws, hash};

pub const CANCEL: Button = Button {
    label: "Cancel",
    description: "Stop this job",
    identifier: "cancel",
};
pub const AGAIN: Button = Button {
    label: "Run again",
    description: "Run this again, and what needed it",
    identifier: "again",
};

/// Of a log, in characters. GitHub takes 65,535.
const MOST_LOG: usize = 60_000;
const MOST_LINES: i32 = 2000;

/// A check that is there, and what it last said.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    id: u64,
    /// A hash of it.
    what: String,
    over: bool,
}

/// Shows things on one repository.
pub struct Board<'a> {
    platform: &'a Platform,
    hub: &'a Hub,
    repository: &'a Repository,
    /// Asked for once there is something to say.
    token: Option<Token>,
    /// The checks that were there already, on the commit that this is about.
    there: Option<Vec<(u64, String)>>,
}

impl<'a> Board<'a> {
    pub fn new(platform: &'a Platform, hub: &'a Hub, repository: &'a Repository) -> Self {
        Self {
            platform,
            hub,
            repository,
            token: None,
            there: None,
        }
    }

    /// Shows a check, if it says anything new. `log` is the run and job whose
    /// log goes with it. False if GitHub can't be told for now.
    pub async fn show(
        &mut self,
        last: &mut Option<Shown>,
        mut check: Check,
        log: Option<(&str, &Id)>,
    ) -> Result<bool> {
        let what = hash(&[&serde_json::to_string(&check)?]);
        if last.as_ref().is_some_and(|last| last.what == what) {
            return Ok(true);
        }
        if let Some((run, job)) = log {
            check.text = self.platform.end_of_log(run, job).await?;
        }
        let over = check.is_over();
        // Something that has begun again gets a new one, which GitHub shows in
        // place of the old.
        let same = last.as_ref().filter(|last| over || !last.over);
        let (first, same) = (last.is_none(), same.map(|last| last.id));
        match self.tell(check, first, same).await? {
            Ok(id) => {
                *last = Some(Shown { id, what, over });
                Ok(true)
            }
            Err(Refused::ForNow(why)) => {
                println!("GitHub can't be told for now: {why}");
                Ok(false)
            }
            // It would only say the same again.
            Err(Refused::Final(why)) => {
                println!("GitHub won't show a check: {why}");
                let id = same.unwrap_or_default();
                *last = Some(Shown { id, what, over });
                Ok(true)
            }
        }
    }

    async fn tell(
        &mut self,
        check: Check,
        first: bool,
        mut same: Option<u64>,
    ) -> Result<::github::Result<u64>> {
        let token = match &self.token {
            Some(token) => token.clone(),
            None => match self.hub.token(self.repository).await? {
                Ok(token) => self.token.insert(token).clone(),
                Err(why) => return Ok(Err(why)),
            },
        };
        // It may have been made, and then not noted.
        if first {
            if self.there.is_none() {
                let (token, head) = (token.clone(), check.head.clone());
                match blocking(move || token.checks(&head)).await? {
                    Ok(there) => self.there = Some(there),
                    Err(why) => return Ok(Err(why)),
                }
            }
            let there = self.there.iter().flatten();
            let there = there.filter(|(_, name)| *name == check.external_id);
            same = there.map(|(id, _)| *id).max();
        }
        blocking(move || match same {
            Some(id) => token.update_check(id, &check).map(|()| id),
            None => token.create_check(&check),
        })
        .await
    }
}

/// Shows how every job of a run is going.
pub async fn run(
    platform: &Platform,
    hub: &Hub,
    repository: &Repository,
    run: &Run,
    jobs: &BTreeMap<Id, Job>,
) -> Result<()> {
    let origin = run.origin.as_ref();
    let Some(origin) = origin.filter(|o| o.repository == repository.id) else {
        return Ok(());
    };
    let name = commit_note(&origin.head, &run.id);
    let there = platform.notes(repository.id, &name).await?.pop();
    let mut shown: BTreeMap<String, Shown> = there.map(|(_, shown)| shown).unwrap_or_default();
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let mut board = Board::new(platform, hub, repository);
    let mut all = true;
    let mut news = false;
    for (id, job) in jobs {
        let may_fail = pipeline.jobs[id].allow_failure;
        let check = check(run, &origin.head, id, job, may_fail);
        let log = (job.status == JobStatus::Failed).then_some((run.id.as_str(), id));
        let mut last = shown.get(id.as_str()).cloned();
        let before = last.as_ref().map(|last| last.what.clone());
        all &= board.show(&mut last, check, log).await?;
        if let Some(last) = last.filter(|last| Some(&last.what) != before.as_ref()) {
            news = true;
            shown.insert(id.to_string(), last);
        }
    }
    if news {
        platform.note(repository.id, &name, &shown).await?;
    }
    let open = format!("OPEN#{}", run.id);
    if run.status != RunStatus::Active && all {
        platform.forget(repository.id, &open).await
    } else if news || !all {
        platform.note(repository.id, &open, &true).await
    } else {
        Ok(())
    }
}

/// Where the checks of a run are noted, to be found by its commit.
pub fn commit_note(head: &str, run: &str) -> String {
    format!("COMMIT#{head}#{run}")
}

fn check(run: &Run, head: &str, id: &Id, job: &Job, may_fail: bool) -> Check {
    let why = job.reason.clone().filter(|why| !why.is_empty());
    let or = |other: &str| why.clone().unwrap_or_else(|| other.into());
    let machine = || {
        let kind = job.machine.as_deref()?;
        Some(format!("on {kind}, {}", job.market.as_deref()?))
    };
    let (state, title) = match job.status {
        JobStatus::Pending => (State::Queued, "Waiting".into()),
        JobStatus::Dispatched | JobStatus::Running if job.stopping => {
            (State::InProgress, "Stopping".into())
        }
        JobStatus::Dispatched => (State::InProgress, "Starting a machine".into()),
        JobStatus::Running => {
            let machine = machine().unwrap_or_default();
            (
                State::InProgress,
                format!("Running {machine}").trim_end().into(),
            )
        }
        JobStatus::Succeeded => (State::Over(Conclusion::Success), "Succeeded".into()),
        // GitHub would otherwise say that the commit is bad.
        JobStatus::Failed if may_fail => {
            let title = format!("Failed, which it may: {}", or("no reason was given"));
            (State::Over(Conclusion::Neutral), title)
        }
        JobStatus::Failed => (State::Over(Conclusion::Failure), or("Failed")),
        JobStatus::Skipped => (State::Over(Conclusion::Skipped), or("Skipped")),
        JobStatus::Cancelled => (State::Over(Conclusion::Cancelled), or("Cancelled")),
    };
    let button = match job.status {
        JobStatus::Pending | JobStatus::Dispatched | JobStatus::Running => {
            (!job.stopping).then_some(CANCEL)
        }
        JobStatus::Failed | JobStatus::Cancelled => Some(AGAIN),
        JobStatus::Succeeded | JobStatus::Skipped => None,
    };
    let mut summary = format!("Run `{}`", run.id);
    if let Some(attempt) = job.attempt.filter(|n| *n > 1) {
        summary += &format!(", attempt {attempt}");
    }
    if let Some(machine) = machine() {
        summary += &format!(", {machine}");
    }
    let of = run.origin.as_ref().and_then(|o| o.pull_request);
    Check {
        name: named(&format!("{} / {id}", run.pipeline), of),
        head: head.into(),
        external_id: format!("{}/{id}", run.id),
        state,
        title,
        summary,
        text: None,
        button,
        started: job.started.clone(),
        ended: job.ended.clone(),
    }
}

/// A commit can be pushed, and be in a pull request too. Each has results.
pub fn named(name: &str, pull_request: Option<u64>) -> String {
    match pull_request {
        Some(_) => format!("{name} (pull request)"),
        None => name.into(),
    }
}

/// Text as it is, whatever is in it: none of it is Markdown, or mentions
/// anyone.
pub fn as_it_is(text: &str) -> String {
    let text = plain(text);
    let mut longest = 2;
    let mut here = 0;
    for c in text.chars() {
        here = if c == '`' { here + 1 } else { 0 };
        longest = longest.max(here);
    }
    let fence = "`".repeat(longest + 1);
    format!("{fence}\n{}\n{fence}", text.trim_end())
}

/// Without what colours a terminal, or moves about in it.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                while chars.next_if(|c| !('@'..='~').contains(c)).is_some() {}
                chars.next();
            }
        } else if matches!(c, '\n' | '\t') || !c.is_control() {
            out.push(c);
        }
    }
    out
}

impl Platform {
    /// The last that a job printed, as Markdown. Nothing, if it printed none.
    pub(crate) async fn end_of_log(&self, run: &str, job: &Id) -> Result<Option<String>> {
        let get = self.logs.get_log_events().start_from_head(false);
        let got = get
            .log_group_name(&self.settings.job_logs)
            .log_stream_name(stream(run, job))
            .limit(MOST_LINES)
            .send()
            .await;
        let got = match got {
            Ok(got) => got,
            Err(e) => match e.as_service_error() {
                Some(GetLogEventsError::ResourceNotFoundException(_)) => return Ok(None),
                _ => return Err(aws(e)),
            },
        };
        let mut left = MOST_LOG;
        let mut lines: Vec<&str> = Vec::new();
        for line in got.events().iter().rev().filter_map(|e| e.message()) {
            let Some(rest) = left.checked_sub(line.chars().count() + 1) else {
                break;
            };
            left = rest;
            lines.push(line);
        }
        lines.reverse();
        Ok((!lines.is_empty())
            .then(|| format!("The end of its log:\n\n{}", as_it_is(&lines.join("\n")))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_cannot_be_anything_but_text() {
        let log = "\u{1b}[1;31mred\u{1b}[0m @someone\r\n````\n<img src=x>\u{7}";
        let expect = "`````\nred @someone\n````\n<img src=x>\n`````";
        assert_eq!(as_it_is(log), expect);
        assert_eq!(as_it_is("a"), "```\na\n```");
        assert_eq!(as_it_is("\u{1b}["), "```\n\n```");
    }
}
