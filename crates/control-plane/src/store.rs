//! Runs and jobs in DynamoDB, and every change that can happen to them.
//!
//! A run and its jobs share a partition. One more item counts what is in use
//! across all runs, and holds the switch that stops new jobs.
//!
//! ```text
//! pk          sk          
//! RUN#<run>   RUN         status, what was asked for, jobs it has in use
//! RUN#<run>   JOB#<job>   status, times, why, its machine and secrets
//! PLATFORM    PLATFORM    jobs and CPUs in use, paused
//! ```
//!
//! A job goes `pending` to `dispatched` to `running` to an end, or straight
//! from `pending` to `skipped`. It is in use between the two.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError;
use aws_sdk_dynamodb::primitives::{DateTime, DateTimeFormat};
use aws_sdk_dynamodb::types::{AttributeValue, Put, TransactWriteItem, Update};
use aws_sdk_s3::primitives::ByteStream;
use pipeline_ir::{Ended, Id, Pipeline, Scalar};
use serde::{Deserialize, Serialize};

use crate::{Error, Platform, Result, aws, machines};

/// DynamoDB changes at most 100 items at once, and the run is one.
pub const MOST_JOBS: usize = 99;

type Item = HashMap<String, AttributeValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Active,
    Succeeded,
    Failed,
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
}

impl JobStatus {
    pub fn ended(self) -> Option<Ended> {
        match self {
            Self::Succeeded => Some(Ended::Succeeded),
            Self::Failed => Some(Ended::Failed),
            Self::Skipped => Some(Ended::NotRun),
            Self::Pending | Self::Dispatched | Self::Running => None,
        }
    }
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
    /// The SHA-256 of the archive of the triggering source, or nothing.
    pub source: String,
    pub parameters: BTreeMap<Id, Scalar>,
    pub submitted_by: String,
    pub created: String,
    pub ended: Option<String>,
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
    /// A limit is reached, or the platform is paused.
    NoRoom,
}

/// The time, as AWS writes it.
pub fn now() -> String {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let seconds = since.unwrap_or(Duration::ZERO).as_secs() as i64;
    let time = DateTime::from_secs(seconds).fmt(DateTimeFormat::DateTime);
    time.expect("a time this century can be written")
}

