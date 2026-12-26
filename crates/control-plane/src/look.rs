//! Looking at a repository on GitHub, and starting what is new there.
//!
//! What was last seen of each branch and pull request is noted. One that has
//! another commit now is dealt with, and then noted as done. If this stops
//! part way, the next look goes on from there: a run's ID comes from what
//! started it, so doing it twice starts one run.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use ::github::{Merge, Repository as Named, Token};
use links::Refused;
use pipeline_ir::{Id, Pipeline, Source, Trigger};
use serde::{Deserialize, Serialize};

use crate::evaluate::{Answer, evaluate};
use crate::github::{Fetched, Hub, blocking, project};
use crate::store::{Happened, Origin, group_key, now};
use crate::{Limits, Platform, Priority, Repository, Result, Run, RunStatus, check, hash};

/// Leaves time to finish what was begun, before the function's own limit.
const LONG_ENOUGH: Duration = Duration::from_secs(120);

/// Questions about whether a pull request can be merged, before leaving it to
/// the next look.
const TRIES: u32 = 5;

/// A branch, or a pull request.
#[derive(Clone, Debug)]
struct Target {
    /// What it's noted under.
    name: String,
    head: String,
    branch: String,
    pull_request: Option<u64>,
}

/// What came of the commit that was last seen there.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Seen {
    head: String,
    /// The one to run: for a pull request, what it would be if merged. That
    /// changes with the branch it's for, so it is settled once.
    commit: Option<String>,
    done: bool,
    /// Why it started less than it should have.
    #[serde(default)]
    trouble: Option<String>,
}

pub(crate) async fn look(platform: &Platform, hub: &Hub, repository: &Named) -> Result<()> {
    let settings = platform.repository(repository.id).await?;
    // What arrives meanwhile is found when that's over, the newest only.
    if !settings.enabled || platform.is_paused().await? {
        return Ok(());
    }
    let Some(token) = now_or_later(hub.token(repository).await?)? else {
        return Ok(());
    };
    let asked = token.clone();
    let found = blocking(move || Ok((asked.branches()?, asked.pull_requests()?)));
    let Some((branches, pulls)) = now_or_later(found.await?)? else {
        return Ok(());
    };
    let branches = branches.into_iter().map(|branch| Target {
        name: format!("REF#branch {}", branch.name),
        head: branch.commit,
        branch: branch.name,
        pull_request: None,
    });
    // Anyone can make a fork, so what is in one is never run.
    let pulls = pulls.into_iter().filter(|pull| !pull.from_fork);
    let pulls = pulls.map(|pull| Target {
        name: format!("REF#pull request {}", pull.number),
        head: pull.head,
        branch: String::new(),
        pull_request: Some(pull.number),
    });
    let targets: Vec<Target> = branches.chain(pulls).collect();

    let id = repository.id;
    let seen: BTreeMap<String, Seen> = platform.notes(id, "REF#").await?.into_iter().collect();
    let names: BTreeSet<&str> = targets.iter().map(|t| t.name.as_str()).collect();
    for name in seen.keys().map(|name| format!("REF#{name}")) {
        if !names.contains(name.as_str()) {
            platform.forget(id, &name).await?;
        }
    }
    let looked: Vec<(String, String)> = platform.notes(id, "LOOKED").await?;
    // What was there before we were isn't news.
    if looked.is_empty() {
        for target in targets {
            let seen = Seen {
                head: target.head,
                commit: None,
                done: true,
                trouble: None,
            };
            platform.note(id, &target.name, &seen).await?;
        }
        return platform.note(id, "LOOKED", &now()).await;
    }

    let began = Instant::now();
    for target in targets {
        let before = target.name.strip_prefix("REF#");
        let before = before.and_then(|name| seen.get(name));
        let before = before.filter(|seen| seen.head == target.head);
        if before.is_some_and(|seen| seen.done) {
            continue;
        }
        if began.elapsed() > LONG_ENOUGH {
            return platform.tell_github(id, None).await;
        }
        let new = New {
            platform,
            hub,
            repository,
            settings: &settings,
            token: &token,
        };
        new.start(target, before.and_then(|seen| seen.commit.clone()))
            .await?;
    }
    Ok(())
}

