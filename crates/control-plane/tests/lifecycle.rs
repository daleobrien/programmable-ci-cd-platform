//! Runs, from being submitted to their end, against a stand-in for AWS.
//!
//! It needs a server that acts like AWS, such as Moto's, at an address given
//! in `PIPE_TEST_AWS`. Never the real one: these make and delete things.
//!
//! ```text
//! moto_server -p 5555
//! PIPE_TEST_AWS=http://127.0.0.1:5555 cargo test -p control-plane -- --ignored
//! ```

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_dynamodb::config::Credentials;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection,
    ProjectionType, ScalarAttributeType,
};
use control_plane::{Limits, Platform, Settings};
use pipeline_api::*;
use serde_json::{Value, json};

struct Aws {
    platform: Platform,
    config: SdkConfig,
    settings: Settings,
}

const LIMITS: Limits = Limits {
    jobs: 4,
    jobs_per_run: 3,
    cpus: 16,
    job_hours: 30,
};

async fn aws(limits: Limits) -> Aws {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "pipe-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let address = std::env::var("PIPE_TEST_AWS").expect("PIPE_TEST_AWS is the stand-in's address");
    assert!(address.starts_with("http://127.0.0.1:"), "not a stand-in");
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url(address)
        .load()
        .await;

    let attribute = |name: &str| {
        let kind = ScalarAttributeType::S;
        let named = AttributeDefinition::builder().attribute_name(name);
        named.attribute_type(kind).build().unwrap()
    };
    let key = |name: &str, kind| {
        let named = KeySchemaElement::builder().attribute_name(name);
        named.key_type(kind).build().unwrap()
    };
    let only_keys = Projection::builder().projection_type(ProjectionType::KeysOnly);
    let index = GlobalSecondaryIndex::builder()
        .index_name("active")
        .key_schema(key("active", KeyType::Hash))
        .key_schema(key("created", KeyType::Range))
        .projection(only_keys.build())
        .build();
    let table = aws_sdk_dynamodb::Client::new(&config)
        .create_table()
        .table_name(&name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash))
        .key_schema(key("sk", KeyType::Range))
        .global_secondary_indexes(index.unwrap());
    let table = ["pk", "sk", "active", "created"]
        .iter()
        .fold(table, |table, name| {
            table.attribute_definitions(attribute(name))
        });
    table.send().await.unwrap();

    let s3 = aws_sdk_s3::config::Builder::from(&config).force_path_style(true);
    let s3 = aws_sdk_s3::Client::from_conf(s3.build());
    s3.create_bucket().bucket(&name).send().await.unwrap();
    let sqs = aws_sdk_sqs::Client::new(&config);
    let queue = sqs.create_queue().queue_name(&name).send().await.unwrap();
    let machine = aws_sdk_sfn::Client::new(&config)
        .create_state_machine()
        .name(&name)
        .role_arn("arn:aws:iam::123456789012:role/test")
        .definition(r#"{"StartAt":"End","States":{"End":{"Type":"Succeed"}}}"#)
        .send()
        .await
        .unwrap();

    let settings = Settings {
        table: name.clone(),
        bucket: name,
        queue: queue.queue_url.unwrap(),
        state_machine: machine.state_machine_arn,
        limits,
    };
    Aws {
        platform: Platform::new(&config, settings.clone()),
        config,
        settings,
    }
}

fn pipeline(define: impl FnOnce(&Pipeline)) -> Value {
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let evaluated = evaluation.pipelines.remove(0);
    assert_eq!(evaluated.mistakes, []);
    serde_json::from_str(&evaluated.document.unwrap().to_string()).unwrap()
}

fn job(p: &Pipeline, name: &str) -> Job {
    let job = p.job(name, Machine::linux(Arch::Any));
    job.run("a", "true");
    job
}

impl Aws {
    async fn call(&self, route: &str, run: &str, body: String) -> (u64, Value) {
        let event = json!({
            "routeKey": route,
            "pathParameters": { "run": run },
            "body": body,
            "isBase64Encoded": false,
            "requestContext": { "authorizer": { "iam": { "userArn": "arn:aws:iam::1:user/a" } } },
        });
        let answer = self.platform.handle("api", event).await.unwrap();
        let body = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
        (answer["statusCode"].as_u64().unwrap(), body)
    }

