//! Runs and jobs in DynamoDB, and every change that can happen to them.
//!
//! A run and its jobs share a partition. One more item counts what is in use
//! across all runs, and holds the switch that stops new jobs.
//!
//! ```text
//! pk          sk          
//! RUN#<run>   RUN         status, what was asked for, jobs it has in use
//! RUN#<run>   JOB#<job>   status, times, why, its machine and secrets
//! GROUP#<..>  GROUP       runs that mustn't overlap, in order; the first may go
//! QUEUE       QUEUE       runs with a job that there is no room for
//! PLATFORM    PLATFORM    jobs and CPUs in use, paused
//! REPO#<id>   USE         jobs and CPUs in use by runs that GitHub started
//!
//! The rest of a repository is in `repositories.rs`.
//! ```
//!
//! A job goes `pending` to `dispatched` to `running` to an end, or straight
//! from `pending` to `skipped`. It is in use between the two.
//!
//! A run is cancelled by marking it, which stops any more of its jobs being
//! let in. Those that are waiting then end at once, and those in use are
//! marked for their workers to stop. One job can be stopped in the same way.
//!
//! A job that is over, and didn't succeed, can be made `pending` again. Its run
//! is then active again too, if it was over.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, SystemTime};

use aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError;
use aws_sdk_dynamodb::primitives::{DateTime, DateTimeFormat};
use aws_sdk_dynamodb::types::{AttributeValue, Put, TransactWriteItem, Update};
use aws_sdk_s3::primitives::ByteStream;
use pipeline_ir::{Concurrency, Ended, Id, Pipeline, Scalar};
use serde::{Deserialize, Serialize};

use crate::{Error, Platform, Repository, Result, aws, hash, machines, repository_key};

/// DynamoDB changes at most 100 items at once, and the run and its group are
/// two.
pub const MOST_JOBS: usize = 98;

const QUEUE: &str = "QUEUE";

/// Has every run, by when it was made.
const RUNS: &str = "runs";

/// Why a job of a run that GitHub started never runs.
const LEFT_OUT: &str = "left out by the repository's settings";

pub(crate) type Item = HashMap<String, AttributeValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Active,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Dispatched,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

impl JobStatus {
    pub fn ended(self) -> Option<Ended> {
        match self {
            Self::Succeeded => Some(Ended::Succeeded),
            Self::Failed => Some(Ended::Failed),
            Self::Skipped | Self::Cancelled => Some(Ended::NotRun),
            Self::Pending | Self::Dispatched | Self::Running => None,
        }
    }
}

/// Which runs get room first when there isn't enough. In that order, as the
/// queue is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

/// What happened on GitHub to start a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Happened {
    Push,
    PullRequest,
    /// Someone chose it on our pages.
    Manual,
    /// Nothing yet: this run works out which pipelines there are.
    Evaluate,
}

/// Where a run came from, if GitHub started it. GitHub said all of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// The repository's number, which stays the same when it's renamed.
    pub repository: u64,
    /// The commit to show results on. A pull request's run uses another: what
    /// it would be if merged.
    pub head: String,
    pub event: Happened,
    pub pull_request: Option<u64>,
    /// Whether it's of a commit that was on the repository's default branch.
    /// Only then do its jobs get the secrets that they name.
    #[serde(default)]
    pub trusted: bool,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub id: String,
    pub status: RunStatus,
    pub pipeline: String,
    /// The IR's digest, and where it's kept.
    pub digest: String,
    /// A hash of all that was asked for, to tell a repeat from a new request.
    pub request: String,
    pub commit: String,
    pub branch: String,
    /// Where the source is shared, such as `github.com/someone/thing`, or
    /// nothing. Like the branch, it is only what the caller says.
    pub project: String,
    /// Whether the source has changes that no commit has.
    pub uncommitted: bool,
    /// Whether jobs start with caches, rather than only leave them.
    pub use_caches: bool,
    pub priority: Priority,
    /// The SHA-256 of the archive of the triggering source, or nothing.
    pub source: String,
    pub parameters: BTreeMap<Id, Scalar>,
    pub submitted_by: String,
    pub created: String,
    /// The key of the group it mustn't overlap others in.
    pub group: Option<String>,
    /// The newer run that is taking its place, or the ARN of who stopped it.
    pub cancelled_by: Option<String>,
    pub ended: Option<String>,
    pub origin: Option<Origin>,
    /// Jobs that the repository's settings leave out.
    pub left_out: Vec<Id>,
}

impl Run {
    /// What conditions see as the event.
    pub(crate) fn event(&self) -> &'static str {
        event(self.origin.as_ref())
    }

    /// The repository whose limits it counts against. Working out pipelines
    /// doesn't, or a busy repository could never start anything new.
    pub(crate) fn counts_for(&self) -> Option<u64> {
        let origin = self.origin.as_ref();
        let origin = origin.filter(|o| o.event != Happened::Evaluate);
        origin.map(|o| o.repository)
    }

    /// Its place in the queue: by priority, then the oldest first.
    pub(crate) fn place(&self) -> String {
        format!("{}#{}#{}", self.priority as u8, self.created, self.id)
    }
}

