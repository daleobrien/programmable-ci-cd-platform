//! Moves a run on: skips jobs, starts jobs, and ends the run.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use aws_sdk_sfn::operation::start_execution::StartExecutionError;
use pipeline_ir::{Ended, Id, Next, Pipeline, Start};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::files::source_key;
use crate::launcher::SPARE_SECONDS;
use crate::recorder::Tries;
use crate::secrets;
use crate::store::{Admission, run_at};
use crate::{Job, JobStatus, Platform, Result, Run, RunStatus, aws, hash};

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
    /// Nothing, for what is about the whole platform.
    #[serde(default)]
    run: String,
    /// Who wants it cancelled, if someone does.
    #[serde(default)]
    cancel: Option<String>,
    /// Who wants what didn't succeed to run again.
    #[serde(default)]
    again: Option<String>,
    /// The only job that either is about, if it isn't the whole run.
    #[serde(default)]
    job: Option<Id>,
    /// Whether to let no more jobs start, or to let them again.
    #[serde(default)]
    pause: Option<Pause>,
}

#[derive(Deserialize)]
struct Pause {
    paused: bool,
    by: String,
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let event: Event = serde_json::from_value(event)?;
    for record in event.records {
        let message: Message = serde_json::from_str(&record.body)?;
        if let Some(Pause { paused, by }) = &message.pause {
            platform.pause(*paused).await?;
            let what = if *paused { "paused" } else { "resumed" };
            println!("{what} by {by}");
            // The waker sees to the rest.
            continue;
        }
        let (run, job) = (&message.run, message.job.as_ref());
        match (&message.cancel, job) {
            (Some(by), None) if platform.cancel(run, by).await? => {
                println!("{run} is cancelled by {by}");
            }
            (Some(by), Some(job)) if platform.stop_job(run, job, &why(by)).await? => {
                println!("{run} {job} is cancelled by {by}");
            }
            _ => {}
        }
        if let Some(by) = &message.again {
            again(platform, run, job, by).await?;
        }
        // One run's end can let another go. If this stops part way, the waker
        // sees to the rest.
        let mut next = VecDeque::from([message.run]);
        while let Some(run) = next.pop_front() {
            next.extend(advance(platform, &run).await?);
        }
    }
    Ok(Value::Null)
}

fn ended(jobs: &BTreeMap<Id, Job>) -> BTreeMap<Id, Ended> {
    let ended = jobs
        .iter()
        .map(|(id, j)| Some((id.clone(), j.status.ended()?)));
    ended.flatten().collect()
}

/// Has a job that didn't succeed run again, with what it needs and what was
/// skipped for want of it. Or else all that didn't succeed, in a run that
/// didn't. What succeeded isn't done again, and its outputs are still used.
async fn again(platform: &Platform, id: &str, job: Option<&Id>, by: &str) -> Result<()> {
    let Some((run, jobs)) = platform.run(id).await? else {
        return Ok(());
    };
    // One that is being stopped has to end first, and nobody presses a button
    // for a job that it could be waiting for.
    if run.cancelled_by.is_some() && run.status == RunStatus::Active {
        return Ok(());
    }
    if !run.source.is_empty() && !platform.is_there(source_key(&run.source)).await? {
        println!("{id} can't run again, as its source has been deleted");
        return Ok(());
    }
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let failed = |id: &Id| {
        let over = jobs[id]
            .status
            .ended()
            .is_some_and(|e| e != Ended::Succeeded);
        over && !run.left_out.contains(id)
    };
    let chosen: BTreeSet<&Id> = match job {
        None if run.status == RunStatus::Succeeded => BTreeSet::new(),
        None => jobs.keys().filter(|id| failed(id)).collect(),
        Some(job) => match jobs.get_key_value(job).filter(|(id, _)| failed(id)) {
            Some((job, _)) => around(&pipeline, job, failed),
            None => BTreeSet::new(),
        },
    };
    if chosen.is_empty() {
        return Ok(());
    }
    let chosen: Vec<(&Id, &Job)> = chosen.into_iter().map(|id| (id, &jobs[id])).collect();
    if platform.run_again(&run, &chosen).await? {
        println!("{id}: {} jobs run again for {by}", chosen.len());
    }
    Ok(())
}

