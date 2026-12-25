//! Writes down what happened to a job.

use pipeline_ir::Id;
use serde::Deserialize;
use serde_json::Value;

use crate::{JobStatus, Platform, Result};

#[derive(Deserialize)]
struct Subject {
    run: String,
    job: Id,
}

/// From a job's state machine.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Started(Subject),
    Finished {
        #[serde(flatten)]
        subject: Subject,
        outcome: Outcome,
    },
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
    match serde_json::from_value(event)? {
        Event::Started(Subject { run, job }) => {
            if !platform.start(&run, &job).await? {
                // Step Functions tries again if an answer gets lost.
                let status = status(platform, &run, &job).await?.0;
                if status != JobStatus::Running {
                    return Err(format!("job '{job}' can't start: it is {status:?}").into());
                }
            }
        }
        Event::Finished { subject, outcome } => {
            let (end, why) = match outcome {
                Outcome::Ended { status, reason } => match status {
                    End::Succeeded => (JobStatus::Succeeded, reason),
                    End::Failed => (JobStatus::Failed, reason),
                },
                Outcome::Broken { error, cause } => {
                    // Whole causes can be long, and are in the execution.
                    let cause: String = cause.chars().take(500).collect();
                    (
                        JobStatus::Failed,
                        format!("the platform failed: {error}: {cause}"),
                    )
                }
            };
            finish(platform, subject, end, &why).await?;
        }
    }
    Ok(Value::Null)
}

async fn status(platform: &Platform, run: &str, job: &Id) -> Result<(JobStatus, u64)> {
    let found = platform.run(run).await?;
    let job = found.as_ref().and_then(|(_, jobs)| jobs.get(job));
    let job = job.ok_or("no such job")?;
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