    async fn submit(&self, key: &str, pipeline: &Value) -> String {
        let (status, body) = self.call("POST /runs", "", request(key, pipeline)).await;
        assert_eq!(status, 201, "{body}");
        body["run"].as_str().unwrap().into()
    }

    /// Has the scheduler look at a run, however many times.
    async fn schedule(&self, run: &str) {
        let body = json!({ "run": run }).to_string();
        let event = json!({ "Records": [{ "body": body }] });
        self.platform.handle("scheduler", event).await.unwrap();
    }

    async fn started(&self, run: &str, job: &str) -> Result<Value, control_plane::Error> {
        let event = json!({ "event": "started", "run": run, "job": job });
        self.platform.handle("recorder", event).await
    }

    async fn finished(
        &self,
        run: &str,
        job: &str,
        status: &str,
    ) -> Result<Value, control_plane::Error> {
        let outcome = json!({ "status": status, "reason": "" });
        let event = json!({ "event": "finished", "run": run, "job": job, "outcome": outcome });
        self.platform.handle("recorder", event).await
    }

    async fn run(&self, run: &str) -> Value {
        let (status, body) = self.call("GET /runs/{run}", run, String::new()).await;
        assert_eq!(status, 200);
        body
    }

    /// Each job's status, in one line.
    async fn statuses(&self, run: &str) -> String {
        let run = self.run(run).await;
        let jobs = run["jobs"].as_object().unwrap().iter();
        let jobs = jobs.map(|(id, job)| format!("{id}={}", job["status"].as_str().unwrap()));
        jobs.collect::<Vec<_>>().join(" ")
    }

    /// The jobs whose state machine was started.
    async fn executions(&self) -> Vec<String> {
        let sfn = aws_sdk_sfn::Client::new(&self.config);
        let list = sfn.list_executions();
        let list = list.state_machine_arn(&self.settings.state_machine);
        let mut jobs = Vec::new();
        for execution in list.send().await.unwrap().executions {
            let describe = sfn.describe_execution();
            let described = describe.execution_arn(execution.execution_arn).send();
            let input: Value =
                serde_json::from_str(&described.await.unwrap().input.unwrap()).unwrap();
            jobs.push(input["job"].as_str().unwrap().to_string());
        }
        jobs.sort();
        jobs
    }

    /// Takes every message off the queue, and gives the runs they name.
    async fn messages(&self) -> BTreeSet<String> {
        let sqs = aws_sdk_sqs::Client::new(&self.config);
        let mut runs = BTreeSet::new();
        loop {
            let receive = sqs.receive_message().queue_url(&self.settings.queue);
            let batch = receive.max_number_of_messages(10).send().await.unwrap();
            if batch.messages().is_empty() {
                return runs;
            }
            for message in batch.messages() {
                let body: Value = serde_json::from_str(message.body().unwrap()).unwrap();
                runs.insert(body["run"].as_str().unwrap().into());
                let delete = sqs.delete_message().queue_url(&self.settings.queue);
                let delete = delete.receipt_handle(message.receipt_handle().unwrap());
                delete.send().await.unwrap();
            }
        }
    }

    /// Jobs and CPUs counted against the platform's limits.
    async fn in_use(&self) -> (String, String) {
        let get = aws_sdk_dynamodb::Client::new(&self.config).get_item();
        let get = get.table_name(&self.settings.table);
        let key = |t: &str| aws_sdk_dynamodb::types::AttributeValue::S(t.into());
        let item = get.key("pk", key("PLATFORM")).key("sk", key("PLATFORM"));
        let item = item.send().await.unwrap().item.unwrap();
        let number = |name: &str| item[name].as_n().unwrap().clone();
        (number("jobs"), number("cpus"))
    }
}

