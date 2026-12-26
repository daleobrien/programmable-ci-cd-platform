//! Looking at a repository on GitHub, and starting what is new there.
//!
//! What was last seen of each branch and pull request is noted. One that has
//! another commit now is dealt with, and then noted as done. If this stops
//! part way, the next look goes on from there: a run's ID comes from what
//! started it, so doing it twice starts one run.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use ::github::{Check, Conclusion, Merge, Repository as Named, State, Token};
use links::Refused;
use pipeline_ir::{Id, Pipeline, Source, Trigger};
use serde::{Deserialize, Serialize};

use crate::by_hand;
use crate::evaluate::{self, Answer, evaluate};
use crate::github::{Hub, blocking, project};
use crate::show::{self, Board, Shown, as_it_is};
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
    /// Whether it's the default branch.
    trusted: bool,
}

/// What came of the commit that was last seen there.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Seen {
    pub head: String,
    /// The one to run: for a pull request, what it would be if merged. That
    /// changes with the branch it's for, so it is settled once.
    commit: Option<String>,
    done: bool,
    /// Why it started less than it should have.
    #[serde(default)]
    trouble: Option<String>,
    /// The run that works out its pipelines, or that couldn't.
    #[serde(default)]
    pub evaluation: Option<String>,
    /// The pipelines that it started.
    #[serde(default)]
    started: Vec<String>,
    #[serde(default)]
    shown: Option<Shown>,
    /// Whether GitHub has yet to be told what is here.
    #[serde(default)]
    untold: bool,
}

impl Seen {
    fn new(head: &str) -> Self {
        Self {
            head: head.into(),
            commit: None,
            done: false,
            trouble: None,
            evaluation: None,
            started: Vec::new(),
            shown: None,
            untold: false,
        }
    }
}

/// Our name for the check that says what a branch or pull request started.
pub(crate) fn check_id(target: &str) -> String {
    format!("pipe/{}", &hash(&[target])[..32])
}

/// Has the next look deal again with those that `which` picks, if they had
/// trouble. Gives whether there are any.
pub(crate) async fn reopen(
    platform: &Platform,
    repository: u64,
    which: impl Fn(&Seen) -> bool,
) -> Result<bool> {
    let mut any = false;
    for (name, mut seen) in platform.notes::<Seen>(repository, "REF#").await? {
        if seen.done && seen.trouble.is_some() && which(&seen) {
            seen.done = false;
            seen.trouble = None;
            platform
                .note(repository, &format!("REF#{name}"), &seen)
                .await?;
            any = true;
        }
    }
    Ok(any)
}

/// The same for someone who asks. If it's because `.pipe` didn't build, that
/// has to be tried again first, and then they are looked at.
pub(crate) async fn again(
    platform: &Platform,
    repository: u64,
    which: impl Fn(&str, &Seen) -> bool,
    by: &str,
) -> Result<bool> {
    let mut any = false;
    for (name, seen) in platform.notes::<Seen>(repository, "REF#").await? {
        let target = format!("REF#{name}");
        if seen.trouble.is_none() || !which(&target, &seen) {
            continue;
        }
        match &seen.evaluation {
            Some(run) => {
                let message = serde_json::json!({ "run": run, "again": by });
                platform.tell_scheduler(message).await?;
            }
            None => any |= reopen(platform, repository, |other| other.shown == seen.shown).await?,
        }
    }
    Ok(any)
}