/// Nothing, if GitHub can't say for now: the next look asks again.
fn now_or_later<T>(asked: ::github::Result<T>) -> Result<Option<T>> {
    match asked {
        Ok(answer) => Ok(Some(answer)),
        Err(Refused::ForNow(why)) => {
            println!("GitHub can't say for now: {why}");
            Ok(None)
        }
        Err(Refused::Final(why)) => Err(format!("GitHub: {why}").into()),
    }
}

/// How far a commit got.
enum Got {
    /// Something has to happen first. That, or the next look, comes back.
    Waiting,
    Done,
    Trouble(String),
}

struct New<'a> {
    platform: &'a Platform,
    hub: &'a Hub,
    repository: &'a Named,
    settings: &'a Repository,
    token: &'a Token,
}

impl New<'_> {
    async fn start(&self, mut target: Target, settled: Option<String>) -> Result<()> {
        let commit = match (settled, target.pull_request) {
            (Some(commit), _) => commit,
            (None, None) => target.head.clone(),
            (None, Some(number)) => match self.merged(number).await? {
                Some((head, commit)) => {
                    target.head = head;
                    commit
                }
                None => return Ok(()),
            },
        };
        let mut seen = Seen {
            head: target.head.clone(),
            commit: Some(commit.clone()),
            done: false,
            trouble: None,
        };
        let id = self.repository.id;
        self.platform.note(id, &target.name, &seen).await?;
        match self.pipelines(&target, &commit).await? {
            Got::Waiting => return Ok(()),
            Got::Done => {}
            Got::Trouble(why) => {
                println!("{} {commit}: {why}", self.repository.full_name);
                seen.trouble = Some(why);
            }
        }
        seen.done = true;
        self.platform.note(id, &target.name, &seen).await
    }

    /// A pull request's commit, and what it would be if merged. Nothing if it
    /// can't be yet, or conflicts: that ends when either branch changes.
    async fn merged(&self, number: u64) -> Result<Option<(String, String)>> {
        for n in 0..TRIES {
            if n > 0 {
                tokio::time::sleep(self.hub.settings.wait).await;
            }
            let token = self.token.clone();
            let asked = blocking(move || token.merge(number)).await?;
            let Some((pull, merge)) = now_or_later(asked)? else {
                return Ok(None);
            };
            if pull.from_fork {
                return Ok(None);
            }
            match merge {
                Merge::NotYet => {}
                Merge::Conflicts => return Ok(None),
                Merge::Commit(commit) => return Ok(Some((pull.head, commit))),
            }
        }
        Ok(None)
    }

    /// Starts every pipeline that is for this.
    async fn pipelines(&self, target: &Target, commit: &str) -> Result<Got> {
        let (platform, repository) = (self.platform, self.repository);
        let fetched = match self.hub.fetch(platform, repository, commit).await? {
            Ok(fetched) => fetched,
            Err(Refused::ForNow(why)) => {
                println!("GitHub can't give {commit} for now: {why}");
                return Ok(Got::Waiting);
            }
            Err(Refused::Final(why)) => {
                return Ok(Got::Trouble(format!(
                    "GitHub didn't give its source: {why}"
                )));
            }
        };
        let Some(pipe) = &fetched.pipe else {
            return Ok(Got::Done);
        };
        let origin = Origin {
            repository: repository.id,
            head: target.head.clone(),
            event: Happened::Evaluate,
            pull_request: target.pull_request,
        };
        let project = project(repository);
        let pipelines = match evaluate(platform, origin, &project, commit, pipe).await? {
            Answer::Waiting(_) => return Ok(Got::Waiting),
            Answer::Failed { run, reason } => {
                return Ok(Got::Trouble(format!(
                    "can't tell which pipelines there are: {reason} (run {run})"
                )));
            }
            Answer::Mistakes(why) => return Ok(Got::Trouble(why)),
            Answer::Known(pipelines) => pipelines,
        };
        let mut wrong = Vec::new();
        for pipeline in pipelines.iter().filter(|p| target.starts(p)) {
            let refused = self.submit(target, commit, &fetched, pipeline).await?;
            wrong.extend(
                refused
                    .iter()
                    .map(|why| format!("{}: {why}", pipeline.name)),
            );
        }
        match wrong.is_empty() {
            true => Ok(Got::Done),
            false => Ok(Got::Trouble(wrong.join("\n"))),
        }
    }

    /// Starts a pipeline, or gives every reason that it can't be.
    async fn submit(
        &self,
        target: &Target,
        commit: &str,
        fetched: &Fetched,
        pipeline: &Pipeline,
    ) -> Result<Vec<String>> {
        let most = self.settings;
        let left_out = |id: &Id| {
            let name = format!("{}.{id}", pipeline.name);
            most.leave_out.contains(&name)
        };
        let mut kept = pipeline.clone();
        kept.jobs.retain(|id, _| !left_out(id));
        if kept.jobs.is_empty() {
            return Ok(Vec::new());
        }
        let ours = &self.platform.settings.limits;
        let limits = Limits {
            cpus: ours.cpus.min(most.cpus),
            job_hours: ours.job_hours.min(most.job_hours),
            ..ours.clone()
        };
        let mut wrong: Vec<String> = check(&kept, &limits)
            .iter()
            .map(|problem| problem.to_string())
            .collect();
        for (id, source) in &pipeline.sources {
            if matches!(source, Source::Triggering { keep_git: true }) {
                wrong.push(format!(
                    "sources.{id}: asks for .git, which isn't in what GitHub gives"
                ));
            }
        }
        // Nobody is there to give any.
        let parameters = match pipeline.values(&BTreeMap::new()) {
            Ok(values) => values,
            Err(why) => {
                wrong.extend(why.lines().map(String::from));
                BTreeMap::new()
            }
        };
        if !wrong.is_empty() {
            return Ok(wrong);
        }

        let project = project(self.repository);
        // No branch has a space in its name, so this can't be one's.
        let apart = match target.pull_request {
            Some(number) => format!("pull request {number}"),
            None => target.branch.clone(),
        };
        let group = pipeline.concurrency.as_ref();
        let digest = pipeline_ir::digest(pipeline);
        let repository = self.repository.id.to_string();
        let name = pipeline.name.to_string();
        let run = Run {
            id: hash(&["github", &repository, commit, &target.name, &name])[..32].into(),
            status: RunStatus::Active,
            pipeline: name,
            request: hash(&[&digest, commit, &fetched.source]),
            digest,
            commit: commit.into(),
            branch: target.branch.clone(),
            project: project.clone(),
            uncommitted: false,
            use_caches: true,
            priority: Priority::Normal,
            source: fetched.source.clone(),
            parameters,
            submitted_by: "github".into(),
            created: now(),
            group: group.map(|c| group_key(&project, c, &apart)),
            cancelled_by: None,
            ended: None,
            origin: Some(Origin {
                repository: self.repository.id,
                head: target.head.clone(),
                event: match target.pull_request {
                    Some(_) => Happened::PullRequest,
                    None => Happened::Push,
                },
                pull_request: target.pull_request,
            }),
            left_out: pipeline
                .jobs
                .keys()
                .filter(|id| left_out(id))
                .cloned()
                .collect(),
        };
        self.platform.begin(&run, pipeline).await?;
        println!("{project} {commit}: {} is run {}", run.pipeline, run.id);
        Ok(Vec::new())
    }
}

impl Target {
    /// Whether a pipeline is to run for this.
    fn starts(&self, pipeline: &Pipeline) -> bool {
        pipeline.triggers.iter().any(|trigger| match trigger {
            Trigger::Push { branches } => {
                self.pull_request.is_none() && branches.contains(&self.branch)
            }
            Trigger::PullRequest {} => self.pull_request.is_some(),
            Trigger::Manual {} | Trigger::Schedule { .. } => false,
        })
    }
}
