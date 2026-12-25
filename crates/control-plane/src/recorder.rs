//! Writes down what happened to a job.

use pipeline_ir::Id;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scheduler;
use crate::{JobStatus, Platform, Result};

#[derive(Deserialize)]
struct Subject {
    run: String,
    job: Id,
}

/// From a job's state machine.
#[derive(Deserialize)]
struct Finished {
    #[serde(flatten)]
    subject: Subject,
    outcome: Outcome,
    tries: Tries,
}

/// How often a job has been tried. The state machine keeps it, and gives it
/// back, so that asking twice about one attempt gets the same answer twice.
#[derive(Clone, Deserialize, Serialize)]
pub struct Tries {
    /// The one that has just ended, from 1.
    attempt: u64,
    /// How many of them each allowance for retries has paid for.
    lost: u64,
    failed: u64,
}

impl Tries {
    pub const FIRST: Self = Self {
        attempt: 1,
        lost: 0,
        failed: 0,
    };
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Outcome {
    Ended {
        status: End,
        reason: String,
    },
    /// How Step Functions describes a step that failed.
    Broken {
        #[serde(rename = "Error")]
        error: String,
        #[serde(rename = "Cause", default)]
        cause: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum End {
    Succeeded,
    Failed,
    /// It failed, and would only do the same again.
    Broken,
    /// The machine is being taken away.
    Lost,
}

/// From EventBridge, for a state machine that stopped without saying how its
/// job ended, for instance because someone stopped it.
#[derive(Deserialize)]
struct Stopped {
    status: String,
    input: String,
}

pub async fn handle(platform: &Platform, mut event: Value) -> Result<Value> {
    if let Some(detail) = event.get_mut("detail") {
        let stopped: Stopped = serde_json::from_value(detail.take())?;
        let subject = serde_json::from_str(&stopped.input)?;
        let why = format!("the platform lost it: {}", stopped.status.to_lowercase());
        finish(platform, subject, JobStatus::Failed, &why).await?;
        return Ok(Value::Null);
    }
    let Finished {
        subject,
        outcome,
        mut tries,
    } = serde_json::from_value(event)?;
    let (end, why) = match outcome {
        Outcome::Ended { status, reason } => (status, reason),
        Outcome::Broken { error, cause } => (End::Lost, explain(&error, &cause)),
    };
    let Subject { run, job } = &subject;
    let (found, jobs) = platform.run(run).await?.ok_or("no such run")?;
    let over = jobs.get(job).is_none_or(|j| j.status.ended().is_some());
    if let Some(by) = &found.cancelled_by
        && !matches!(end, End::Succeeded)
    {
        finish(platform, subject, JobStatus::Cancelled, &scheduler::why(by)).await?;
        return Ok(json!({ "again": false }));
    }
    if !over && !matches!(end, End::Succeeded | End::Broken) {
        let pipeline = platform.load_pipeline(&found.digest).await?;
        let retry = &pipeline.jobs[job].retry;
        let (used, allowed) = match end {
            End::Lost => (&mut tries.lost, retry.infrastructure_loss),
            _ => (&mut tries.failed, retry.command_failure),
        };
        if *used < allowed {
            *used += 1;
            tries.attempt += 1;
            println!("{run} {job}: {why}; trying again");
            return Ok(json!({ "again": true, "wait": retry.backoff_seconds, "tries": tries }));
        }
    }
    let end = match end {
        End::Succeeded => JobStatus::Succeeded,
        End::Failed | End::Broken | End::Lost => JobStatus::Failed,
    };
    finish(platform, subject, end, &why).await?;
    Ok(json!({ "again": false }))
}

/// What went wrong with the platform, for whoever started the run.
fn explain(error: &str, cause: &str) -> String {
    match error {
        // A job's own limit is kept by its worker, so this is nearly always
        // silence. Step Functions gives it the first name, whatever its
        // documentation says.
        "States.Timeout" | "States.HeartbeatTimeout" => {
            "its machine stopped answering, or never started".into()
        }
        _ => {
            // Whole causes can be long, and are in the execution.
            let cause: String = cause.chars().take(500).collect();
            format!("the platform failed: {error}: {cause}")
        }
    }
}

async fn status(platform: &Platform, run: &str, job: &Id) -> Result<(JobStatus, u64)> {
    let job = platform.job(run, job).await?.ok_or("no such job")?;
    Ok((job.status, job.cpus))
}

async fn finish(platform: &Platform, subject: Subject, end: JobStatus, why: &str) -> Result<()> {
    let Subject { run, job } = subject;
    let (_, cpus) = status(platform, &run, &job).await?;
    if !platform.finish(&run, &job, cpus, end, why).await? {
        // The first account of how a job ended stands.
        let (status, _) = status(platform, &run, &job).await?;
        if status.ended().is_none() {
            return Err(format!("job '{job}' can't end: it is {status:?}").into());
        }
    }
    // Even if it had ended, in case that is as far as an earlier attempt got.
    platform.run_changed(&run).await
}
