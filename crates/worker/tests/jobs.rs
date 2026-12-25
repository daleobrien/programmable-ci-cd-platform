//! Whole jobs, from a machine's secret to its result, against the control
//! plane's own code. That runs in a stand-in for AWS, as its tests say.

#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use executor_local::archive;
use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::{Aws, LIMITS, aws, pipeline};
use worker::{Settings, work};

struct World {
    aws: Arc<Aws>,
    url: String,
    told: Arc<Told>,
    folder: PathBuf,
}

/// What stands in for Step Functions and EC2.
#[derive(Default)]
struct Told {
    finish: Mutex<Option<Value>>,
    stop: AtomicBool,
    notice: AtomicBool,
}

async fn world(name: &str) -> World {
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
            let (status, answer) = match route.as_str() {
                "POST /worker/heartbeat" => {
                    let stop = telling.stop.load(Ordering::Relaxed);
                    (200, json!({ "stop": stop }).to_string())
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
                _ => {
                    let event = json!({
                        "routeKey": route,
                        "headers": { "authorization": shown },
                        "body": body,
                    });
                    let answer = platform.platform.handle("worker", event);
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

impl World {
    async fn api(&self, route: &str, path: Value, body: Value) -> Value {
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
    async fn submit(&self, pipeline: Value, files: &[(&str, &str)]) -> String {
        let source = self.folder.join("source");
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
        let run = json!({
            "idempotency_key": "one",
            "pipeline": pipeline,
            "commit": "0".repeat(40),
            "branch": "main",
            "source": hash,
        });
        let answer = self.api("POST /runs", json!({}), run).await;
        answer["run"].as_str().unwrap().into()
    }

    /// Starts a machine for a job, and does what that would. Gives what it
    /// told Step Functions.
    async fn work(&self, run: &str, job: &str) -> Value {
        let body = json!({ "run": run }).to_string();
        let changed = json!({ "Records": [{ "body": body }] });
        let platform = &self.aws.platform;
        platform.handle("scheduler", changed).await.unwrap();
        let launch = json!({
            "event": "launch", "run": run, "job": job, "attempt": 1, "task_token": "token",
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
            state: self.folder.join(job),
            pass: pass.split('\'').next().unwrap().into(),
            heartbeat: Duration::from_millis(100),
            metadata: self.url.clone(),
        };
        fs::create_dir_all(&settings.state).unwrap();
        let worked = tokio::task::spawn_blocking(move || work(&settings));
        worked.await.unwrap().unwrap();
        let finish = self.told.finish.lock().unwrap().take().unwrap();
        let tries = json!({ "attempt": 1, "lost": 0, "failed": 0 });
        let event = json!({ "run": run, "job": job, "outcome": finish, "tries": tries });
        platform.handle("recorder", event).await.unwrap();
        finish
    }

    async fn log(&self, run: &str, job: &str) -> Vec<String> {
        let path = json!({ "run": run, "job": job });
        let route = "GET /runs/{run}/jobs/{job}/logs";
        let answer = self.api(route, path, json!({})).await;
        let lines = answer["lines"].as_array().unwrap().iter();
        lines.map(|l| l["text"].as_str().unwrap().into()).collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn files_and_logs_go_from_job_to_job() {
    let world = world("files").await;
    let one = pipeline(|p| {
        p.on_request();
        let code = p.source("code");
        let make = p.job("make", Machine::linux(Arch::Any));
        make.input(&code, "code");
        make.run("build", "cat code/src/main; mkdir -p site/a; echo x > site/a/b; chmod 750 site/a/b; ln -s a/b site/link")
            .env("RUN", Context::RunId);
        let site = make.directory("site", "site");
        let take = p.job("take", Machine::linux(Arch::Any));
        take.input(&site, "in");
        take.run(
            "look",
            "readlink in/link; cat in/link; [ -x in/a/b ]; echo; echo \"$N é\"",
        )
        .env("N", Context::Attempt);
    });
    let run = &world.submit(one, &[("src/main", "hello\n")]).await;
    let succeeded = json!({ "status": "succeeded", "reason": "" });
    assert_eq!(world.work(run, "make").await, succeeded);
    let log = world.log(run, "make").await;
    assert!(log[0].starts_with("== inputs took"), "{log:?}");
    assert_eq!(log[1..], ["== build", "hello"]);
    assert_eq!(world.work(run, "take").await, succeeded);
    let log = world.log(run, "take").await;
    assert_eq!(log[1..], ["== look", "a/b", "x", " ", "1 é"]);

    // And whoever asked for the run can have them.
    let path = json!({ "run": run, "job": "make", "output": "site" });
    let route = "GET /runs/{run}/jobs/{job}/outputs/{output}";
    let link = world.api(route, path, json!({})).await;
    assert!(link["url"].as_str().unwrap().contains("site.tar.gz"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_failure_says_why() {
    let world = world("failure").await;
    let one = pipeline(|p| {
        p.on_request();
        let wrong = p.job("wrong", Machine::linux(Arch::Any));
        wrong.run("a", "for i in $(seq 12000); do echo $i; done; exit 3");
        let missing = p.job("missing", Machine::linux(Arch::Any));
        missing.run("a", "true");
        missing.file("page", "page.txt");
    });
    let run = &world.submit(one, &[]).await;
    let failed = json!({ "status": "failed", "reason": "'a' exited with 3" });
    assert_eq!(world.work(run, "wrong").await, failed);
    let ended = world.work(run, "missing").await;
    assert_eq!(ended["status"], "failed");
    assert_eq!(ended["reason"], "left no file 'page.txt' for output 'page'");
    // More than goes in one batch.
    let get = aws_sdk_cloudwatchlogs::Client::new(&world.aws.config).filter_log_events();
    let get = get.log_group_name(&world.aws.settings.job_logs);
    let get = get.log_stream_names(format!("{run}/wrong"));
    let mut pages = get.into_paginator().send();
    let mut lines = Vec::new();
    while let Some(page) = pages.next().await {
        let events = page.unwrap().events.unwrap_or_default().into_iter();
        lines.extend(events.map(|e| e.message.unwrap()));
    }
    assert_eq!(
        lines.iter().filter(|l| l.parse::<u32>().is_ok()).count(),
        12000
    );
    assert_eq!(lines.last().unwrap(), "== 'a' exited with 3");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_stops_when_told_or_when_its_machine_is_going() {
    let world = world("stop").await;
    let one = pipeline(|p| {
        p.on_request();
        for name in ["stopped", "taken"] {
            p.job(name, Machine::linux(Arch::Any)).run("a", "sleep 60");
        }
    });
    let run = &world.submit(one, &[]).await;
    let began = Instant::now();
    world.told.stop.store(true, Ordering::Relaxed);
    assert_eq!(world.work(run, "stopped").await["status"], "failed");
    world.told.stop.store(false, Ordering::Relaxed);
    world.told.notice.store(true, Ordering::Relaxed);
    let ended = world.work(run, "taken").await;
    assert_eq!(ended["status"], "lost");
    assert_eq!(ended["reason"], "AWS took its machine back");
    assert!(began.elapsed() < Duration::from_secs(20));
}
