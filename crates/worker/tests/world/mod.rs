//! The control plane behind an address, with machines that are only threads.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use executor_local::archive;
use serde_json::{Value, json};
use worker::{Settings, work};

use crate::stand_in::{Aws, LIMITS, aws};

pub struct World {
    pub aws: Arc<Aws>,
    pub url: String,
    pub told: Arc<Told>,
    pub folder: PathBuf,
}

/// What stands in for Step Functions and EC2.
#[derive(Default)]
pub struct Told {
    pub finish: Mutex<Option<Value>>,
    pub stop: AtomicBool,
    pub notice: AtomicBool,
    pub at_risk: AtomicBool,
}

pub async fn world(name: &str) -> World {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("worker-{name}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let (aws, told) = (Arc::new(aws(LIMITS).await), Arc::new(Told::default()));
    let (platform, telling) = (aws.clone(), told.clone());
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let route = format!("{} {}", request.method(), request.url());
            let shown = request.headers().iter();
            let mut shown = shown.filter(|h| h.field.equiv("authorization"));
            let shown = shown.next().map(|h| h.value.to_string());
            // API Gateway would encode it, and nothing expects that.
            let mut kinds = request.headers().iter();
            let json =
                kinds.any(|h| h.field.equiv("content-type") && h.value == "application/json");
            assert!(body.is_empty() || json, "{route} doesn't say it's JSON");
            let (status, answer) = match route.as_str() {
                "POST /worker/heartbeat" if telling.stop.load(Ordering::Relaxed) => {
                    (200, json!({ "stop": true }).to_string())
                }
                "POST /worker/finish" => {
                    let body = serde_json::from_str(&body).unwrap();
                    *telling.finish.lock().unwrap() = Some(body);
                    (200, "{}".into())
                }
                "PUT /latest/api/token" => (200, "token".into()),
                "GET /latest/meta-data/spot/instance-action" => {
                    let notice = telling.notice.load(Ordering::Relaxed);
                    (if notice { 200 } else { 404 }, "{}".into())
                }
                "GET /latest/meta-data/events/recommendations/rebalance" => {
                    let at_risk = telling.at_risk.load(Ordering::Relaxed);
                    (if at_risk { 200 } else { 404 }, "{}".into())
                }
                _ => {
                    let (function, event) = route_to(&route, shown, body);
                    let answer = platform.platform.handle(function, event);
                    let answer = runtime.block_on(answer).unwrap();
                    let status = answer["statusCode"].as_u64().unwrap() as u16;
                    (status, answer["body"].as_str().unwrap().into())
                }
            };
            let answer = tiny_http::Response::from_string(answer);
            request.respond(answer.with_status_code(status)).unwrap();
        }
    });
    World {
        aws,
        url,
        told,
        folder,
    }
}

/// Does what API Gateway would: finds the function for a request, and the
/// names in its path.
fn route_to(route: &str, shown: Option<String>, body: String) -> (&'static str, Value) {
    if route.contains(" /worker/") {
        let headers = json!({ "authorization": shown });
        let event = json!({ "routeKey": route, "headers": headers, "body": body });
        return ("worker", event);
    }
    // Signed, though only the real one checks.
    let shown = shown.unwrap_or_default();
    let signed = "AWS4-HMAC-SHA256 Credential=test/";
    assert!(
        shown.starts_with(signed) && shown.contains("/execute-api/aws4_request"),
        "{shown}"
    );
    let (route, query) = route.split_once('?').unwrap_or((route, ""));
    let after = query.strip_prefix("after=").map(|t| t.replace("%2F", "/"));
    let parts: Vec<&str> = route.split('/').collect();
    let (key, path) = match parts[..] {
        ["POST ", "runs", run, "cancel"] => ("POST /runs/{run}/cancel", json!({ "run": run })),
        ["GET ", "runs", run] => ("GET /runs/{run}", json!({ "run": run })),
        ["GET ", "runs", run, "jobs", job, "logs"] => (
            "GET /runs/{run}/jobs/{job}/logs",
            json!({ "run": run, "job": job }),
        ),
        ["GET ", "runs", run, "jobs", job, "outputs", output] => (
            "GET /runs/{run}/jobs/{job}/outputs/{output}",
            json!({ "run": run, "job": job, "output": output }),
        ),
        _ => (route, json!({})),
    };
    let query = after.map_or(json!({}), |after| json!({ "after": after }));
    let event = json!({
        "routeKey": key,
        "pathParameters": path,
        "queryStringParameters": query,
        "body": body,
        "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
    });
    ("api", event)
}

impl World {
    pub async fn api(&self, route: &str, path: Value, body: Value) -> Value {
        let event = json!({
            "routeKey": route,
            "pathParameters": path,
            "body": body.to_string(),
            "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
        });
        let answer = self.aws.platform.handle("api", event).await.unwrap();
        assert!(answer["statusCode"].as_u64().unwrap() < 300, "{answer}");
        serde_json::from_str(answer["body"].as_str().unwrap()).unwrap()
    }