/// A job, all that has to go right before it, and all that waited for it.
fn around<'a>(
    pipeline: &'a Pipeline,
    job: &'a Id,
    failed: impl Fn(&Id) -> bool,
) -> BTreeSet<&'a Id> {
    let mut chosen = BTreeSet::from([job]);
    let mut more = vec![job];
    while let Some(next) = more.pop() {
        for before in pipeline.jobs[next].dependencies() {
            let blocks = failed(before) && !pipeline.jobs[before].allow_failure;
            if blocks && chosen.insert(before) {
                more.push(before);
            }
        }
    }
    loop {
        let after = pipeline.jobs.iter().filter(|(id, after)| {
            failed(id) && !chosen.contains(id) && after.dependencies().any(|d| chosen.contains(d))
        });
        let after: Vec<&Id> = after.map(|(id, _)| id).collect();
        if after.is_empty() {
            return chosen;
        }
        chosen.extend(after);
    }
}

/// Whether a run has all the room on the platform that it could use now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Room {
    Enough,
    /// There may be some, but another run is to have it first.
    Behind,
    /// It is first, and there is none.
    Full,
}

/// Does whatever a run needs next. Safe to do again at any point, or twice at
/// once: a step that someone else has done changes nothing. Gives the runs to
/// look at after this.
async fn advance(platform: &Platform, id: &str) -> Result<Vec<String>> {
    let Some((run, jobs)) = platform.run(id).await? else {
        return Err(format!("no run '{id}'").into());
    };
    let (queue, place) = (platform.queue().await?, run.place());
    let ahead = queue.first().is_some_and(|first| *first < place);
    let (mut next, room) = match run.status {
        RunStatus::Active => step(platform, &run, jobs, ahead).await?,
        _ => (Vec::new(), Room::Enough),
    };
    // Whatever became of the run, or it could keep others waiting for ever.
    let waiting = room != Room::Enough;
    if waiting != queue.contains(&place) {
        platform.set_waiting(&place, waiting).await?;
    }
    // This may be the only sign that a job has ended and left room. Each time
    // round, a run leaves the queue or finds that there is none.
    if room != Room::Full {
        next.extend(platform.queue().await?.first().map(|first| run_at(first)));
    }
    // GitHub shows how it's going. This is each minute while it's active, in
    // case it couldn't be told the last time.
    if let Some(origin) = &run.origin {
        platform.tell_github(origin.repository, Some(id)).await?;
    }
    Ok(next)
}

/// Does it for a run that isn't over. `ahead` is whether another is to have
/// any room before it.
async fn step(
    platform: &Platform,
    run: &Run,
    mut jobs: BTreeMap<Id, Job>,
    ahead: bool,
) -> Result<(Vec<String>, Room)> {
    let id = run.id.as_str();
    let pipeline = platform.load_pipeline(&run.digest).await?;
    if let Some(by) = &run.cancelled_by {
        jobs = stop(platform, id, &jobs, by).await?;
    } else if let Some(group) = &run.group {
        let runs = platform.group(group).await?;
        let ahead = runs.iter().take_while(|other| *other != id);
        let ahead: Vec<String> = ahead.cloned().collect();
        if !ahead.is_empty() {
            let newest = pipeline.concurrency.is_some_and(|c| c.cancel_in_progress);
            let told = match newest {
                true => replace(platform, ahead, id).await?,
                false => Vec::new(),
            };
            return Ok((told, Room::Enough));
        }
    }
    let start = Start {
        event: run.event().into(),
        branch: run.branch.clone(),
        parameters: run.parameters.clone(),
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
            // Before it has a machine. What gives secrets out checks this too.
            if job.status == JobStatus::Pending
                && secrets::kept_from(run, &pipeline.jobs[name])
                && pipeline.next(name, &before, &start) == Next::Run
            {
                platform.refuse(id, name, secrets::NOT_HERE).await?;
                job.status = JobStatus::Failed;
            }
        }
        if ended(&jobs).len() == before.len() {
            break;
        }
    }

    let before = ended(&jobs);
    let in_use = |job: &&Job| matches!(job.status, JobStatus::Dispatched | JobStatus::Running);
    let mut in_use = jobs.values().filter(in_use).count() as u64;
    let share = match run.counts_for() {
        Some(id) => Some((id, platform.repository(id).await?)),
        None => None,
    };
    let share = share.as_ref().map(|(id, most)| (*id, most));
    let mut room = Room::Enough;
    for (name, job) in &mut jobs {
        if job.status == JobStatus::Pending && pipeline.next(name, &before, &start) == Next::Run {
            if in_use >= platform.settings.limits.jobs_per_run {
                break;
            }
            if ahead {
                room = Room::Behind;
                break;
            }
            match platform.admit(id, name, job.cpus, share).await? {
                Admission::Admitted => {
                    job.status = JobStatus::Dispatched;
                    in_use += 1;
                }
                Admission::NotPending => {}
                // Not a smaller one instead, or a big job might never start.
                Admission::NoRoom => {
                    room = Room::Full;
                    break;
                }
                Admission::NotThisRun => break,
            }
        }
    }

    // Including any that an earlier attempt marked, and then didn't start.
    for (name, job) in jobs
        .iter()
        .filter(|(_, j)| j.status == JobStatus::Dispatched)
    {
        let seconds = pipeline.jobs[name].timeout_seconds;
        execute(platform, id, name, job, seconds).await?;
    }

    let ended = ended(&jobs);
    if ended.len() == jobs.len() {
        let failed = ended
            .iter()
            .any(|(id, e)| pipeline.counts_as_failure(id, *e));
        // One that got to its end before it could be stopped is not cancelled.
        let end = if jobs.values().any(|j| j.status == JobStatus::Cancelled) {
            RunStatus::Cancelled
        } else if failed {
            RunStatus::Failed
        } else {
            RunStatus::Succeeded
        };
        return Ok((end_run(platform, run, end).await?, Room::Enough));
    }
    Ok((Vec::new(), room))
}

