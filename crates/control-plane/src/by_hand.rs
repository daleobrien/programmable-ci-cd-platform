//! Starting a pipeline by hand, from our pages.
//!
//! The function that serves those can be called by anyone, so it only asks,
//! through a queue. Someone names a branch first. This asks GitHub for its
//! commit, works out which pipelines that has, and notes them as an offer.
//! What is started is then one of those, at that commit, so it's what the
//! person was shown and never something that they sent.

use std::collections::BTreeMap;

use ::github::Repository;
use links::Refused;
use pipeline_ir::{Pipeline, Trigger};
use serde::{Deserialize, Serialize};

use crate::evaluate::{Answer, evaluate};
use crate::github::{Hub, blocking, project};
use crate::look::{Wanted, now_or_later, submit};
use crate::store::{Happened, Origin, before_now, now};
use crate::{Platform, Result, hash};

/// How long something can be started from an offer, and is noted.
const KEPT_SECONDS: u64 = 24 * 3600;

/// What the pages ask for.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ByHand {
    /// What a branch has that can be started. With no name, the default one.
    Offer {
        offer: String,
        branch: String,
        by: String,
    },
    Start {
        offer: String,
        pipeline: String,
        parameters: BTreeMap<String, String>,
        by: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Offer {
    asked: String,
    /// Nothing until GitHub has said which is the default.
    pub branch: String,
    /// The branch's newest, when it was asked for.
    pub commit: Option<String>,
    /// Whether that was on the default branch, as GitHub said then.
    trusted: bool,
    pub stage: Stage,
    /// Runs that couldn't be started, with why.
    #[serde(default)]
    pub refused: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    /// Perhaps while a machine works it out, in this run.
    Looking(Option<String>),
    /// With the run that couldn't work it out, if that's why.
    Trouble(String, Option<String>),
    Ready {
        source: String,
        /// The digest of each, by its name.
        pipelines: BTreeMap<String, String>,
    },
}

fn note(offer: &str) -> String {
    format!("OFFER#{offer}")
}

/// The run that starting this makes. Pressing twice makes one.
pub(crate) fn run_id(
    repository: u64,
    offer: &str,
    pipeline: &str,
    parameters: &BTreeMap<String, String>,
) -> String {
    let number = repository.to_string();
    let given = parameters.iter();
    let given = given.flat_map(|(name, value)| [name.as_str(), value.as_str()]);
    let first = ["by hand", number.as_str(), offer, pipeline];
    let parts: Vec<&str> = first.into_iter().chain(given).collect();
    hash(&parts)[..32].into()
}

impl Platform {
    pub(crate) async fn offer(&self, repository: u64, id: &str) -> Result<Option<Offer>> {
        let there: Vec<(String, Offer)> = self.notes(repository, &note(id)).await?;
        let whole = there.into_iter().find(|(rest, _)| rest.is_empty());
        Ok(whole.map(|(_, offer)| offer))
    }
}

pub(crate) async fn act(
    platform: &Platform,
    hub: &Hub,
    repository: &Repository,
    asked: ByHand,
) -> Result<()> {
    match asked {
        ByHand::Offer { offer, branch, by } => {
            // Told twice, it's the same one.
            if platform.offer(repository.id, &offer).await?.is_some() {
                return Ok(());
            }
            println!("{by} asked what {} has to start", repository.full_name);
            let new = Offer {
                asked: now(),
                branch,
                commit: None,
                trusted: false,
                stage: Stage::Looking(None),
                refused: BTreeMap::new(),
            };
            work_out(platform, hub, repository, &offer, new).await
        }
        ByHand::Start {
            offer,
            pipeline,
            parameters,
            by,
        } => {
            let Some(mut there) = platform.offer(repository.id, &offer).await? else {
                return Ok(());
            };
            let run = run_id(repository.id, &offer, &pipeline, &parameters);
            let wrong = start(
                platform,
                repository,
                &there,
                &run,
                &pipeline,
                &parameters,
                by,
            );
            let wrong = wrong.await?;
            if !wrong.is_empty() {
                there.refused.insert(run, wrong);
                platform.note(repository.id, &note(&offer), &there).await?;
            }
            Ok(())
        }
    }
}

async fn start(
    platform: &Platform,
    repository: &Repository,
    offer: &Offer,
    run: &str,
    pipeline: &str,
    parameters: &BTreeMap<String, String>,
    by: String,
) -> Result<Vec<String>> {
    let settings = platform.repository(repository.id).await?;
    // It may have been turned off since.
    if !settings.enabled {
        return Ok(vec![OFF.into()]);
    }
    let (Stage::Ready { source, pipelines }, Some(commit)) = (&offer.stage, &offer.commit) else {
        return Ok(vec!["there is nothing to start yet".into()]);
    };
    let Some(digest) = pipelines.get(pipeline) else {
        return Ok(vec![format!("there is no pipeline '{pipeline}' to start")]);
    };
    if offer.asked < before_now(KEPT_SECONDS) {
        return Ok(vec![
            "that was too long ago; choose the branch again".into(),
        ]);
    }
    let pipeline = platform.load_pipeline(digest).await?;
    let wanted = Wanted {
        run: run.into(),
        commit,
        source,
        branch: &offer.branch,
        parameters,
        by,
        origin: Origin {
            repository: repository.id,
            head: commit.clone(),
            event: Happened::Manual,
            pull_request: None,
            trusted: offer.trusted,
        },
    };
    submit(platform, repository, &settings, wanted, &pipeline).await
}

const OFF: &str = "this repository is turned off here";

/// Goes on with offers that had to wait, and forgets old ones.
pub(crate) async fn go_on(platform: &Platform, hub: &Hub, repository: &Repository) -> Result<()> {
    let old = before_now(KEPT_SECONDS);
    for (id, offer) in platform.notes::<Offer>(repository.id, "OFFER#").await? {
        if offer.asked < old {
            platform.forget(repository.id, &note(&id)).await?;
        } else if matches!(offer.stage, Stage::Looking(_)) {
            work_out(platform, hub, repository, &id, offer).await?;
        }
    }
    Ok(())
}

async fn work_out(
    platform: &Platform,
    hub: &Hub,
    repository: &Repository,
    id: &str,
    mut offer: Offer,
) -> Result<()> {
    offer.stage = stage(platform, hub, repository, &mut offer).await?;
    platform.note(repository.id, &note(id), &offer).await
}

async fn stage(
    platform: &Platform,
    hub: &Hub,
    repository: &Repository,
    offer: &mut Offer,
) -> Result<Stage> {
    let trouble = |why: &str| Ok(Stage::Trouble(why.into(), None));
    // The next look asks again.
    let later = || Ok(Stage::Looking(None));
    if !platform.repository(repository.id).await?.enabled {
        return trouble(OFF);
    }
    if offer.commit.is_none() {
        let Some(token) = now_or_later(hub.token(repository).await?)? else {
            return later();
        };
        let wanted = offer.branch.clone();
        let found = blocking(move || {
            let default = token.default_branch()?;
            let name = match wanted.is_empty() {
                true => default.clone(),
                false => wanted,
            };
            let there = token.branches()?.into_iter().find(|b| b.name == name);
            Ok((name == default, name, there))
        });
        let Some((trusted, name, there)) = now_or_later(found.await?)? else {
            return later();
        };
        offer.branch = name;
        offer.trusted = trusted;
        match there {
            Some(branch) => offer.commit = Some(branch.commit),
            None => return trouble("there is no such branch"),
        }
    }
    let commit = offer.commit.clone().unwrap_or_default();
    let fetched = match hub.fetch(platform, repository, &commit).await? {
        Ok(fetched) => fetched,
        Err(Refused::ForNow(_)) => return later(),
        Err(Refused::Final(why)) => {
            return trouble(&format!("GitHub didn't give its source: {why}"));
        }
    };
    let Some(pipe) = &fetched.pipe else {
        return trouble("this branch has no .pipe folder");
    };
    let origin = Origin {
        repository: repository.id,
        head: commit.clone(),
        event: Happened::Evaluate,
        pull_request: None,
        trusted: false,
    };
    let project = project(repository);
    let all = match evaluate(platform, origin, &project, &commit, pipe).await? {
        Answer::Waiting(run) => return Ok(Stage::Looking(Some(run))),
        Answer::Failed { run, reason } => return Ok(Stage::Trouble(reason, Some(run))),
        Answer::Mistakes(why) => return trouble(&why),
        Answer::Known(all) => all,
    };
    let mut pipelines = BTreeMap::new();
    for pipeline in all.iter().filter(|p| by_hand(p)) {
        let digest = pipeline_ir::digest(pipeline);
        platform.store_pipeline(&digest, pipeline).await?;
        pipelines.insert(pipeline.name.to_string(), digest);
    }
    match pipelines.is_empty() {
        true => {
            trouble("none of its pipelines can be started by hand; one that can calls on_request")
        }
        false => Ok(Stage::Ready {
            source: fetched.source,
            pipelines,
        }),
    }
}

fn by_hand(pipeline: &Pipeline) -> bool {
    let mut triggers = pipeline.triggers.iter();
    triggers.any(|trigger| matches!(trigger, Trigger::Manual {}))
}