    /// Submits a run, with these files as its source.
    pub async fn submit(&self, pipeline: Value, files: &[(&str, &str)]) -> String {
        self.submit_with(pipeline, files, json!({})).await
    }

    /// The same, but for what `with` has.
    pub async fn submit_with(
        &self,
        pipeline: Value,
        files: &[(&str, &str)],
        with: Value,
    ) -> String {
        let source = self.folder.join("source");
        let _ = fs::remove_dir_all(&source);
        fs::create_dir_all(&source).unwrap();
        for (name, text) in files {
            let path = source.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let file = self.folder.join("source.tar.gz");
        archive::pack_contents(&source, &file).unwrap();
        let hash = archive::hash(&file).unwrap();
        let s3 = aws_sdk_s3::config::Builder::from(&self.aws.config).force_path_style(true);
        let put = aws_sdk_s3::Client::from_conf(s3.build()).put_object();
        let put = put.bucket(&self.aws.settings.bucket);
        let put = put.key(format!("sources/{hash}.tar.gz"));
        let body = fs::read(&file).unwrap().into();
        put.body(body).send().await.unwrap();
        let mut run = json!({
            "idempotency_key": "one",
            "pipeline": pipeline,
            "commit": "0".repeat(40),
            "branch": "main",
            "source": hash,
        });
        for (name, value) in with.as_object().unwrap() {
            run[name] = value.clone();
        }
        let answer = self.api("POST /runs", json!({}), run).await;
        answer["run"].as_str().unwrap().into()
    }

    pub async fn schedule(&self, run: &str) {
        let body = json!({ "run": run }).to_string();
        let changed = json!({ "Records": [{ "body": body }] });
        self.aws
            .platform
            .handle("scheduler", changed)
            .await
            .unwrap();
    }

    /// Has the scheduler look at each run that the queue names.
    pub async fn wake(&self) {
        let sqs = aws_sdk_sqs::Client::new(&self.aws.config);
        let queue = &self.aws.settings.queue;
        let batch = sqs.receive_message().queue_url(queue).send().await.unwrap();
        for message in batch.messages() {
            let changed = json!({ "Records": [{ "body": message.body().unwrap() }] });
            let platform = &self.aws.platform;
            platform.handle("scheduler", changed).await.unwrap();
            let delete = sqs.delete_message().queue_url(queue);
            let delete = delete.receipt_handle(message.receipt_handle().unwrap());
            delete.send().await.unwrap();
        }
    }

    /// Starts a machine for a job, and does what that would. Gives what it
    /// told Step Functions.
    pub async fn work(&self, run: &str, job: &str) -> Value {
        self.schedule(run).await;
        let first = json!({ "attempt": 1, "lost": 0, "failed": 0 });
        self.attempt(run, job, &first).await.0
    }

    /// One attempt at a job that was let in. Gives what its machine told Step
    /// Functions, and what the recorder says to do next.
    pub async fn attempt(&self, run: &str, job: &str, tries: &Value) -> (Value, Value) {
        let platform = &self.aws.platform;
        let number = &tries["attempt"];
        let launch = json!({
            "event": "launch", "run": run, "job": job, "attempt": number, "task_token": "token",
        });
        platform.handle("launcher", launch).await.unwrap();
        let answer = self
            .api("GET /runs/{run}", json!({ "run": run }), json!({}))
            .await;
        let instance = answer["jobs"][job]["instance"].as_str().unwrap();
        let get = aws_sdk_ec2::Client::new(&self.aws.config).describe_instance_attribute();
        let get = get.attribute(aws_sdk_ec2::types::InstanceAttributeName::UserData);
        let data = get.instance_id(instance).send().await.unwrap();
        let data = data.user_data.unwrap().value.unwrap();
        let script = aws_smithy_types::base64::decode(data).unwrap();
        let script = String::from_utf8(script).unwrap();
        let pass = script.split("Bearer ").nth(1).unwrap();
        let settings = Settings {
            url: self.url.clone(),
            // Each is on a machine of its own.
            state: self.folder.join(run).join(format!("{job}-{number}")),
            pass: pass.split('\'').next().unwrap().into(),
            heartbeat: Duration::from_millis(100),
            metadata: self.url.clone(),
        };
        fs::create_dir_all(&settings.state).unwrap();
        let worked = tokio::task::spawn_blocking(move || work(&settings));
        worked.await.unwrap().unwrap();
        let finish = self.told.finish.lock().unwrap().take().unwrap();
        let event = json!({ "run": run, "job": job, "outcome": finish, "tries": tries });
        let next = platform.handle("recorder", event).await.unwrap();
        (finish, next)
    }

    pub async fn log(&self, run: &str, job: &str) -> Vec<String> {
        let path = json!({ "run": run, "job": job });
        let route = "GET /runs/{run}/jobs/{job}/logs";
        let answer = self.api(route, path, json!({})).await;
        let lines = answer["lines"].as_array().unwrap().iter();
        lines.map(|l| l["text"].as_str().unwrap().into()).collect()
    }
}