fn event(origin: Option<&Origin>) -> &'static str {
    match origin.map(|o| o.event) {
        Some(Happened::Push) => "push",
        Some(Happened::PullRequest) => "pull_request",
        Some(Happened::Manual | Happened::Evaluate) | None => "manual",
    }
}

/// What a list of runs says of one.
#[derive(Clone, Debug)]
pub(crate) struct Listed {
    pub id: String,
    pub status: RunStatus,
    pub pipeline: String,
    pub commit: String,
    pub branch: String,
    pub project: String,
    pub created: String,
    pub ended: Option<String>,
    pub origin: Option<Origin>,
}

impl Listed {
    pub fn event(&self) -> &'static str {
        event(self.origin.as_ref())
    }

    fn read(item: &Item) -> Result<Self> {
        let key = need(item, "pk")?;
        Ok(Self {
            id: key.strip_prefix("RUN#").unwrap_or_default().into(),
            status: read_status(item)?,
            pipeline: need(item, "pipeline")?,
            commit: need(item, "commit")?,
            branch: need(item, "branch")?,
            project: get(item, "project").unwrap_or_default(),
            created: need(item, "created")?,
            ended: get(item, "ended"),
            origin: read_origin(item)?,
        })
    }
}

/// Jobs and CPUs in use, and whether more may start.
#[derive(Debug, Default)]
pub(crate) struct InUse {
    pub jobs: u64,
    pub cpus: u64,
    pub paused: bool,
}

/// The run that has a place in the queue.
pub(crate) fn run_at(place: &str) -> String {
    place.rsplit('#').next().unwrap_or_default().into()
}

#[derive(Clone, Debug)]
pub struct Job {
    pub status: JobStatus,
    /// Those of the machine it gets, which may be more than it asked for.
    pub cpus: u64,
    /// The instance, its type, and how it was bought.
    pub instance: Option<String>,
    pub machine: Option<String>,
    pub market: Option<String>,
    /// The AMI it was started from.
    pub image: Option<String>,
    /// From 1. The last, if there has been more than one.
    pub attempt: Option<u64>,
    /// Lets one machine take the job.
    pub(crate) launch_secret: Option<String>,
    /// How to tell its state machine that it's alive, or done.
    pub(crate) task_token: Option<String>,
    /// The hash of the token that its worker shows.
    pub(crate) worker: Option<String>,
    /// Its worker is to stop it.
    pub(crate) stopping: bool,
    /// Why, if it's only this job and not its run.
    pub(crate) stopped: Option<String>,
    /// How often someone has had it run again after it was over.
    pub(crate) again: u64,
    /// How many attempts there had been by the last time that they did.
    pub(crate) before: u64,
    /// Whose limits it counts against while it's in use.
    pub(crate) repository: Option<u64>,
    /// Why it failed or was skipped.
    pub reason: Option<String>,
    /// Times, by what happened then.
    pub dispatched: Option<String>,
    pub started: Option<String>,
    pub ended: Option<String>,
}

/// What came of asking for a job to be let in.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Admitted,
    /// Someone else has dealt with this job.
    NotPending,
    /// The platform is full, or paused.
    NoRoom,
    /// More room wouldn't help: the run or its repository has as many jobs as
    /// it may, or the run is cancelled, or the job is bigger than the platform.
    NotThisRun,
}

/// The time, as AWS writes it. GitHub does the same.
pub fn now() -> String {
    before_now(0)
}

pub fn before_now(seconds: u64) -> String {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let since = since.unwrap_or(Duration::ZERO).as_secs();
    let seconds = since.saturating_sub(seconds) as i64;
    let time = DateTime::from_secs(seconds).fmt(DateTimeFormat::DateTime);
    time.expect("a time this century can be written")
}

