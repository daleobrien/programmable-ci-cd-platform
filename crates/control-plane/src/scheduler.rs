//! Moves a run on: skips jobs, starts jobs, and ends the run.

use std::collections::BTreeMap;

use aws_sdk_sfn::operation::start_execution::StartExecutionError;
use pipeline_ir::{Ended, Id, Next, Start};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::launcher::SPARE_SECONDS;
use crate::recorder::Tries;
use crate::store::Admission;
use crate::{Job, JobStatus, Platform, Result, RunStatus, aws, hash};

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "Records")]
    records: Vec<Record>,
}

#[derive(Deserialize)]
struct Record {
    body: String,
}

#[derive(Deserialize)]
struct Message {
    run: String,
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let event: Event = serde_json::from_value(event)?;
    for record in event.records {
        let message: Message = serde_json::from_str(&record.body)?;
        advance(platform, &message.run).await?;
    }
    Ok(Value::Null)
}

fn ended(jobs: &BTreeMap<Id, Job>) -> BTreeMap<Id, Ended> {
    let ended = jobs
        .iter()
        .map(|(id, j)| Some((id.clone(), j.status.ended()?)));
    ended.flatten().collect()
}

/// Does whatever a run needs next. Safe to do again at any point, or twice at
/// once: a step that someone else has done changes nothing.
async fn advance(platform: &Platform, id: &str) -> Result<()> {
    let Some((run, mut jobs)) = platform.run(id).await? else {
        return Err(format!("no run '{id}'").into());
    };
    if run.status != RunStatus::Active {
        return Ok(());
    }
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let start = Start {
        event: "manual".into(),
        branch: run.branch,
        parameters: run.parameters,
    };

    // Again after a skip, since that may settle others.
    loop {
        let before = ended(&jobs);
        for (name, job) in &mut jobs {
            if job.status == JobStatus::Pending
                && let Next::Skip(why) = pipeline.next(name, &before, &start)
            {
                // If it wasn't waiting any more, then someone else found
                // the same: how earlier jobs ended doesn't change.
                platform.skip(id, name, &why).await?;
                job.status = JobStatus::Skipped;
            }
        }
        if ended(&jobs).len() == before.len() {
            break;
        }
    }

    let before = ended(&jobs);
    for (name, job) in &mut jobs {
        if job.status == JobStatus::Pending && pipeline.next(name, &before, &start) == Next::Run {
            match platform.admit(id, name, job.cpus).await? {
                Admission::Admitted => job.status = JobStatus::Dispatched,
                Admission::NotPending => {}
                // Not a smaller one instead, or a big job might never start.
                // The waker brings the run back here.
                Admission::NoRoom => break,
            }
        }
    }

    // Including any that an earlier attempt marked, and then didn't start.
    for (name, _) in jobs
        .iter()
        .filter(|(_, j)| j.status == JobStatus::Dispatched)
    {
        let seconds = pipeline.jobs[name].timeout_seconds;
        execute(platform, id, name, seconds).await?;
    }

    let ended = ended(&jobs);
    if ended.len() == jobs.len() {
        let failed = ended
            .iter()
            .any(|(id, e)| pipeline.counts_as_failure(id, *e));
        let end = if failed {
            RunStatus::Failed
        } else {
            RunStatus::Succeeded
        };
        platform.end_run(id, end).await?;
    }
    Ok(())
}

/// Starts a job's state machine, unless it has been already. Its name comes
/// from the job, and Step Functions won't use one twice.
async fn execute(platform: &Platform, run: &str, job: &Id, seconds: u64) -> Result<()> {
    // The job's own limit comes first, unless its machine is in trouble.
    let timeout = seconds + SPARE_SECONDS;
    let input = json!({ "run": run, "job": job, "timeout": timeout, "tries": Tries::FIRST });
    let start = platform.sfn.start_execution();
    let started = start
        .state_machine_arn(&platform.settings.state_machine)
        .name(hash(&[run, job.as_str()]))
        .input(input.to_string())
        .send()
        .await;
    match started {
        Ok(_) => Ok(()),
        Err(e) => match e.as_service_error() {
            Some(StartExecutionError::ExecutionAlreadyExists(_)) => Ok(()),
            _ => Err(aws(e)),
        },
    }
}