fn request(key: &str, pipeline: &Value) -> String {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    json!({
        "idempotency_key": key,
        "pipeline": pipeline,
        "commit": commit,
        "branch": "main",
    })
    .to_string()
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_goes_from_start_to_end() {
    let aws = aws(LIMITS).await;
    let run = &aws
        .submit(
            "one",
            &pipeline(|p| {
                p.on_request();
                let build = job(p, "build");
                let test = job(p, "test");
                test.needs(&build);
                let lint = job(p, "lint");
                lint.needs(&build);
                job(p, "publish").needs(&test).needs(&lint);
                job(p, "alarm").needs(&test).on_failure();
                job(p, "elsewhere").when(branch().equals("other"));
            }),
        )
        .await;
    assert_eq!(aws.messages().await, BTreeSet::from([run.clone()]));

    aws.schedule(run).await;
    assert_eq!(
        aws.statuses(run).await,
        "alarm=pending build=dispatched elsewhere=skipped lint=pending publish=pending test=pending"
    );
    assert_eq!(aws.executions().await, ["build"]);
    aws.started(run, "build").await.unwrap();
    aws.finished(run, "build", "succeeded").await.unwrap();
    assert_eq!(aws.messages().await, BTreeSet::from([run.clone()]));

    aws.schedule(run).await;
    assert_eq!(aws.executions().await, ["build", "lint", "test"]);
    aws.started(run, "test").await.unwrap();
    aws.finished(run, "test", "failed").await.unwrap();
    aws.started(run, "lint").await.unwrap();
    aws.finished(run, "lint", "succeeded").await.unwrap();

    aws.schedule(run).await;
    assert_eq!(aws.run(run).await["status"], "active");
    aws.started(run, "alarm").await.unwrap();
    aws.finished(run, "alarm", "succeeded").await.unwrap();
    aws.schedule(run).await;
    assert_eq!(
        aws.statuses(run).await,
        "alarm=succeeded build=succeeded elsewhere=skipped lint=succeeded publish=skipped test=failed"
    );
    let ended = aws.run(run).await;
    assert_eq!(ended["status"], "failed");
    assert_eq!(ended["jobs"]["publish"]["reason"], "test didn't succeed");
    assert!(ended["ended"].is_string());
    assert_eq!(aws.in_use().await, ("0".into(), "0".into()));

    // It's over, so nothing wakes it.
    aws.messages().await;
    aws.platform.handle("waker", json!({})).await.unwrap();
    assert!(aws.messages().await.is_empty());
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_request_can_be_sent_again() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        job(p, "job");
    });
    let run = aws.submit("key", &one).await;
    let (status, again) = aws.call("POST /runs", "", request("key", &one)).await;
    assert_eq!((status, again["run"].as_str().unwrap()), (200, &*run));

    let other = pipeline(|p| {
        p.on_request();
        job(p, "other");
    });
    let (status, body) = aws.call("POST /runs", "", request("key", &other)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(aws.statuses(&run).await, "job=pending");
    assert_ne!(aws.submit("another", &one).await, run);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn doing_anything_twice_changes_nothing() {
    let aws = aws(LIMITS).await;
    let run = &aws
        .submit(
            "one",
            &pipeline(|p| {
                p.on_request();
                let first = job(p, "first");
                job(p, "second").needs(&first);
            }),
        )
        .await;
    for _ in 0..3 {
        aws.schedule(run).await;
    }
    assert_eq!(aws.executions().await, ["first"]);
    assert_eq!(aws.in_use().await.0, "1");
    for _ in 0..2 {
        aws.started(run, "first").await.unwrap();
    }
    for _ in 0..3 {
        aws.finished(run, "first", "succeeded").await.unwrap();
    }
    assert_eq!(aws.in_use().await, ("0".into(), "0".into()));
    // The first account stands, and a job that ended can't start.
    aws.finished(run, "first", "failed").await.unwrap();
    aws.started(run, "first").await.unwrap_err();
    // One that was never let in can't end.
    aws.finished(run, "second", "succeeded").await.unwrap_err();
    assert_eq!(aws.statuses(run).await, "first=succeeded second=pending");
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_lost_message_only_delays_a_run() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        job(p, "job");
    });
    let runs = BTreeSet::from([aws.submit("a", &one).await, aws.submit("b", &one).await]);
    aws.messages().await;
    aws.platform.handle("waker", json!({})).await.unwrap();
    assert_eq!(aws.messages().await, runs);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn limits_hold_and_room_is_used_again() {
    let aws = aws(LIMITS).await;
    let wide = pipeline(|p| {
        p.on_request();
        for name in ["a", "b", "c", "d", "e"] {
            job(p, name);
        }
    });
    let (one, two) = (&aws.submit("1", &wide).await, &aws.submit("2", &wide).await);
    aws.schedule(one).await;
    aws.schedule(two).await;
    // Three for a run, then four for the platform.
    let first = "a=dispatched b=dispatched c=dispatched d=pending e=pending";
    assert_eq!(aws.statuses(one).await, first);
    let second = "a=dispatched b=pending c=pending d=pending e=pending";
    assert_eq!(aws.statuses(two).await, second);
    aws.finished(one, "a", "succeeded").await.unwrap();
    aws.schedule(two).await;
    assert_eq!(aws.in_use().await.0, "4");

    let few_cpus = Limits { cpus: 3, ..LIMITS };
    let aws = self::aws(few_cpus).await;
    let big = pipeline(|p| {
        p.on_request();
        for name in ["a", "b"] {
            let job = p.job(name, Machine::linux(Arch::Any).cpus(2));
            job.run("a", "true");
        }
    });
    let run = &aws.submit("1", &big).await;
    aws.schedule(run).await;
    assert_eq!(aws.statuses(run).await, "a=dispatched b=pending");
    assert_eq!(aws.in_use().await, ("1".into(), "2".into()));
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn pausing_stops_new_jobs() {
    let aws = aws(LIMITS).await;
    let run = &aws
        .submit(
            "1",
            &pipeline(|p| {
                p.on_request();
                job(p, "job");
            }),
        )
        .await;
    assert_eq!(aws.call("POST /pause", "", String::new()).await.0, 200);
    aws.schedule(run).await;
    assert_eq!(aws.statuses(run).await, "job=pending");
    assert_eq!(aws.call("POST /resume", "", String::new()).await.0, 200);
    aws.schedule(run).await;
    assert_eq!(aws.statuses(run).await, "job=dispatched");
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_the_platform_loses_has_failed() {
    let aws = aws(LIMITS).await;
    let run = &aws
        .submit(
            "1",
            &pipeline(|p| {
                p.on_request();
                job(p, "broken");
                job(p, "stopped");
            }),
        )
        .await;
    aws.schedule(run).await;
    let broken = json!({
        "event": "finished", "run": run, "job": "broken",
        "outcome": { "Error": "States.Timeout", "Cause": "it took too long" },
    });
    aws.platform.handle("recorder", broken).await.unwrap();
    let input = json!({ "run": run, "job": "stopped" }).to_string();
    let stopped = json!({
        "source": "aws.states",
        "detail-type": "Step Functions Execution Status Change",
        "detail": { "status": "ABORTED", "input": input, "output": null },
    });
    aws.platform.handle("recorder", stopped).await.unwrap();
    aws.schedule(run).await;
    let ended = aws.run(run).await;
    assert_eq!(ended["status"], "failed");
    assert_eq!(
        ended["jobs"]["broken"]["reason"],
        "the platform failed: States.Timeout: it took too long"
    );
    assert_eq!(
        ended["jobs"]["stopped"]["reason"],
        "the platform lost it: aborted"
    );
    assert_eq!(aws.in_use().await.0, "0");
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_bad_request_is_refused_with_every_reason() {
    let aws = aws(LIMITS).await;
    let bad = pipeline(|p| {
        p.on_request();
        p.concurrency(Concurrency::group("one"));
        p.text_parameter("who", "");
        let mac = p.job("mac", Machine::macos(Arch::Any).cpus(20));
        mac.timeout(hours(31)).run("a", "true");
    });
    let (status, body) = aws.call("POST /runs", "", request("", &bad)).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["errors"],
        json!([
            "idempotency_key: must have 1 to 128 characters",
            "concurrency: not supported on AWS yet",
            "jobs.mac: AWS runs only Linux jobs; run this one on a Mac or on GitHub",
            "jobs.mac: needs 20 CPUs; the limit is 16",
            "jobs.mac: may take 1860 minutes; the limit is 30 hours",
            "parameter 'who' has no default, so it must be given",
        ])
    );
    for wrong in ["", "{}", "[1]"] {
        assert_eq!(aws.call("POST /runs", "", wrong.into()).await.0, 400);
    }
    let missing = aws.call("GET /runs/{run}", "none", String::new()).await;
    assert_eq!(missing.0, 404);
}
