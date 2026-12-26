//! What the program on a job's machine can ask for.
//!
//! These requests aren't signed, as the machine has no AWS credentials. It
//! shows a token instead, good for its one job and only while that runs. A
//! job can do as it likes on its machine, and so could use the token too:
//! nothing here may let it reach beyond itself.

use std::collections::BTreeMap;

use aws_sdk_cloudwatchlogs::operation::create_log_stream::CreateLogStreamError;
use aws_sdk_cloudwatchlogs::types::InputLogEvent;
use aws_sdk_sfn::operation::send_task_heartbeat::SendTaskHeartbeatError;
use aws_sdk_sfn::operation::send_task_success::SendTaskSuccessError;
use pipeline_ir::{Id, Origin, Source};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::is_hash;
use crate::files::{branches, cache_key, checkpoint_key, keeps_no_caches, output_key, source_key};
use crate::{Job, JobStatus, Platform, Result, aws, sha256};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    route_key: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
struct Register {
    /// The SHA-256 of a token that the worker made up.
    worker: String,
}

#[derive(Deserialize)]
struct Lines {
    lines: Vec<Line>,
}

#[derive(Deserialize)]
struct Line {
    /// In milliseconds since 1970.
    time: i64,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Link {
    Read(Origin),
    Write(Id),
    ReadCache {
        cache: Id,
        key: String,
    },
    WriteCache {
        cache: Id,
        key: String,
        sha256: String,
    },
    /// The last that an earlier attempt saved.
    ReadCheckpoint,
    WriteCheckpoint {
        sha256: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum End {
    Succeeded,
    Failed,
    Broken,
    Lost,
}

#[derive(Deserialize)]
struct Finish {
    status: End,
    reason: String,
}

/// What a worker shows: `<run>.<job>.<secret>`.
struct Pass {
    run: String,
    job: Id,
    secret: String,
}

impl Pass {
    fn read(request: &Request) -> Option<Self> {
        let header = request.headers.get("authorization")?;
        let mut parts = header.strip_prefix("Bearer ")?.splitn(3, '.');
        let mut next = || parts.next().map(String::from);
        Some(Self {
            run: next()?,
            job: Id::try_from(next()?).ok()?,
            secret: next()?,
        })
    }
}

/// An answer that isn't a failure of ours.
type Answer = (u16, Value);

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(event)?;
    let (status, body) = answer(platform, &request).await?;
    let mut headers = json!({ "content-type": "application/json" });
    if status == 307 {
        headers["location"] = body["url"].clone();
    }
    Ok(json!({ "statusCode": status, "headers": headers, "body": body.to_string() }))
}

fn refuse(status: u16, why: impl ToString) -> Answer {
    (status, json!({ "errors": [why.to_string()] }))
}

async fn answer(platform: &Platform, request: &Request) -> Result<Answer> {
    let Some(pass) = Pass::read(request) else {
        return Ok(refuse(401, "there is no token"));
    };
    if request.route_key == "POST /worker/register" {
        return match serde_json::from_str(&request.body) {
            Ok(register) => self::register(platform, &pass, register).await,
            Err(e) => Ok(refuse(400, e)),
        };
    }
    let job = platform.job(&pass.run, &pass.job).await?;
    if request.route_key == "GET /worker/program" {
        return program(platform, &pass, job).await;
    }
    // Hashes are compared, so how long it takes says nothing about the token.
    let shown = sha256(&pass.secret);
    let job = job.filter(|j| j.status == JobStatus::Running && j.worker.as_ref() == Some(&shown));
    let Some(job) = job else {
        return Ok(refuse(
            403,
            "that isn't this job's token, or the job is over",
        ));
    };
    match request.route_key.as_str() {
        "POST /worker/heartbeat" => heartbeat(platform, &job).await,
        "POST /worker/logs" => match serde_json::from_str(&request.body) {
            Ok(Lines { lines }) => write(platform, &pass, lines).await,
            Err(e) => Ok(refuse(400, e)),
        },
        "POST /worker/link" => match serde_json::from_str(&request.body) {
            Ok(wanted) => link(platform, &pass, job.attempt, wanted).await,
            Err(e) => Ok(refuse(400, e)),
        },
        "POST /worker/finish" => match serde_json::from_str(&request.body) {
            Ok(finish) => self::finish(platform, &job, finish).await,
            Err(e) => Ok(refuse(400, e)),
        },
        _ => Ok(refuse(404, "no such route")),
    }
}

/// Sends a new machine to the program that it is to run.
async fn program(platform: &Platform, pass: &Pass, job: Option<Job>) -> Result<Answer> {
    let machines = platform.settings.machines.as_ref();
    let machines = machines.ok_or("the worker API has no settings for machines")?;
    let waiting = job.filter(|j| {
        let secret = j.launch_secret.as_deref().map(sha256);
        j.status == JobStatus::Dispatched && secret == Some(sha256(&pass.secret))
    });
    // The machine is noted only once it has started, which can be late.
    let Some(job) = waiting else {
        return Ok(refuse(
            403,
            "that isn't this job's secret, or the job is taken",
        ));
    };
    let Some(image) = job.image else {
        return Ok(refuse(503, "ask again soon"));
    };
    let images = [&machines.aarch64, &machines.x86_64];
    let image = images.into_iter().find(|i| i.ami == image);
    let image = image.ok_or("the job's image isn't one of ours")?;
    let link = platform.link_to_read(image.worker.clone()).await?;
    Ok((307, link))
}

/// The log stream for what a job prints.
pub fn stream(run: &str, job: &Id) -> String {
    format!("{run}/{job}")
}

async fn register(platform: &Platform, pass: &Pass, register: Register) -> Result<Answer> {
    let Pass { run, job, secret } = pass;
    if !platform
        .register(run, job, secret, &register.worker)
        .await?
    {
        return Ok(refuse(
            403,
            "that isn't this job's secret, or the job is taken",
        ));
    }
    let create = platform.logs.create_log_stream();
    let create = create.log_group_name(&platform.settings.job_logs);
    if let Err(e) = create.log_stream_name(stream(run, job)).send().await {
        let there = CreateLogStreamError::is_resource_already_exists_exception;
        if !e.as_service_error().is_some_and(there) {
            return Err(aws(e));
        }
    }
    let (run, jobs) = platform.run(run).await?.ok_or("the run has gone")?;
    let attempt = jobs[job].attempt;
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let (secrets, refused) = match platform.secrets_for(&run, &pipeline.jobs[job]).await? {
        Ok(secrets) => (secrets, None),
        Err(why) => (Default::default(), Some(why)),
    };
    Ok((
        200,
        json!({
            "pipeline": pipeline,
            "event": run.event(),
            "branch": run.branch,
            "commit": run.commit,
            "parameters": run.parameters,
            "attempt": attempt,
            "secrets": secrets,
            "refused": refused,
            "use_caches": run.use_caches,
            "keeps_no_caches": keeps_no_caches(&run),
        }),
    ))
}

async fn heartbeat(platform: &Platform, job: &Job) -> Result<Answer> {
    let beat = platform.sfn.send_task_heartbeat();
    let beat = beat.set_task_token(job.task_token.clone()).send().await;
    let over = match beat {
        Ok(_) => false,
        Err(e) => match e.as_service_error() {
            Some(
                SendTaskHeartbeatError::TaskTimedOut(_)
                | SendTaskHeartbeatError::TaskDoesNotExist(_),
            ) => true,
            _ => return Err(aws(e)),
        },
    };
    // Nobody is waiting for the job any more, or its run is cancelled.
    Ok((200, json!({ "stop": over || job.stopping })))
}

async fn write(platform: &Platform, pass: &Pass, mut lines: Vec<Line>) -> Result<Answer> {
    if lines.is_empty() {
        return Ok((200, json!({})));
    }
    // CloudWatch wants them in order, and a clock can be put back.
    lines.sort_by_key(|line| line.time);
    let mut events = Vec::new();
    for Line { time, text } in lines {
        // CloudWatch has no empty lines.
        let text = if text.is_empty() { " ".into() } else { text };
        let event = InputLogEvent::builder().timestamp(time).message(text);
        events.push(event.build()?);
    }
    let put = platform.logs.put_log_events();
    put.log_group_name(&platform.settings.job_logs)
        .log_stream_name(stream(&pass.run, &pass.job))
        .set_log_events(Some(events))
        .send()
        .await
        .map_err(aws)?;
    Ok((200, json!({})))
}

/// A link to a file that the job declared, and to no other.
///
/// `attempt` is the one whose token was shown. By now there may be another.
async fn link(
    platform: &Platform,
    pass: &Pass,
    attempt: Option<u64>,
    wanted: Link,
) -> Result<Answer> {
    let attempt = attempt.ok_or("a running job has no attempt")?;
    let (run, jobs) = platform.run(&pass.run).await?.ok_or("the run has gone")?;
    let pipeline = platform.load_pipeline(&run.digest).await?;
    let job = &pipeline.jobs[&pass.job];
    let image = jobs[&pass.job].image.as_deref().unwrap_or_default();
    let link = match wanted {
        Link::Read(from) if job.inputs.iter().any(|i| i.from == from) => match &from {
            Origin::Source(id) => {
                match pipeline.sources[id] {
                    Source::Triggering { .. } => platform.link_to_read(source_key(&run.source)),
                    Source::Git { .. } => return Ok(refuse(400, "get that one with Git")),
                }
                .await?
            }
            Origin::JobOutput(from) => {
                let output = &pipeline.jobs[&from.job].outputs[&from.output];
                let key = output_key(&run.id, &from.job, &from.output, output)?;
                platform.link_to_read(key).await?
            }
        },
        Link::Write(name) if job.outputs.contains_key(&name) => {
            let key = output_key(&run.id, &pass.job, &name, &job.outputs[&name])?;
            platform.link_to_write(key, None).await?
        }
        Link::ReadCache { cache, key }
            if job.dependency_caches.contains_key(&cache) && is_hash(&key) =>
        {
            let branches = branches(&run).into_iter();
            for branch in branches.filter(|_| run.use_caches) {
                let at = cache_key(&run, &pass.job, image, &cache, branch, &key);
                if platform.is_there(at.clone()).await? {
                    let link = platform.link_to_read(at).await?;
                    return Ok((200, json!({ "link": link, "branch": branch })));
                }
            }
            json!({ "link": null })
        }
        Link::WriteCache { cache, key, sha256 }
            if job.dependency_caches.contains_key(&cache) && is_hash(&key) && is_hash(&sha256) =>
        {
            if let Some(why) = keeps_no_caches(&run) {
                return Ok(refuse(403, why));
            }
            let at = cache_key(&run, &pass.job, image, &cache, &run.branch, &key);
            platform.link_to_write(at, Some(&sha256)).await?
        }
        Link::ReadCheckpoint if job.checkpoint.is_some() => {
            for earlier in (1..attempt).rev() {
                let at = checkpoint_key(&run.id, &pass.job, earlier);
                if platform.is_there(at.clone()).await? {
                    let link = platform.link_to_read(at).await?;
                    return Ok((200, json!({ "link": link, "attempt": earlier })));
                }
            }
            json!({ "link": null })
        }
        Link::WriteCheckpoint { sha256 } if job.checkpoint.is_some() && is_hash(&sha256) => {
            let at = checkpoint_key(&run.id, &pass.job, attempt);
            platform.link_to_write(at, Some(&sha256)).await?
        }
        _ => return Ok(refuse(403, "the job doesn't declare that")),
    };
    Ok((200, link))
}

async fn finish(platform: &Platform, job: &Job, finish: Finish) -> Result<Answer> {
    let status = match finish.status {
        End::Succeeded => "succeeded",
        End::Failed => "failed",
        End::Broken => "broken",
        End::Lost => "lost",
    };
    let reason: String = finish.reason.chars().take(1000).collect();
    let outcome = json!({ "status": status, "reason": reason });
    let send = platform.sfn.send_task_success();
    let send = send.set_task_token(job.task_token.clone());
    match send.output(outcome.to_string()).send().await {
        Ok(_) => Ok((200, json!({}))),
        Err(e) => match e.as_service_error() {
            // It gave up on us, or has already heard.
            Some(
                SendTaskSuccessError::TaskTimedOut(_) | SendTaskSuccessError::TaskDoesNotExist(_),
            ) => Ok(refuse(409, "nobody is waiting for that any more")),
            _ => Err(aws(e)),
        },
    }
}
