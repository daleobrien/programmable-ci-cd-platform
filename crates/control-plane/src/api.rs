//! The HTTP API. API Gateway has already checked who is calling.

use std::collections::BTreeMap;

use aws_sdk_cloudwatchlogs::operation::get_log_events::GetLogEventsError;
use pipeline_ir::{Id, Origin, Source};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::Priority;
use crate::files::{output_key, source_key};
use crate::store::{group_key, now};
use crate::worker::stream;
use crate::{Job, JobStatus, Platform, Result, Run, RunStatus, aws, check, hash};

/// More than this wouldn't fit beside the rest of a run.
const MOST_PARAMETER_BYTES: usize = 100_000;

/// In one answer.
const MOST_RUNS: i32 = 50;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    route_key: String,
    #[serde(default)]
    path_parameters: BTreeMap<String, String>,
    #[serde(default)]
    query_string_parameters: BTreeMap<String, String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    is_base64_encoded: bool,
    request_context: Context,
}

#[derive(Deserialize)]
struct Context {
    authorizer: Authorizer,
}

#[derive(Deserialize)]
struct Authorizer {
    iam: Caller,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Caller {
    user_arn: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    /// The same key from the same caller is the same run, so that a request
    /// can safely be sent again.
    idempotency_key: String,
    /// Kept as it was sent, since reading it as any JSON would hide a name
    /// that is there twice.
    pipeline: Box<RawValue>,
    commit: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    uncommitted: bool,
    #[serde(default = "yes")]
    use_caches: bool,
    #[serde(default)]
    priority: Priority,
    /// The SHA-256 of the triggering source's archive, already uploaded.
    source: Option<String>,
    #[serde(default)]
    parameters: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(event)?;
    let (status, body) = match request.route_key.as_str() {
        "POST /runs" => submit(platform, &request).await?,
        "GET /runs" => list(platform, &request).await?,
        "GET /runs/{run}" => {
            let id = request.path_parameters.get("run");
            match platform.run(id.map_or("", |id| id)).await? {
                Some((run, jobs)) => (200, view(platform, &run, &jobs).await?),
                None => (404, errors(["no such run"])),
            }
        }
        "POST /runs/{run}/cancel" => cancel(platform, &request).await?,
        "POST /sources" => match serde_json::from_str::<Upload>(&request.body) {
            Ok(Upload { sha256 }) if is_hash(&sha256) => {
                let key = source_key(&sha256);
                (200, platform.link_to_write(key, Some(&sha256)).await?)
            }
            Ok(_) => (400, errors(["sha256: must be 64 digits"])),
            Err(e) => (400, errors([e.to_string()])),
        },
        "GET /runs/{run}/jobs/{job}/logs" => logs(platform, &request).await?,
        "GET /runs/{run}/jobs/{job}/outputs/{output}" => output(platform, &request).await?,
        "POST /pause" => {
            platform.pause(true).await?;
            println!("paused by {}", caller(&request));
            (200, json!({ "paused": true }))
        }
        "POST /resume" => {
            platform.pause(false).await?;
            println!("resumed by {}", caller(&request));
            (200, json!({ "paused": false }))
        }
        _ => (404, errors(["no such route"])),
    };
    Ok(json!({
        "statusCode": status,
        "headers": { "content-type": "application/json" },
        "body": body.to_string(),
    }))
}

async fn list(platform: &Platform, request: &Request) -> Result<(u16, Value)> {
    let after = request.query_string_parameters.get("after");
    let found = platform.runs(after.map(String::as_str), MOST_RUNS).await?;
    let Some((runs, next)) = found else {
        return Ok((400, errors(["after: isn't from an earlier answer"])));
    };
    let runs = runs.iter().map(|run| {
        json!({
            "run": run.id,
            "status": run.status,
            "pipeline": run.pipeline,
            "commit": run.commit,
            "branch": run.branch,
            "project": run.project,
            "created": run.created,
            "ended": run.ended,
            "event": run.event(),
            "pull_request": run.origin.as_ref().and_then(|o| o.pull_request),
        })
    });
    let runs: Vec<Value> = runs.collect();
    Ok((200, json!({ "runs": runs, "next": next })))
}

/// Asks for a run to be stopped. The scheduler does it, as nothing here may
/// change a run.
async fn cancel(platform: &Platform, request: &Request) -> Result<(u16, Value)> {
    let id = request.path_parameters.get("run");
    let Some((run, _)) = platform.run(id.map_or("", |id| id)).await? else {
        return Ok((404, errors(["no such run"])));
    };
    // Asked again, it may have been stopped by now.
    if matches!(run.status, RunStatus::Succeeded | RunStatus::Failed) {
        return Ok((409, errors(["the run is already over"])));
    }
    if run.status == RunStatus::Active && run.cancelled_by.is_none() {
        let message = json!({ "run": run.id, "cancel": caller(request) });
        platform.tell_scheduler(message).await?;
    }
    Ok((202, json!({ "run": run.id })))
}

fn caller(request: &Request) -> &str {
    &request.request_context.authorizer.iam.user_arn
}

pub(crate) fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The run and job that an address names, if there are such.
async fn named(platform: &Platform, request: &Request) -> Result<Option<(Run, Id, Job)>> {
    let part = |name: &str| request.path_parameters.get(name).cloned();
    let (run, job) = (
        part("run").unwrap_or_default(),
        part("job").unwrap_or_default(),
    );
    let found = platform.run(&run).await?;
    let id = Id::try_from(job).ok();
    Ok(found.zip(id).and_then(|((run, mut jobs), id)| {
        let job = jobs.remove(&id)?;
        Some((run, id, job))
    }))
}

/// Some of what a job printed, and where to go on from. At the end, going on
/// gives nothing until there is more.
async fn logs(platform: &Platform, request: &Request) -> Result<(u16, Value)> {
    let Some((run, id, job)) = named(platform, request).await? else {
        return Ok((404, errors(["no such job"])));
    };
    let nothing = json!({ "lines": [], "next": null, "status": job.status });
    if job.started.is_none() {
        return Ok((200, nothing));
    }
    let get = platform.logs.get_log_events().start_from_head(true);
    let got = get
        .log_group_name(&platform.settings.job_logs)
        .log_stream_name(stream(&run.id, &id))
        .set_next_token(request.query_string_parameters.get("after").cloned())
        .send()
        .await;
    let got = match got {
        Ok(got) => got,
        Err(e) => match e.as_service_error() {
            Some(GetLogEventsError::ResourceNotFoundException(_)) => return Ok((200, nothing)),
            Some(GetLogEventsError::InvalidParameterException(_)) => {
                return Ok((400, errors(["after: isn't from an earlier answer"])));
            }
            _ => return Err(aws(e)),
        },
    };
    let lines = got
        .events()
        .iter()
        .map(|line| json!({ "time": line.timestamp(), "text": line.message() }));
    let lines: Vec<Value> = lines.collect();
    let next = got.next_forward_token();
    Ok((
        200,
        json!({ "lines": lines, "next": next, "status": job.status }),
    ))
}

async fn output(platform: &Platform, request: &Request) -> Result<(u16, Value)> {
    let found = named(platform, request).await?;
    let Some((run, id, _)) = found.filter(|(_, _, j)| j.status == JobStatus::Succeeded) else {
        return Ok((404, errors(["no such job, or it hasn't succeeded"])));
    };
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let mut outputs = pipeline.jobs[&id].outputs.iter();
    let name = request.path_parameters.get("output");
    match outputs.find(|(id, _)| name.is_some_and(|n| n == id.as_str())) {
        Some((name, output)) => {
            let key = output_key(&run.id, &id, name, output)?;
            Ok((200, platform.link_to_read(key).await?))
        }
        None => Ok((404, errors(["no such output"]))),
    }
}

fn errors<T: Into<Value>>(all: impl IntoIterator<Item = T>) -> Value {
    json!({ "errors": all.into_iter().map(Into::into).collect::<Vec<Value>>() })
}

async fn submit(platform: &Platform, request: &Request) -> Result<(u16, Value)> {
    if request.is_base64_encoded {
        return Ok((400, errors(["send JSON, as application/json"])));
    }
    let submission: Submission = match serde_json::from_str(&request.body) {
        Ok(submission) => submission,
        Err(e) => return Ok((400, errors([e.to_string()]))),
    };
    let pipeline = match pipeline_ir::parse(submission.pipeline.get()) {
        Ok(pipeline) => pipeline,
        Err(e) => return Ok((400, errors(e.to_string().lines()))),
    };

    let mut wrong: Vec<String> = Vec::new();
    if !(1..=128).contains(&submission.idempotency_key.len()) {
        wrong.push("idempotency_key: must have 1 to 128 characters".into());
    }
    let hex = submission.commit.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex || !matches!(submission.commit.len(), 40 | 64) {
        wrong.push("commit: must be a full commit ID".into());
    }
    if submission.branch.len() > 255 {
        wrong.push("branch: is too long".into());
    }
    if submission.project.len() > 255 {
        wrong.push("project: is too long".into());
    }
    let given = submission.parameters.iter();
    if given.map(|(k, v)| k.len() + v.len()).sum::<usize>() > MOST_PARAMETER_BYTES {
        wrong.push("parameters: are too long".into());
    }
    let mut inputs = pipeline.jobs.values().flat_map(|job| &job.inputs);
    let needs_source = inputs.any(|input| match &input.from {
        Origin::Source(id) => matches!(pipeline.sources[id], Source::Triggering { .. }),
        Origin::JobOutput(_) => false,
    });
    match &submission.source {
        Some(hash) if !is_hash(hash) => wrong.push("source: must be 64 digits".into()),
        Some(hash) if !platform.is_there(source_key(hash)).await? => {
            wrong.push("source: hasn't been uploaded".into());
        }
        None if needs_source => wrong.push("source: is needed by this pipeline".into()),
        _ => {}
    }
    let problems = check(&pipeline, &platform.settings.limits);
    wrong.extend(problems.iter().map(|p| p.to_string()));
    let parameters = match pipeline.values(&submission.parameters) {
        Ok(values) => values,
        Err(why) => {
            wrong.extend(why.lines().map(String::from));
            BTreeMap::new()
        }
    };
    if !wrong.is_empty() {
        return Ok((400, errors(wrong)));
    }

    let caller = caller(request);
    let digest = pipeline_ir::digest(&pipeline);
    let source = submission.source.unwrap_or_default();
    let group = pipeline.concurrency.as_ref();
    let run = Run {
        group: group.map(|c| group_key(&submission.project, c, &submission.branch)),
        cancelled_by: None,
        id: hash(&[caller, &submission.idempotency_key])[..32].into(),
        status: RunStatus::Active,
        pipeline: pipeline.name.to_string(),
        request: hash(&[
            &digest,
            &submission.commit,
            &submission.branch,
            &submission.project,
            &format!(
                "{} {} {:?}",
                submission.uncommitted, submission.use_caches, submission.priority
            ),
            &source,
            &serde_json::to_string(&parameters)?,
        ]),
        digest,
        commit: submission.commit,
        branch: submission.branch,
        project: submission.project,
        uncommitted: submission.uncommitted,
        use_caches: submission.use_caches,
        priority: submission.priority,
        source,
        parameters,
        submitted_by: caller.into(),
        created: now(),
        ended: None,
        origin: None,
        left_out: Vec::new(),
    };
    let (created, there, jobs) = platform.begin(&run, &pipeline).await?;
    if there.request != run.request {
        let why = "idempotency_key: was used for a different run";
        return Ok((409, errors([why])));
    }
    Ok((
        if created { 201 } else { 200 },
        view(platform, &there, &jobs).await?,
    ))
}

/// A run as callers see it.
async fn view(platform: &Platform, run: &Run, jobs: &BTreeMap<Id, Job>) -> Result<Value> {
    // The run that has its group, until it's this one.
    let first = match &run.group {
        Some(group) if run.status == RunStatus::Active => {
            platform.group(group).await?.into_iter().next()
        }
        _ => None,
    };
    let waiting_for = first.filter(|first| *first != run.id);
    let jobs = jobs.iter().map(|(id, job)| {
        let job = json!({
            "status": job.status,
            "reason": job.reason.as_deref().filter(|why| !why.is_empty()),
            "instance": job.instance,
            "machine": job.machine,
            "market": job.market,
            "image": job.image,
            "attempt": job.attempt,
            "dispatched": job.dispatched,
            "started": job.started,
            "ended": job.ended,
        });
        (id.to_string(), job)
    });
    Ok(json!({
        "run": run.id,
        "status": run.status,
        "pipeline": run.pipeline,
        "digest": run.digest,
        "commit": run.commit,
        "branch": run.branch,
        "project": run.project,
        "uncommitted": run.uncommitted,
        "priority": run.priority,
        "parameters": run.parameters,
        "submitted_by": run.submitted_by,
        "created": run.created,
        "ended": run.ended,
        "waiting_for": waiting_for,
        "cancelled_by": run.cancelled_by,
        "event": run.event(),
        "pull_request": run.origin.as_ref().and_then(|o| o.pull_request),
        "left_out": run.left_out,
        "jobs": jobs.collect::<serde_json::Map<_, _>>(),
    }))
}