fn text(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

fn number(value: impl std::fmt::Display) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

/// A status as it's stored.
fn status(status: impl Serialize) -> AttributeValue {
    match serde_json::to_value(status) {
        Ok(serde_json::Value::String(name)) => text(name),
        _ => unreachable!("a status is a name"),
    }
}

fn get(item: &Item, name: &str) -> Option<String> {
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

fn read_run(id: &str, item: &Item) -> Result<Run> {
    Ok(Run {
        id: id.into(),
        status: read_status(item)?,
        pipeline: need(item, "pipeline")?,
        digest: need(item, "digest")?,
        request: need(item, "request")?,
        commit: need(item, "commit")?,
        branch: need(item, "branch")?,
        // Runs from before there were sources don't have it.
        source: get(item, "source").unwrap_or_default(),
        parameters: serde_json::from_str(&need(item, "parameters")?)?,
        submitted_by: need(item, "submitted_by")?,
        created: need(item, "created")?,
        ended: get(item, "ended"),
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
        reason: get(item, "reason"),
        dispatched: get(item, "dispatched"),
        started: get(item, "started"),
        ended: get(item, "ended"),
    })
}

fn run_key(run: &str) -> String {
    format!("RUN#{run}")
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

    /// Adds a run with all its jobs, unless there is one with this ID.
    pub(crate) async fn create_run(&self, run: &Run, pipeline: &Pipeline) -> Result<bool> {
        let mut items = vec![HashMap::from([
            ("pk".to_string(), text(run_key(&run.id))),
            ("sk".into(), text("RUN")),
            ("status".into(), status(run.status)),
            // Only while it's active, so that the index has no other runs.
            ("active".into(), text("yes")),
            ("in_use".into(), number(0)),
            ("pipeline".into(), text(&run.pipeline)),
            ("digest".into(), text(&run.digest)),
            ("request".into(), text(&run.request)),
            ("commit".into(), text(&run.commit)),
            ("branch".into(), text(&run.branch)),
            ("source".into(), text(&run.source)),
            (
                "parameters".into(),
                text(serde_json::to_string(&run.parameters)?),
            ),
            ("submitted_by".into(), text(&run.submitted_by)),
            ("created".into(), text(&run.created)),
        ])];
        items.extend(pipeline.jobs.iter().map(|(id, job)| {
            let cpus = machines::cpus(&job.requires).unwrap_or(job.requires.cpus);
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
    pub(crate) async fn admit(&self, run: &str, job: &Id, cpus: u64) -> Result<Admission> {
        let limits = &self.settings.limits;
        // A job bigger than the limit is refused when it's submitted, but
        // the limit may have come down since.
        let Some(cpus_left) = limits.cpus.checked_sub(cpus) else {
            return Ok(Admission::NoRoom);
        };
        let failed = self
            .change([
                Change::new(
                    run_key(run),
                    job_key(job),
                    "SET #status = :dispatched, dispatched = :now",
                    "#status = :pending",
                )
                .value(":pending", status(JobStatus::Pending))
                .value(":dispatched", status(JobStatus::Dispatched))
                .value(":now", text(now())),
                Change::new(
                    run_key(run),
                    "RUN".into(),
                    "ADD in_use :one",
                    "in_use < :most",
                )
                .value(":one", number(1))
                .value(":most", number(limits.jobs_per_run)),
                Change::new(
                    "PLATFORM".into(),
                    "PLATFORM".into(),
                    "ADD jobs :one, cpus :cpus",
                    // It isn't there until something is first counted.
                    "attribute_not_exists(paused) \
                     AND (attribute_not_exists(jobs) OR jobs < :most) \
                     AND (attribute_not_exists(cpus) OR cpus <= :left)",
                )
                .value(":one", number(1))
                .value(":cpus", number(cpus))
                .value(":most", number(limits.jobs))
                .value(":left", number(cpus_left)),
            ])
            .await?;
        Ok(match failed.first() {
            None => Admission::Admitted,
            Some(0) => Admission::NotPending,
            Some(_) => Admission::NoRoom,
        })
    }

    /// False if the job wasn't waiting.
    pub(crate) async fn skip(&self, run: &str, job: &Id, why: &str) -> Result<bool> {
        let change = Change::new(
            run_key(run),
            job_key(job),
            "SET #status = :skipped, reason = :why, ended = :now",
            "#status = :pending",
        )
        .value(":pending", status(JobStatus::Pending))
        .value(":skipped", status(JobStatus::Skipped))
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
            let again = change("SET task_token = :token", "attempt = :attempt");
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
        job: &Id,
        cpus: u64,
        end: JobStatus,
        why: &str,
    ) -> Result<bool> {
        let failed = self
            .change([
                Change::new(
                    run_key(run),
                    job_key(job),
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
                Change::new(
                    "PLATFORM".into(),
                    "PLATFORM".into(),
                    "ADD jobs :less, cpus :cpus",
                    "attribute_exists(pk)",
                )
                .value(":less", number(-1))
                .value(":cpus", number(-i128::from(cpus))),
            ])
            .await?;
        Ok(failed.is_empty())
    }

    pub(crate) async fn end_run(&self, run: &str, end: RunStatus) -> Result<bool> {
        let change = Change::new(
            run_key(run),
            "RUN".into(),
            "SET #status = :end, ended = :now REMOVE active",
            "#status = :active",
        )
        .value(":active", status(RunStatus::Active))
        .value(":end", status(end))
        .value(":now", text(now()));
        Ok(self.change([change]).await?.is_empty())
    }

    async fn change<const N: usize>(&self, changes: [Change; N]) -> Result<Vec<usize>> {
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