/// Gives the run that may go now, if there is one.
async fn end_run(platform: &Platform, run: &Run, end: RunStatus) -> Result<Vec<String>> {
    let ended = platform.end_run(run, end).await?;
    match &run.group {
        Some(group) if ended => Ok(platform.group(group).await?.into_iter().take(1).collect()),
        _ => Ok(Vec::new()),
    }
}

/// Cancels the runs before one that is to take their place. It still waits
/// for them to end. Gives those that are to be told.
async fn replace(platform: &Platform, ahead: Vec<String>, by: &str) -> Result<Vec<String>> {
    let mut told = Vec::new();
    for run in ahead {
        if platform.cancel(&run, by).await? {
            println!("{run} is cancelled by {by}");
            told.push(run);
        }
    }
    Ok(told)
}

/// Has a cancelled run's jobs end, and gives how they are after that.
async fn stop(
    platform: &Platform,
    run: &str,
    jobs: &BTreeMap<Id, Job>,
    by: &str,
) -> Result<BTreeMap<Id, Job>> {
    for (id, job) in jobs {
        if job.status.ended().is_none() && !job.stopping {
            platform.cancel_job(run, id, &why(by)).await?;
        }
    }
    // One read as waiting may have been let in just before the run was
    // cancelled.
    let (_, jobs) = platform.run(run).await?.ok_or("the run has gone")?;
    Ok(jobs)
}

/// Why a job was cancelled: by a newer run, or by someone.
pub fn why(by: &str) -> String {
    // What a run's ID looks like, and an ARN never does.
    let run = by.len() == 32 && by.bytes().all(|b| b.is_ascii_hexdigit());
    match run {
        true => format!("run {by} took its place"),
        false => format!("stopped by {by}"),
    }
}

/// Starts a job's state machine, unless it has been already. Its name comes
/// from the job, and Step Functions won't use one twice.
async fn execute(platform: &Platform, run: &str, id: &Id, job: &Job, seconds: u64) -> Result<()> {
    let name = match job.again {
        0 => hash(&[run, id.as_str()]),
        n => hash(&[run, id.as_str(), &n.to_string()]),
    };
    // The job's own limit comes first, unless its machine is in trouble.
    let timeout = seconds + SPARE_SECONDS;
    let input =
        json!({ "run": run, "job": id, "timeout": timeout, "tries": Tries::after(job.before) });
    let start = platform.sfn.start_execution();
    let started = start
        .state_machine_arn(&platform.settings.state_machine)
        .name(name)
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