pub(crate) async fn look(platform: &Platform, hub: &Hub, repository: &Named) -> Result<()> {
    // What couldn't be shown the last time.
    for (run, _) in platform.notes::<bool>(repository.id, "OPEN#").await? {
        if let Some((run, jobs)) = platform.run(&run).await? {
            show::run(platform, hub, repository, &run, &jobs).await?;
        }
    }
    by_hand::go_on(platform, hub, repository).await?;
    let settings = platform.repository(repository.id).await?;
    // What arrives meanwhile is found when that's over, the newest only.
    if !settings.enabled || platform.is_paused().await? {
        return Ok(());
    }
    let Some(token) = now_or_later(hub.token(repository).await?)? else {
        return Ok(());
    };
    let asked = token.clone();
    let found = blocking(move || {
        let default = asked.default_branch()?;
        Ok((default, asked.branches()?, asked.pull_requests()?))
    });
    let Some((default, branches, pulls)) = now_or_later(found.await?)? else {
        return Ok(());
    };
    let branches = branches.into_iter().map(|branch| Target {
        name: format!("REF#branch {}", branch.name),
        head: branch.commit,
        trusted: branch.name == default,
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
        trusted: false,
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
                done: true,
                ..Seen::new(&target.head)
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
        if before.is_some_and(|seen| seen.done && !seen.untold) {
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
        match before {
            Some(seen) if seen.done => new.tell(&target, seen.clone()).await?,
            _ => new.start(target, before.cloned()).await?,
        }
    }
    Ok(())
}

/// Nothing, if GitHub can't say for now: the next look asks again.
pub(crate) fn now_or_later<T>(asked: ::github::Result<T>) -> Result<Option<T>> {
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
    async fn start(&self, mut target: Target, before: Option<Seen>) -> Result<()> {
        let settled = before.as_ref().and_then(|seen| seen.commit.clone());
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
            commit: Some(commit.clone()),
            shown: before.and_then(|seen| seen.shown),
            ..Seen::new(&target.head)
        };
        self.platform
            .note(self.repository.id, &target.name, &seen)
            .await?;
        match self.pipelines(&target, &commit, &mut seen).await? {
            Got::Waiting => {}
            Got::Done => seen.done = true,
            Got::Trouble(why) => {
                println!("{} {commit}: {why}", self.repository.full_name);
                seen.trouble = Some(why);
                seen.done = true;
            }
        }
        self.tell(&target, seen).await
    }

    /// Shows what came of a commit, and notes it.
    async fn tell(&self, target: &Target, mut seen: Seen) -> Result<()> {
        seen.untold = false;
        if let Some(check) = seen.check(target) {
            let mut board = Board::new(self.platform, self.hub, self.repository);
            let job = Id::try_from(evaluate::JOB.to_string())?;
            let failed = seen.evaluation.as_deref();
            let failed = failed.filter(|_| seen.trouble.is_some());
            let log = failed.map(|run| (run, &job));
            seen.untold = !board.show(&mut seen.shown, check, log).await?;
        }
        let id = self.repository.id;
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
    async fn pipelines(&self, target: &Target, commit: &str, seen: &mut Seen) -> Result<Got> {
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
            trusted: false,
        };
        let project = project(repository);
        let pipelines = match evaluate(platform, origin.clone(), &project, commit, pipe).await? {
            Answer::Waiting(run) => {
                seen.evaluation = Some(run);
                return Ok(Got::Waiting);
            }
            Answer::Failed { run, reason } => {
                seen.evaluation = Some(run);
                return Ok(Got::Trouble(format!(
                    "can't tell which pipelines there are: {reason}"
                )));
            }
            Answer::Mistakes(why) => return Ok(Got::Trouble(why)),
            Answer::Known(pipelines) => pipelines,
        };
        let mut wrong = Vec::new();
        for pipeline in pipelines.iter().filter(|p| target.starts(p)) {
            let number = repository.id.to_string();
            let wanted = Wanted {
                run: hash(&[
                    "github",
                    &number,
                    commit,
                    &target.name,
                    &pipeline.name.to_string(),
                ])[..32]
                    .into(),
                commit,
                source: &fetched.source,
                branch: &target.branch,
                // Nobody is there to give any.
                parameters: &BTreeMap::new(),
                by: "github".into(),
                origin: Origin {
                    event: match target.pull_request {
                        Some(_) => Happened::PullRequest,
                        None => Happened::Push,
                    },
                    trusted: target.trusted,
                    ..origin.clone()
                },
            };
            let refused = submit(platform, repository, self.settings, wanted, pipeline).await?;
            if refused.is_empty() {
                seen.started.push(pipeline.name.to_string());
            }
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
}

/// What to start a pipeline for.
pub(crate) struct Wanted<'a> {
    pub run: String,
    pub commit: &'a str,
    /// The archive of its source.
    pub source: &'a str,
    pub branch: &'a str,
    pub parameters: &'a BTreeMap<String, String>,
    pub by: String,
    pub origin: Origin,
}

/// Starts a pipeline, or gives every reason that it can't be.
pub(crate) async fn submit(
    platform: &Platform,
    repository: &Named,
    most: &Repository,
    wanted: Wanted<'_>,
    pipeline: &Pipeline,
) -> Result<Vec<String>> {
    let left_out = |id: &Id| {
        let name = format!("{}.{id}", pipeline.name);
        most.leave_out.contains(&name)
    };
    let mut kept = pipeline.clone();
    kept.jobs.retain(|id, _| !left_out(id));
    if kept.jobs.is_empty() {
        return Ok(Vec::new());
    }
    let ours = &platform.settings.limits;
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
    let parameters = match pipeline.values(wanted.parameters) {
        Ok(values) => values,
        Err(why) => {
            wrong.extend(why.lines().map(String::from));
            BTreeMap::new()
        }
    };
    if !wrong.is_empty() {
        return Ok(wrong);
    }

    let project = project(repository);
    // No branch has a space in its name, so this can't be one's.
    let apart = match wanted.origin.pull_request {
        Some(number) => format!("pull request {number}"),
        None => wanted.branch.to_string(),
    };
    let group = pipeline.concurrency.as_ref();
    let digest = pipeline_ir::digest(pipeline);
    let run = Run {
        id: wanted.run,
        status: RunStatus::Active,
        pipeline: pipeline.name.to_string(),
        request: hash(&[
            &digest,
            wanted.commit,
            wanted.source,
            &serde_json::to_string(&parameters)?,
        ]),
        digest,
        commit: wanted.commit.into(),
        branch: wanted.branch.into(),
        project: project.clone(),
        uncommitted: false,
        use_caches: true,
        priority: Priority::Normal,
        source: wanted.source.into(),
        parameters,
        submitted_by: wanted.by,
        created: now(),
        group: group.map(|c| group_key(&project, c, &apart)),
        cancelled_by: None,
        ended: None,
        origin: Some(wanted.origin.clone()),
        left_out: pipeline
            .jobs
            .keys()
            .filter(|id| left_out(id))
            .cloned()
            .collect(),
    };
    // To be shown, even if this gets no further than starting it. What is
    // there already, from an earlier try, says what has been.
    let id = repository.id;
    let note = show::commit_note(&wanted.origin.head, &run.id);
    if platform.notes::<Shows>(id, &note).await?.is_empty() {
        platform.note(id, &note, &Shows::new()).await?;
    }
    let open = format!("OPEN#{}", run.id);
    platform.note(id, &open, &true).await?;
    platform.begin(&run, pipeline).await?;
    println!(
        "{project} {}: {} is run {}, for {}",
        run.commit, run.pipeline, run.id, run.submitted_by
    );
    Ok(Vec::new())
}

type Shows = BTreeMap<String, Shown>;

impl Seen {
    /// What to show of it, if anything. Most pushes to a branch are for no
    /// pipeline, and need no result that says so.
    fn check(&self, target: &Target) -> Option<Check> {
        let nothing = self.started.is_empty() && self.trouble.is_none();
        let quiet = nothing && target.pull_request.is_none() && self.shown.is_none();
        if self.done && quiet || !self.done && self.evaluation.is_none() {
            return None;
        }
        let run = self.evaluation.as_ref().map(|run| format!("Run `{run}`"));
        let (state, title, summary) = match &self.trouble {
            _ if !self.done => {
                let title = "Working out which pipelines there are";
                (State::InProgress, title.to_string(), run)
            }
            Some(why) => {
                let title = why.lines().next().unwrap_or_default().to_string();
                let more = as_it_is(why);
                let summary = run.map_or(more.clone(), |run| format!("{run}\n\n{more}"));
                (State::Over(Conclusion::Failure), title, Some(summary))
            }
            None => {
                let title = match self.started.is_empty() {
                    true => "No pipeline is for this".into(),
                    false => format!("Started {}", self.started.join(", ")),
                };
                (State::Over(Conclusion::Success), title, None)
            }
        };
        let again = self.done && self.trouble.is_some();
        Some(Check {
            name: show::named("pipe", target.pull_request),
            head: self.head.clone(),
            external_id: check_id(&target.name),
            state,
            summary: summary.unwrap_or_else(|| title.clone()),
            title,
            text: None,
            button: again.then_some(show::AGAIN),
            started: None,
            ended: None,
        })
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
