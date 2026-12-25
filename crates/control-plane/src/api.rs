//! The HTTP API. API Gateway has already checked who is calling.

use std::collections::BTreeMap;

use pipeline_ir::Id;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::store::now;
use crate::{Job, Platform, Result, Run, RunStatus, check, hash};

/// More than this wouldn't fit beside the rest of a run.
const MOST_PARAMETER_BYTES: usize = 100_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    route_key: String,
    #[serde(default)]
    path_parameters: BTreeMap<String, String>,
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
    parameters: BTreeMap<String, String>,
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(event)?;
    let (status, body) = match request.route_key.as_str() {
        "POST /runs" => submit(platform, &request).await?,
        "GET /runs/{run}" => {
            let id = request.path_parameters.get("run");
            match platform.run(id.map_or("", |id| id)).await? {
                Some((run, jobs)) => (200, view(&run, &jobs)),
                None => (404, errors(["no such run"])),
            }
        }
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

fn caller(request: &Request) -> &str {
    &request.request_context.authorizer.iam.user_arn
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
    let given = submission.parameters.iter();
    if given.map(|(k, v)| k.len() + v.len()).sum::<usize>() > MOST_PARAMETER_BYTES {
        wrong.push("parameters: are too long".into());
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
    let run = Run {
        id: hash(&[caller, &submission.idempotency_key])[..32].into(),
        status: RunStatus::Active,
        pipeline: pipeline.name.to_string(),
        request: hash(&[
            &digest,
            &submission.commit,
            &submission.branch,
            &serde_json::to_string(&parameters)?,
        ]),
        digest,
        commit: submission.commit,
        branch: submission.branch,
        parameters,
        submitted_by: caller.into(),
        created: now(),
        ended: None,
    };
    platform.store_pipeline(&run.digest, &pipeline).await?;
    let created = platform.create_run(&run, &pipeline).await?;
    let Some((there, jobs)) = platform.run(&run.id).await? else {
        return Err(format!("run {} was made, and isn't there", run.id).into());
    };
    if there.request != run.request {
        let why = "idempotency_key: was used for a different run";
        return Ok((409, errors([why])));
    }
    // Also for a repeat, in case the first request got no further than this.
    if there.status == RunStatus::Active {
        platform.run_changed(&run.id).await?;
    }
    Ok((if created { 201 } else { 200 }, view(&there, &jobs)))
}

/// A run as callers see it.
fn view(run: &Run, jobs: &BTreeMap<Id, Job>) -> Value {
    let jobs = jobs.iter().map(|(id, job)| {
        let job = json!({
            "status": job.status,
            "reason": job.reason.as_deref().filter(|why| !why.is_empty()),
            "dispatched": job.dispatched,
            "started": job.started,
            "ended": job.ended,
        });
        (id.to_string(), job)
    });
    json!({
        "run": run.id,
        "status": run.status,
        "pipeline": run.pipeline,
        "digest": run.digest,
        "commit": run.commit,
        "branch": run.branch,
        "parameters": run.parameters,
        "submitted_by": run.submitted_by,
        "created": run.created,
        "ended": run.ended,
        "jobs": jobs.collect::<serde_json::Map<_, _>>(),
    })
}