pub(crate) fn text(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

fn number(value: impl std::fmt::Display) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

/// A status or priority as it's stored.
fn status(status: impl Serialize) -> AttributeValue {
    match serde_json::to_value(status) {
        Ok(serde_json::Value::String(name)) => text(name),
        _ => unreachable!("it is a name"),
    }
}

pub(crate) fn get(item: &Item, name: &str) -> Option<String> {
    match item.get(name)? {
        AttributeValue::S(text) | AttributeValue::N(text) => Some(text.clone()),
        _ => None,
    }
}

fn need(item: &Item, name: &str) -> Result<String> {
    get(item, name).ok_or_else(|| format!("an item in the table has no {name}").into())
}

fn read_status<T: for<'a> Deserialize<'a>>(item: &Item) -> Result<T> {
    Ok(serde_json::from_value(need(item, "status")?.into())?)
}

fn read_origin(item: &Item) -> Result<Option<Origin>> {
    let origin = get(item, "origin").map(|origin| serde_json::from_str(&origin));
    Ok(origin.transpose()?)
}

fn read_run(id: &str, item: &Item) -> Result<Run> {
    Ok(Run {
        id: id.into(),
        status: read_status(item)?,
        pipeline: need(item, "pipeline")?,
        digest: need(item, "digest")?,
        request: need(item, "request")?,
        commit: need(item, "commit")?,
        branch: need(item, "branch")?,
        project: get(item, "project").unwrap_or_default(),
        uncommitted: item.contains_key("uncommitted"),
        use_caches: !item.contains_key("no_caches"),
        // Those from before there were priorities don't have one.
        priority: match get(item, "priority") {
            Some(name) => serde_json::from_value(name.into())?,
            None => Priority::default(),
        },
        // Runs from before there were sources don't have it.
        source: get(item, "source").unwrap_or_default(),
        parameters: serde_json::from_str(&need(item, "parameters")?)?,
        submitted_by: need(item, "submitted_by")?,
        created: need(item, "created")?,
        group: get(item, "concurrency_group"),
        cancelled_by: get(item, "cancelled_by"),
        ended: get(item, "ended"),
        origin: read_origin(item)?,
        left_out: match get(item, "left_out") {
            Some(jobs) => serde_json::from_str(&jobs)?,
            None => Vec::new(),
        },
    })
}

fn read_job(item: &Item) -> Result<Job> {
    Ok(Job {
        status: read_status(item)?,
        cpus: need(item, "cpus")?.parse()?,
        instance: get(item, "instance"),
        machine: get(item, "machine"),
        market: get(item, "market"),
        image: get(item, "image"),
        attempt: get(item, "attempt").map(|n| n.parse()).transpose()?,
        launch_secret: get(item, "launch_secret"),
        task_token: get(item, "task_token"),
        worker: get(item, "worker"),
        stopping: item.contains_key("stopping"),
        stopped: get(item, "stopped"),
        again: get(item, "again").map_or(Ok(0), |n| n.parse())?,
        before: get(item, "attempts_before").map_or(Ok(0), |n| n.parse())?,
        repository: get(item, "repository").map(|n| n.parse()).transpose()?,
        reason: get(item, "reason"),
        dispatched: get(item, "dispatched"),
        started: get(item, "started"),
        ended: get(item, "ended"),
    })
}

/// As `now` writes them.
fn is_time(text: &str) -> bool {
    text.len() <= 32 && DateTime::from_str(text, DateTimeFormat::DateTime).is_ok()
}

fn is_run(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn run_key(run: &str) -> String {
    format!("RUN#{run}")
}

/// Where a group's runs are kept. Its name can be of any length, and a key
/// can't.
///
/// Projects can use the same names without waiting for each other.
pub fn group_key(project: &str, concurrency: &Concurrency, branch: &str) -> String {
    let name = concurrency.group.as_str();
    let hash = match concurrency.per_branch {
        true => hash(&[project, name, branch]),
        false => hash(&[project, name]),
    };
    format!("GROUP#{hash}")
}

fn job_key(job: &Id) -> String {
    format!("JOB#{job}")
}

/// An update still to be given its expressions. `status` is a reserved word,
/// so it is always `#status`.
struct Change {
    key: (String, String),
    update: String,
    condition: String,
    names: HashMap<String, String>,
    values: HashMap<String, AttributeValue>,
}

impl Change {
    fn new(pk: String, sk: String, update: &str, condition: &str) -> Self {
        let mut names = HashMap::new();
        if update.contains("#status") || condition.contains("#status") {
            names.insert("#status".into(), "status".into());
        }
        Self {
            key: (pk, sk),
            update: update.into(),
            condition: condition.into(),
            names,
            values: HashMap::new(),
        }
    }

    fn value(mut self, name: &str, value: AttributeValue) -> Self {
        self.values.insert(name.into(), value);
        self
    }
}

impl Platform {
    pub(crate) async fn store_pipeline(&self, digest: &str, pipeline: &Pipeline) -> Result<()> {
        let put = self.s3.put_object().bucket(&self.settings.bucket);
        let body = ByteStream::from(pipeline_ir::canonical(pipeline).into_bytes());
        let put = put.key(pipeline_key(digest)).body(body);
        put.send().await.map_err(aws)?;
        Ok(())
    }

    pub(crate) async fn load_pipeline(&self, digest: &str) -> Result<Pipeline> {
        let get = self.s3.get_object().bucket(&self.settings.bucket);
        let object = get.key(pipeline_key(digest)).send().await.map_err(aws)?;
        let bytes = object.body.collect().await.map_err(aws)?.into_bytes();
        let pipeline = pipeline_ir::parse(std::str::from_utf8(&bytes)?)?;
        if pipeline_ir::digest(&pipeline) != digest {
            return Err(format!("the pipeline stored as {digest} isn't that one").into());
        }
        Ok(pipeline)
    }

    /// Adds a run with all its jobs, unless there is one with this ID. If it
    /// has a group, it goes last there.
    pub(crate) async fn create_run(&self, run: &Run, pipeline: &Pipeline) -> Result<bool> {
        let mut items = vec![HashMap::from([
            ("pk".to_string(), text(run_key(&run.id))),
            ("sk".into(), text("RUN")),
            ("status".into(), status(run.status)),
            // Only while it's active, so that the index has no other runs.
            ("active".into(), text("yes")),
            ("listed".into(), text("yes")),
            ("in_use".into(), number(0)),
            ("pipeline".into(), text(&run.pipeline)),
            ("digest".into(), text(&run.digest)),
            ("request".into(), text(&run.request)),
            ("commit".into(), text(&run.commit)),
            ("branch".into(), text(&run.branch)),
            ("project".into(), text(&run.project)),
            ("source".into(), text(&run.source)),
            ("priority".into(), status(run.priority)),
            (
                "parameters".into(),
                text(serde_json::to_string(&run.parameters)?),
            ),
            ("submitted_by".into(), text(&run.submitted_by)),
            ("created".into(), text(&run.created)),
        ])];
        for (name, set) in [
            ("uncommitted", run.uncommitted),
            ("no_caches", !run.use_caches),
        ] {
            if set {
                items[0].insert(name.into(), text("yes"));
            }
        }
        if let Some(group) = &run.group {
            items[0].insert("concurrency_group".into(), text(group));
        }
        if let Some(origin) = &run.origin {
            let origin = serde_json::to_string(origin)?;
            items[0].insert("origin".into(), text(origin));
        }
        if !run.left_out.is_empty() {
            let jobs = serde_json::to_string(&run.left_out)?;
            items[0].insert("left_out".into(), text(jobs));
        }
        items.extend(pipeline.jobs.iter().map(|(id, job)| {
            let cpus = machines::cpus(job).unwrap_or(job.requires.cpus);
            if run.left_out.contains(id) {
                return HashMap::from([
                    ("pk".to_string(), text(run_key(&run.id))),
                    ("sk".into(), text(job_key(id))),
                    ("status".into(), status(JobStatus::Skipped)),
                    ("reason".into(), text(LEFT_OUT)),
                    ("ended".into(), text(&run.created)),
                    ("cpus".into(), number(cpus)),
                ]);
            }
            HashMap::from([
                ("pk".to_string(), text(run_key(&run.id))),
                ("sk".into(), text(job_key(id))),
                ("status".into(), status(JobStatus::Pending)),
                ("cpus".into(), number(cpus)),
            ])
        }));
        let mut writes = Vec::new();
        for item in items {
            let put = Put::builder()
                .table_name(&self.settings.table)
                .set_item(Some(item))
                .condition_expression("attribute_not_exists(pk)")
                .build()?;
            writes.push(TransactWriteItem::builder().put(put).build());
        }
        if let Some(group) = &run.group {
            let list = |runs| AttributeValue::L(runs);
            let update = Update::builder()
                .table_name(&self.settings.table)
                .key("pk", text(group))
                .key("sk", text("GROUP"))
                .update_expression("SET run_ids = list_append(if_not_exists(run_ids, :none), :run)")
                .expression_attribute_values(":none", list(vec![]))
                .expression_attribute_values(":run", list(vec![text(&run.id)]))
                .build()?;
            writes.push(TransactWriteItem::builder().update(update).build());
        }
        Ok(self.write(writes).await?.is_empty())
    }

    pub(crate) async fn run(&self, id: &str) -> Result<Option<(Run, BTreeMap<Id, Job>)>> {
        let mut pages = self
            .db
            .query()
            .table_name(&self.settings.table)
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", text(run_key(id)))
            .consistent_read(true)
            .into_paginator()
            .items()
            .send();
        let (mut run, mut jobs) = (None, BTreeMap::new());
        while let Some(item) = pages.next().await {
            let item = item.map_err(aws)?;
            match need(&item, "sk")?.strip_prefix("JOB#") {
                Some(job) => {
                    jobs.insert(Id::try_from(job.to_string())?, read_job(&item)?);
                }
                None => run = Some(read_run(id, &item)?),
            }
        }
        Ok(run.map(|run| (run, jobs)))
    }

    /// Some runs, the newest first, and where to go on from if there are more.
    /// Nothing, if `after` isn't such a place.
    pub(crate) async fn runs(
        &self,
        after: Option<&str>,
        most: i32,
    ) -> Result<Option<(Vec<Listed>, Option<String>)>> {
        let from = match after.map(|after| after.split_once('/')) {
            None => None,
            Some(Some((created, run))) if is_time(created) && is_run(run) => Some(HashMap::from([
                ("pk".to_string(), text(run_key(run))),
                ("sk".into(), text("RUN")),
                ("listed".into(), text("yes")),
                ("created".into(), text(created)),
            ])),
            Some(_) => return Ok(None),
        };
        let query = self.db.query().table_name(&self.settings.table);
        let query = query
            .index_name(RUNS)
            .key_condition_expression("listed = :yes")
            .expression_attribute_values(":yes", text("yes"))
            .scan_index_forward(false)
            .set_exclusive_start_key(from)
            .limit(most);
        let found = query.send().await.map_err(aws)?;
        let runs = found.items().iter().map(Listed::read);
        let runs: Vec<Listed> = runs.collect::<Result<_>>()?;
        let more = found.last_evaluated_key().is_some();
        let next = runs.last().filter(|_| more);
        let next = next.map(|last| format!("{}/{}", last.created, last.id));
        Ok(Some((runs, next)))
    }

    pub(crate) async fn in_use(&self) -> Result<InUse> {
        let query = self.db.query().table_name(&self.settings.table);
        let query = query
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", text("PLATFORM"))
            .consistent_read(true);
        let found = query.send().await.map_err(aws)?;
        // Not there until something is first counted.
        let Some(item) = found.items().first() else {
            return Ok(InUse::default());
        };
        let count = |name| get(item, name).map_or(Ok(0), |n| n.parse());
        Ok(InUse {
            jobs: count("jobs")?,
            cpus: count("cpus")?,
            paused: item.contains_key("paused"),
        })
    }

    /// The runs of a group that haven't ended, oldest first. Only the first
    /// may start jobs.
    pub(crate) async fn group(&self, key: &str) -> Result<Vec<String>> {
        let query = self.db.query().table_name(&self.settings.table);
        let query = query
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", text(key))
            .consistent_read(true);
        let found = query.send().await.map_err(aws)?;
        let runs = found.items().first().and_then(|item| item.get("run_ids"));
        let Some(AttributeValue::L(runs)) = runs else {
            return Ok(Vec::new());
        };
        let runs = runs.iter().filter_map(|run| run.as_s().ok().cloned());
        Ok(runs.collect())
    }

    /// The places of the runs that wait for room, the first to get it first.
    /// One can be left over from a run that needs none now, until the
    /// scheduler looks at that run.
    pub(crate) async fn queue(&self) -> Result<BTreeSet<String>> {
        let query = self.db.query().table_name(&self.settings.table);
        let query = query
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", text(QUEUE))
            .consistent_read(true);
        let found = query.send().await.map_err(aws)?;
        let names = found.items().iter().flat_map(|item| item.keys());
        let places = names.filter(|name| !["pk", "sk"].contains(&name.as_str()));
        Ok(places.cloned().collect())
    }

    /// Puts a run in the queue, or takes it out.
    pub(crate) async fn set_waiting(&self, place: &str, waiting: bool) -> Result<()> {
        // Each is an attribute of its own, so that two changes can't undo
        // each other.
        let (update, condition) = match waiting {
            true => ("SET #place = :yes", "attribute_not_exists(#place)"),
            false => ("REMOVE #place", "#place = :yes"),
        };
        let mut change = Change::new(QUEUE.into(), QUEUE.into(), update, condition);
        change.names.insert("#place".into(), place.into());
        let change = change.value(":yes", AttributeValue::Bool(true));
        self.change([change]).await.map(drop)
    }

    /// Marks a run as cancelled by a newer one, or by someone, after which none
    /// of its jobs is let in. False if it's over, or was marked already.
    pub(crate) async fn cancel(&self, run: &str, by: &str) -> Result<bool> {
        let change = Change::new(
            run_key(run),
            "RUN".into(),
            "SET cancelled_by = :by",
            "#status = :active AND attribute_not_exists(cancelled_by)",
        )
        .value(":active", status(RunStatus::Active))
        .value(":by", text(by));
        Ok(self.change([change]).await?.is_empty())
    }

    /// Has jobs that are over run again, in the run that they were in, which
    /// may be over too. False if anything has changed since it was read.
    pub(crate) async fn run_again(&self, run: &Run, jobs: &[(&Id, &Job)]) -> Result<bool> {
        let mut changes: Vec<Change> = jobs
            .iter()
            .map(|(id, job)| {
                Change::new(
                    run_key(&run.id),
                    job_key(id),
                    "SET #status = :pending, attempts_before = :before ADD again :one \
                     REMOVE reason, dispatched, started, ended, instance, machine, market, \
                     image, stopping, stopped, repository, \
                     worker, task_token, launch_secret",
                    "#status = :was",
                )
                .value(":pending", status(JobStatus::Pending))
                .value(":was", status(job.status))
                .value(":before", number(job.attempt.unwrap_or(0)))
                .value(":one", number(1))
            })
            .collect();
        let of_run = |update: &str, condition: &str| {
            Change::new(run_key(&run.id), "RUN".into(), update, condition)
                .value(":active", status(RunStatus::Active))
        };
        if run.status == RunStatus::Active {
            changes.push(of_run(
                "SET #status = :active",
                "#status = :active AND attribute_not_exists(cancelled_by)",
            ));
        } else {
            let begin = of_run(
                "SET #status = :active, active = :yes REMOVE ended, cancelled_by",
                "#status = :was",
            );
            changes.push(
                begin
                    .value(":yes", text("yes"))
                    .value(":was", status(run.status)),
            );
            // It left when it ended, so it goes last again.
            if let Some(group) = &run.group {
                let update = "SET run_ids = list_append(if_not_exists(run_ids, :none), :run)";
                let join = Change::new(
                    group.clone(),
                    "GROUP".into(),
                    update,
                    "attribute_exists(pk)",
                );
                changes.push(
                    join.value(":none", AttributeValue::L(vec![]))
                        .value(":run", AttributeValue::L(vec![text(&run.id)])),
                );
            }
        }
        Ok(self.change(changes).await?.is_empty())
    }

    /// Ends one job, whose run goes on. Gives false if it's over.
    pub(crate) async fn stop_job(&self, run: &str, job: &Id, why: &str) -> Result<bool> {
        if self.drop_job(run, job, JobStatus::Cancelled, why).await? {
            return Ok(true);
        }
        let stop = Change::new(
            run_key(run),
            job_key(job),
            "SET stopping = :yes, stopped = if_not_exists(stopped, :why)",
            "#status IN (:dispatched, :running)",
        )
        .value(":dispatched", status(JobStatus::Dispatched))
        .value(":running", status(JobStatus::Running))
        .value(":why", text(why))
        .value(":yes", AttributeValue::Bool(true));
        Ok(self.change([stop]).await?.is_empty())
    }

    /// Ends a cancelled run's job if it's waiting, or else has its worker stop
    /// it. Changes nothing if it's over.
    pub(crate) async fn cancel_job(&self, run: &str, job: &Id, why: &str) -> Result<()> {
        if self.drop_job(run, job, JobStatus::Cancelled, why).await? {
            return Ok(());
        }
        let stop = Change::new(
            run_key(run),
            job_key(job),
            "SET stopping = :yes",
            "#status IN (:dispatched, :running)",
        )
        .value(":dispatched", status(JobStatus::Dispatched))
        .value(":running", status(JobStatus::Running))
        .value(":yes", AttributeValue::Bool(true));
        self.change([stop]).await.map(drop)
    }

    pub(crate) async fn active_runs(&self) -> Result<Vec<String>> {
        let mut pages = self
            .db
            .query()
            .table_name(&self.settings.table)
            .index_name("active")
            .key_condition_expression("active = :yes")
            .expression_attribute_values(":yes", text("yes"))
            .into_paginator()
            .items()
            .send();
        let mut runs = Vec::new();
        while let Some(item) = pages.next().await {
            let key = need(&item.map_err(aws)?, "pk")?;
            runs.extend(key.strip_prefix("RUN#").map(String::from));
        }
        Ok(runs)
    }

    pub(crate) async fn pause(&self, paused: bool) -> Result<()> {
        let key = || text("PLATFORM");
        let update = self.db.update_item().table_name(&self.settings.table);
        let update = update.key("pk", key()).key("sk", key());
        let update = match paused {
            true => update
                .update_expression("SET paused = :yes")
                .expression_attribute_values(":yes", AttributeValue::Bool(true)),
            false => update.update_expression("REMOVE paused"),
        };
        update.send().await.map_err(aws)?;
        Ok(())
    }

    /// Counts a job against the limits and marks it as dispatched, or does
    /// neither.
    ///
    /// `share` is the repository that it also counts against, and the most
    /// that may have at once.
    pub(crate) async fn admit(
        &self,
        run: &str,
        job: &Id,
        cpus: u64,
        share: Option<(u64, &Repository)>,
    ) -> Result<Admission> {
        let limits = &self.settings.limits;
        // A job bigger than the limit is refused when it's submitted, but
        // the limit may have come down since.
        let Some(cpus_left) = limits.cpus.checked_sub(cpus) else {
            return Ok(Admission::NotThisRun);
        };
        // Neither is there until something is first counted.
        const ROOM: &str = "(attribute_not_exists(jobs) OR jobs < :most) \
                            AND (attribute_not_exists(cpus) OR cpus <= :left)";
        let count = |key: String, sk: &str, condition: &str, most: u64, left: u64| {
            Change::new(key, sk.into(), "ADD jobs :one, cpus :cpus", condition)
                .value(":one", number(1))
                .value(":cpus", number(cpus))
                .value(":most", number(most))
                .value(":left", number(left))
        };
        let mut start = Change::new(
            run_key(run),
            job_key(job),
            "SET #status = :dispatched, dispatched = :now",
            "#status = :pending",
        )
        .value(":pending", status(JobStatus::Pending))
        .value(":dispatched", status(JobStatus::Dispatched))
        .value(":now", text(now()));
        if let Some((repository, _)) = share {
            start.update += ", repository = :repository";
            start = start.value(":repository", number(repository));
        }
        let in_run = Change::new(
            run_key(run),
            "RUN".into(),
            "ADD in_use :one",
            "in_use < :most AND attribute_not_exists(cancelled_by)",
        )
        .value(":one", number(1))
        .value(":most", number(limits.jobs_per_run));
        let mut changes = vec![
            start,
            in_run,
            count(
                "PLATFORM".into(),
                "PLATFORM",
                &format!("attribute_not_exists(paused) AND {ROOM}"),
                limits.jobs,
                cpus_left,
            ),
        ];
        if let Some((repository, most)) = share {
            let Some(left) = most.cpus.checked_sub(cpus) else {
                return Ok(Admission::NotThisRun);
            };
            let key = repository_key(repository);
            changes.push(count(key, "USE", ROOM, most.jobs, left));
        }
        let failed = self.change(changes).await?;
        Ok(match &failed[..] {
            [] => Admission::Admitted,
            [0, ..] => Admission::NotPending,
            // Its repository being full comes before the platform being so, as
            // others could then use the room.
            [1, ..] | [.., 3] => Admission::NotThisRun,
            _ => Admission::NoRoom,
        })
    }

    /// False if the job wasn't waiting.
    pub(crate) async fn skip(&self, run: &str, job: &Id, why: &str) -> Result<bool> {
        self.drop_job(run, job, JobStatus::Skipped, why).await
    }

    /// Ends one that can't be started, whatever machine it had.
    pub(crate) async fn refuse(&self, run: &str, job: &Id, why: &str) -> Result<bool> {
        self.drop_job(run, job, JobStatus::Failed, why).await
    }

    /// Ends a job that hasn't started. False if it wasn't waiting.
    async fn drop_job(&self, run: &str, job: &Id, end: JobStatus, why: &str) -> Result<bool> {
        let change = Change::new(
            run_key(run),
            job_key(job),
            "SET #status = :end, reason = :why, ended = :now",
            "#status = :pending",
        )
        .value(":pending", status(JobStatus::Pending))
        .value(":end", status(end))
        .value(":why", text(why))
        .value(":now", text(now()));
        Ok(self.change([change]).await?.is_empty())
    }

    pub(crate) async fn job(&self, run: &str, job: &Id) -> Result<Option<Job>> {
        let get = self.db.get_item().table_name(&self.settings.table);
        let get = get
            .key("pk", text(run_key(run)))
            .key("sk", text(job_key(job)));
        let got = get.consistent_read(true).send().await.map_err(aws)?;
        got.item.as_ref().map(read_job).transpose()
    }

    /// Notes which state machine step is waiting for an attempt at a job.
    /// Gives the attempt's launch secret, which lets one machine take the
    /// job: the same one however often it's asked. Nothing if the job, or
    /// that attempt, is over.
    pub(crate) async fn await_worker(
        &self,
        run: &str,
        job: &Id,
        attempt: u64,
        task_token: &str,
        secret: &str,
    ) -> Result<Option<Job>> {
        let change = |update: &str, condition: &str| {
            let condition = format!("#status IN (:dispatched, :running) AND {condition}");
            Change::new(run_key(run), job_key(job), update, &condition)
                .value(":dispatched", status(JobStatus::Dispatched))
                .value(":running", status(JobStatus::Running))
                .value(":attempt", number(attempt))
                .value(":token", text(task_token))
        };
        // This puts an end to the last attempt's machine and token.
        let new = change(
            "SET #status = :dispatched, attempt = :attempt, task_token = :token, \
             launch_secret = :secret REMOVE worker, instance, machine, market, image",
            "(attribute_not_exists(attempt) OR attempt < :attempt)",
        );
        if !self
            .change([new.value(":secret", text(secret))])
            .await?
            .is_empty()
        {
            // But not one from before someone had it run again.
            let again = change(
                "SET task_token = :token",
                "attempt = :attempt AND (attribute_not_exists(attempts_before) \
                 OR attempts_before < :attempt)",
            );
            if !self.change([again]).await?.is_empty() {
                return Ok(None);
            }
        }
        self.job(run, job).await
    }

    pub(crate) async fn launched(
        &self,
        run: &str,
        job: &Id,
        instance: &str,
        machine: &str,
        market: &str,
        image: &str,
    ) -> Result<()> {
        let change = Change::new(
            run_key(run),
            job_key(job),
            "SET instance = :instance, machine = :machine, market = :market, image = :image",
            "attribute_exists(pk)",
        )
        .value(":instance", text(instance))
        .value(":machine", text(machine))
        .value(":market", text(market))
        .value(":image", text(image));
        self.change([change]).await.map(drop)
    }

    /// Gives a job to the worker that has its secret, and marks it as
    /// running. The first worker to ask gets it for good, but may ask again
    /// if it lost the answer.
    pub(crate) async fn register(
        &self,
        run: &str,
        job: &Id,
        secret: &str,
        worker: &str,
    ) -> Result<bool> {
        let change = Change::new(
            run_key(run),
            job_key(job),
            "SET #status = :running, worker = :worker, started = if_not_exists(started, :now)",
            "launch_secret = :secret AND ((#status = :dispatched AND attribute_not_exists(worker)) \
             OR (#status = :running AND worker = :worker))",
        )
        .value(":dispatched", status(JobStatus::Dispatched))
        .value(":running", status(JobStatus::Running))
        .value(":secret", text(secret))
        .value(":worker", text(worker))
        .value(":now", text(now()));
        Ok(self.change([change]).await?.is_empty())
    }

    /// Ends a job and stops counting it. False if it wasn't in use.
    pub(crate) async fn finish(
        &self,
        run: &str,
        id: &Id,
        job: &Job,
        end: JobStatus,
        why: &str,
    ) -> Result<bool> {
        let less = |key: String, sk: &str| {
            let update = "ADD jobs :less, cpus :cpus";
            Change::new(key, sk.into(), update, "attribute_exists(pk)")
                .value(":less", number(-1))
                .value(":cpus", number(-i128::from(job.cpus)))
        };
        let mut changes = vec![
            Change::new(
                run_key(run),
                job_key(id),
                "SET #status = :end, reason = :why, ended = :now \
                 REMOVE launch_secret, task_token, worker",
                "#status IN (:dispatched, :running)",
            )
            .value(":dispatched", status(JobStatus::Dispatched))
            .value(":running", status(JobStatus::Running))
            .value(":end", status(end))
            .value(":why", text(why))
            .value(":now", text(now())),
            Change::new(
                run_key(run),
                "RUN".into(),
                "ADD in_use :less",
                "attribute_exists(pk)",
            )
            .value(":less", number(-1)),
            less("PLATFORM".into(), "PLATFORM"),
        ];
        if let Some(repository) = job.repository {
            changes.push(less(repository_key(repository), "USE"));
        }
        Ok(self.change(changes).await?.is_empty())
    }

    /// Ends a run, and lets the next in its group go. False if it had ended,
    /// or has been cancelled since it was read.
    pub(crate) async fn end_run(&self, run: &Run, end: RunStatus) -> Result<bool> {
        let change = || {
            let condition = match run.cancelled_by {
                Some(_) => "#status = :active",
                None => "#status = :active AND attribute_not_exists(cancelled_by)",
            };
            Change::new(
                run_key(&run.id),
                "RUN".into(),
                "SET #status = :end, ended = :now REMOVE active",
                condition,
            )
            .value(":active", status(RunStatus::Active))
            .value(":end", status(end))
            .value(":now", text(now()))
        };
        let Some(group) = &run.group else {
            return Ok(self.change([change()]).await?.is_empty());
        };
        // Its place moves up whenever one before it leaves.
        const TRIES: u32 = 6;
        for _ in 0..TRIES {
            let runs = self.group(group).await?;
            let Some(place) = runs.iter().position(|id| *id == run.id) else {
                // It leaves as it ends, so someone else has just done this.
                return Ok(false);
            };
            let leave = Change::new(
                group.clone(),
                "GROUP".into(),
                &format!("REMOVE run_ids[{place}]"),
                &format!("run_ids[{place}] = :run"),
            )
            .value(":run", text(&run.id));
            match self.change([change(), leave]).await?.first() {
                None => return Ok(true),
                Some(0) => return Ok(false),
                Some(_) => {}
            }
        }
        Err(format!("run {} couldn't leave its group", run.id).into())
    }

    async fn change(&self, changes: impl IntoIterator<Item = Change>) -> Result<Vec<usize>> {
        let mut writes = Vec::new();
        for change in changes {
            let (pk, sk) = change.key;
            let update = Update::builder()
                .table_name(&self.settings.table)
                .key("pk", text(pk))
                .key("sk", text(sk))
                .update_expression(change.update)
                .condition_expression(change.condition)
                .set_expression_attribute_names((!change.names.is_empty()).then_some(change.names))
                .set_expression_attribute_values(Some(change.values))
                .build()?;
            writes.push(TransactWriteItem::builder().update(update).build());
        }
        self.write(writes).await
    }

    /// Does every write or none. Returns those whose conditions didn't hold.
    async fn write(&self, writes: Vec<TransactWriteItem>) -> Result<Vec<usize>> {
        // Runs share one item, so now and then two changes meet there.
        const TRIES: u32 = 6;
        for n in 0..TRIES {
            let write = self.db.transact_write_items();
            let write = write.set_transact_items(Some(writes.clone()));
            let error = match write.send().await {
                Ok(_) => return Ok(Vec::new()),
                Err(error) => error,
            };
            let Some(TransactWriteItemsError::TransactionCanceledException(why)) =
                error.as_service_error()
            else {
                return Err(aws(error));
            };
            let codes = why.cancellation_reasons().iter().map(|r| r.code());
            let codes: Vec<&str> = codes.map(|c| c.unwrap_or("None")).collect();
            let unmet = |code: &&str| *code == "ConditionalCheckFailed";
            if codes.iter().any(unmet) {
                let numbered = codes.iter().enumerate();
                return Ok(numbered.filter(|(_, c)| unmet(c)).map(|(n, _)| n).collect());
            }
            if !codes.contains(&"TransactionConflict") {
                return Err(aws(error));
            }
            tokio::time::sleep(Duration::from_millis(20 << n)).await;
        }
        Err(Error::from(
            "other changes to the table kept getting in the way",
        ))
    }
}

/// Named by its digest, so a stored pipeline never changes.
fn pipeline_key(digest: &str) -> String {
    format!("pipelines/{}.json", digest.replace(':', "-"))
}
