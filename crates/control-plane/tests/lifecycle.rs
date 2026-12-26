//! Runs, from being submitted to their end, against a stand-in for AWS.
//!
//! It needs a server that acts like AWS, such as Moto's, at an address given
//! in `PIPE_TEST_AWS`. Never the real one: these make and delete things.
//!
//! ```text
//! moto_server -p 5555
//! PIPE_TEST_AWS=http://127.0.0.1:5555 cargo test -p control-plane -- --ignored
//! ```

mod stand_in;

use std::collections::BTreeSet;

use control_plane::Limits;
use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::{Aws, LIMITS, aws, pipeline};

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

    async fn submit_as(&self, key: &str, pipeline: &Value, priority: &str) -> String {
        let mut request: Value = serde_json::from_str(&request(key, pipeline)).unwrap();
        request["priority"] = priority.into();
        let (status, body) = self.call("POST /runs", "", request.to_string()).await;
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["priority"], priority);
        body["run"].as_str().unwrap().into()
    }

    /// Has the scheduler look at a run, however many times.
    async fn schedule(&self, run: &str) {
        let body = json!({ "run": run }).to_string();
        let event = json!({ "Records": [{ "body": body }] });
        self.platform.handle("scheduler", event).await.unwrap();
    }

    async fn launch(&self, run: &str, job: &str, n: u64) -> Result<Value, control_plane::Error> {
        let event = json!({
            "event": "launch", "run": run, "job": job, "attempt": n, "task_token": "token",
        });
        self.platform.handle("launcher", event).await
    }

    /// Has a job's state machine say how an attempt ended.
    async fn ended(
        &self,
        run: &str,
        job: &str,
        outcome: Value,
        tries: Value,
    ) -> Result<Value, control_plane::Error> {
        let event = json!({ "run": run, "job": job, "outcome": outcome, "tries": tries });
        self.platform.handle("recorder", event).await
    }

    async fn finished(
        &self,
        run: &str,
        job: &str,
        status: &str,
    ) -> Result<Value, control_plane::Error> {
        let outcome = json!({ "status": status, "reason": "" });
        self.ended(run, job, outcome, first()).await
    }

    async fn worker(&self, route: &str, pass: &str, body: Value) -> (u64, Value) {
        let event = json!({
            "routeKey": route,
            "headers": { "authorization": format!("Bearer {pass}") },
            "body": body.to_string(),
        });
        let answer = self.platform.handle("worker", event).await.unwrap();
        let body = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
        (answer["statusCode"].as_u64().unwrap(), body)
    }

    fn ec2(&self) -> aws_sdk_ec2::Client {
        aws_sdk_ec2::Client::new(&self.config)
    }

    /// Our machines that haven't been terminated, each with its script.
    async fn machines(&self) -> Vec<(String, String)> {
        let alive = aws_sdk_ec2::types::Filter::builder()
            .name("instance-state-name")
            .values("running");
        let ours = aws_sdk_ec2::types::Filter::builder()
            .name("image-id")
            .values(&self.settings.machines.as_ref().unwrap().aarch64.ami);
        let ec2 = self.ec2();
        let describe = ec2.describe_instances();
        let found = describe.filters(alive.build()).filters(ours.build());
        let found = found.send().await.unwrap();
        let mut machines = Vec::new();
        for instance in found.reservations().iter().flat_map(|r| r.instances()) {
            let id = instance.instance_id().unwrap();
            let get = ec2.describe_instance_attribute().instance_id(id);
            let get = get.attribute(aws_sdk_ec2::types::InstanceAttributeName::UserData);
            let data = get.send().await.unwrap().user_data.unwrap().value.unwrap();
            let script = aws_smithy_types::base64::decode(data).unwrap();
            machines.push((id.to_string(), String::from_utf8(script).unwrap()));
        }
        machines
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

    /// Has the scheduler do what the queue says.
    async fn deliver(&self) {
        let sqs = aws_sdk_sqs::Client::new(&self.config);
        let receive = sqs.receive_message().queue_url(&self.settings.queue);
        let batch = receive.max_number_of_messages(10).send().await.unwrap();
        for message in batch.messages() {
            let event = json!({ "Records": [{ "body": message.body().unwrap() }] });
            self.platform.handle("scheduler", event).await.unwrap();
            let delete = sqs.delete_message().queue_url(&self.settings.queue);
            let delete = delete.receipt_handle(message.receipt_handle().unwrap());
            delete.send().await.unwrap();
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

fn first() -> Value {
    json!({ "attempt": 1, "lost": 0, "failed": 0 })
}

/// What a machine's script would show to take its job.
fn pass(script: &str) -> &str {
    let start = script.split("Bearer ").nth(1).unwrap();
    start.split('\'').next().unwrap()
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
    aws.finished(run, "build", "succeeded").await.unwrap();
    assert_eq!(aws.messages().await, BTreeSet::from([run.clone()]));

    aws.schedule(run).await;
    assert_eq!(aws.executions().await, ["build", "lint", "test"]);
    aws.finished(run, "test", "failed").await.unwrap();
    aws.finished(run, "lint", "succeeded").await.unwrap();

    aws.schedule(run).await;
    assert_eq!(aws.run(run).await["status"], "active");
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
    for _ in 0..3 {
        aws.finished(run, "first", "succeeded").await.unwrap();
    }
    assert_eq!(aws.in_use().await, ("0".into(), "0".into()));
    // The first account stands, and a job that ended can't start.
    aws.finished(run, "first", "failed").await.unwrap();
    aws.launch(run, "first", 1).await.unwrap_err();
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
    let aws = stand_in::aws(few_cpus).await;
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

/// A run of one job, with this many CPUs.
fn sized(cpus: u64) -> Value {
    pipeline(|p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any).cpus(cpus));
        job.run("a", "true");
    })
}

/// Runs count as older by the second.
async fn a_second() {
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn room_goes_by_priority_and_then_age() {
    let aws = aws(Limits { jobs: 1, ..LIMITS }).await;
    let one = sized(1);
    let busy = aws.submit("busy", &one).await;
    aws.schedule(&busy).await;
    let low = aws.submit_as("low", &one, "low").await;
    let older = aws.submit("older", &one).await;
    a_second().await;
    let newer = aws.submit_as("newer", &one, "normal").await;
    let high = aws.submit_as("high", &one, "high").await;
    // Whichever is looked at first.
    for run in [&low, &newer, &older, &high, &low] {
        aws.schedule(run).await;
        assert_eq!(aws.statuses(run).await, "job=pending");
    }
    // Only the run that made the room is looked at. The next goes at once.
    let mut last = busy;
    for run in [high, older, newer, low] {
        assert_eq!(aws.statuses(&run).await, "job=pending");
        aws.finished(&last, "job", "succeeded").await.unwrap();
        aws.schedule(&last).await;
        assert_eq!(aws.statuses(&run).await, "job=dispatched");
        assert_eq!(aws.in_use().await.0, "1");
        last = run;
    }
    let mut wrong: Value = serde_json::from_str(&request("wrong", &one)).unwrap();
    wrong["priority"] = "urgent".into();
    let (status, _) = aws.call("POST /runs", "", wrong.to_string()).await;
    assert_eq!(status, 400);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_small_job_does_not_slip_past_a_big_one() {
    let aws = aws(Limits { cpus: 4, ..LIMITS }).await;
    let busy = aws.submit("busy", &sized(2)).await;
    aws.schedule(&busy).await;
    let big = aws.submit("big", &sized(4)).await;
    aws.schedule(&big).await;
    a_second().await;
    let small = aws.submit("small", &sized(2)).await;
    aws.schedule(&small).await;
    assert_eq!(aws.statuses(&small).await, "job=pending");
    // Unless it matters more.
    let urgent = aws.submit_as("urgent", &sized(2), "high").await;
    aws.schedule(&urgent).await;
    assert_eq!(aws.statuses(&urgent).await, "job=dispatched");
    for run in [&busy, &urgent] {
        assert_eq!(aws.statuses(&big).await, "job=pending");
        aws.finished(run, "job", "succeeded").await.unwrap();
        aws.schedule(run).await;
    }
    assert_eq!(aws.statuses(&big).await, "job=dispatched");
    assert_eq!(aws.statuses(&small).await, "job=pending");
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_that_cannot_use_room_holds_up_nobody() {
    let aws = aws(LIMITS).await;
    let wide = pipeline(|p| {
        p.on_request();
        for name in ["a", "b", "c", "d"] {
            job(p, name);
        }
    });
    // It has as many as one run may, of the four there can be.
    let high = aws.submit_as("high", &wide, "high").await;
    aws.schedule(&high).await;
    let one = aws.submit("one", &sized(1)).await;
    aws.schedule(&one).await;
    assert_eq!(aws.statuses(&one).await, "job=dispatched");

    // The first in the queue is stopped.
    let first = aws.submit_as("first", &sized(1), "high").await;
    aws.schedule(&first).await;
    let second = aws.submit_as("second", &sized(1), "low").await;
    aws.schedule(&second).await;
    let route = "POST /runs/{run}/cancel";
    aws.call(route, &first, String::new()).await;
    let cancel = json!({ "run": first, "cancel": "someone" }).to_string();
    let event = json!({ "Records": [{ "body": cancel }] });
    aws.platform.handle("scheduler", event).await.unwrap();
    assert_eq!(aws.run(&first).await["status"], "cancelled");
    assert_eq!(aws.statuses(&second).await, "job=pending");
    aws.finished(&one, "job", "succeeded").await.unwrap();
    aws.schedule(&one).await;
    assert_eq!(aws.statuses(&second).await, "job=dispatched");

    // As if it had been put back just after it ended, by someone who had
    // read it before that.
    let db = aws_sdk_dynamodb::Client::new(&aws.config);
    let text = |t: &str| aws_sdk_dynamodb::types::AttributeValue::S(t.into());
    let created = aws.run(&first).await["created"]
        .as_str()
        .unwrap()
        .to_string();
    let put = db.update_item().table_name(&aws.settings.table);
    let put = put.key("pk", text("QUEUE")).key("sk", text("QUEUE"));
    let put = put.update_expression("SET #place = :yes");
    let put = put.expression_attribute_names("#place", format!("0#{created}#{first}"));
    let yes = aws_sdk_dynamodb::types::AttributeValue::Bool(true);
    put.expression_attribute_values(":yes", yes)
        .send()
        .await
        .unwrap();
    aws.finished(&second, "job", "succeeded").await.unwrap();
    let third = aws.submit("third", &sized(1)).await;
    aws.schedule(&third).await;
    assert_eq!(aws.statuses(&third).await, "job=dispatched");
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

/// Two jobs, the second waiting for the first, and one that always runs.
fn grouped(concurrency: Concurrency) -> Value {
    pipeline(|p| {
        p.on_request();
        p.concurrency(concurrency);
        let first = job(p, "first");
        job(p, "second").needs(&first);
        job(p, "tidy").needs(&first).always();
    })
}

const WAITING: &str = "first=pending second=pending tidy=pending";
const STARTED: &str = "first=dispatched second=pending tidy=pending";

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn runs_in_a_group_take_turns() {
    let aws = aws(LIMITS).await;
    let grouped = grouped(Concurrency::group("one"));
    let one = &aws.submit("1", &grouped).await;
    let two = &aws.submit("2", &grouped).await;
    let three = &aws.submit("3", &grouped).await;
    // Sent again, it keeps its one place.
    let (status, _) = aws.call("POST /runs", "", request("2", &grouped)).await;
    assert_eq!(status, 200);

    // Whichever is looked at first, the oldest goes first.
    for run in [three, two, one] {
        aws.schedule(run).await;
    }
    assert_eq!(aws.statuses(one).await, STARTED);
    assert_eq!(aws.statuses(two).await, WAITING);
    assert_eq!(aws.statuses(three).await, WAITING);
    assert_eq!(aws.run(one).await["waiting_for"], Value::Null);
    assert_eq!(aws.run(three).await["waiting_for"], **one);

    // The next starts when it ends, and not before.
    aws.finished(one, "first", "failed").await.unwrap();
    aws.schedule(one).await;
    aws.schedule(two).await;
    assert_eq!(aws.statuses(two).await, WAITING);
    aws.finished(one, "tidy", "succeeded").await.unwrap();
    aws.schedule(one).await;
    assert_eq!(aws.run(one).await["status"], "failed");
    assert_eq!(aws.statuses(two).await, STARTED);
    assert_eq!(aws.statuses(three).await, WAITING);
    assert_eq!(aws.run(three).await["waiting_for"], **two);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn groups_are_apart_and_so_may_branches_be() {
    let aws = aws(LIMITS).await;
    let submit = async |key: &str, group: Concurrency, branch: &str| {
        let body = request(key, &grouped(group));
        let mut body: Value = serde_json::from_str(&body).unwrap();
        body["branch"] = json!(branch);
        let (status, body) = aws.call("POST /runs", "", body.to_string()).await;
        assert_eq!(status, 201, "{body}");
        let run = body["run"].as_str().unwrap().to_string();
        aws.schedule(&run).await;
        aws.statuses(&run).await
    };
    let group = Concurrency::group;
    assert_eq!(submit("1", group("a").per_branch(), "x").await, STARTED);
    assert_eq!(submit("2", group("a").per_branch(), "y").await, STARTED);
    assert_eq!(submit("3", group("a").per_branch(), "x").await, WAITING);
    assert_eq!(submit("4", group("b"), "x").await, STARTED);
    assert_eq!(submit("5", group("b"), "y").await, WAITING);
    // Another project can use the same name.
    let mut body: Value = serde_json::from_str(&request("6", &grouped(group("b")))).unwrap();
    body["project"] = json!("example.com/a/b");
    let (_, body) = aws.call("POST /runs", "", body.to_string()).await;
    let run = body["run"].as_str().unwrap();
    aws.schedule(run).await;
    assert_eq!(aws.statuses(run).await, STARTED);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_newer_run_can_take_the_place_of_others() {
    let aws = aws(LIMITS).await;
    let grouped = grouped(Concurrency::group("one").cancel_in_progress());
    let one = &aws.submit("1", &grouped).await;
    aws.schedule(one).await;
    aws.launch(one, "first", 1).await.unwrap();
    let (_, script) = aws.machines().await.remove(0);
    let token = {
        use sha2::Digest as _;
        sha2::Sha256::digest("mine")
    };
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let body = json!({ "worker": token });
    let taken = aws
        .worker("POST /worker/register", pass(&script), body)
        .await;
    assert_eq!(taken.0, 200);

    // Those that hadn't started end at once. One that has is given time to
    // stop, and the newest waits for that.
    let two = &aws.submit("2", &grouped).await;
    let three = &aws.submit("3", &grouped).await;
    aws.schedule(three).await;
    let ended = aws.run(two).await;
    assert_eq!(ended["status"], "cancelled");
    assert_eq!(ended["cancelled_by"], **three);
    let none = "first=cancelled second=cancelled tidy=cancelled";
    assert_eq!(aws.statuses(two).await, none);
    assert_eq!(aws.run(one).await["status"], "active");
    let left = "first=running second=cancelled tidy=cancelled";
    assert_eq!(aws.statuses(one).await, left);
    assert_eq!(aws.statuses(three).await, WAITING);
    let mine = format!("{one}.first.mine");
    let (status, beat) = aws.worker("POST /worker/heartbeat", &mine, json!({})).await;
    assert_eq!((status, &beat["stop"]), (200, &json!(true)));

    // Being stopped looks like a failure, or a lost machine, and neither is
    // tried again.
    let lost = json!({ "Error": "States.Timeout" });
    let next = aws.ended(one, "first", lost, first()).await.unwrap();
    assert_eq!(next, json!({ "again": false }));
    aws.schedule(one).await;
    let ended = aws.run(one).await;
    assert_eq!(ended["status"], "cancelled");
    let why = format!("run {three} took its place");
    assert_eq!(ended["jobs"]["first"]["reason"], why);
    assert_eq!(aws.statuses(three).await, STARTED);
    assert_eq!(aws.in_use().await.0, "1");
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn someone_can_stop_a_run() {
    let aws = aws(LIMITS).await;
    let grouped = grouped(Concurrency::group("one"));
    let one = &aws.submit("1", &grouped).await;
    let two = &aws.submit("2", &grouped).await;
    aws.deliver().await;
    assert_eq!(aws.statuses(one).await, STARTED);
    let cancel = async |run: &str| {
        let route = "POST /runs/{run}/cancel";
        aws.call(route, run, String::new()).await.0
    };
    // Even while nothing new may start, and however often it's asked.
    aws.call("POST /pause", "", String::new()).await;
    assert_eq!(cancel(one).await, 202);
    assert_eq!(cancel(one).await, 202);
    aws.deliver().await;
    assert_eq!(cancel(one).await, 202);
    let left = "first=dispatched second=cancelled tidy=cancelled";
    assert_eq!(aws.statuses(one).await, left);

    // It has no machine yet, and isn't given one.
    aws.launch(one, "first", 1).await.unwrap();
    assert!(aws.machines().await.is_empty());
    let failed = json!({ "status": "failed", "reason": "it was stopped" });
    aws.ended(one, "first", failed, first()).await.unwrap();
    aws.call("POST /resume", "", String::new()).await;
    aws.deliver().await;
    let ended = aws.run(one).await;
    assert_eq!(ended["status"], "cancelled");
    let why = "stopped by arn:aws:iam::1:user/a";
    assert_eq!(ended["jobs"]["first"]["reason"], why);
    assert_eq!(ended["jobs"]["second"]["reason"], why);
    // The next in its group goes on.
    assert_eq!(aws.statuses(two).await, STARTED);
    assert_eq!(aws.in_use().await.0, "1");

    // It's over, which is what was asked for. One that ended by itself isn't.
    assert_eq!(cancel(one).await, 202);
    aws.finished(two, "first", "failed").await.unwrap();
    aws.deliver().await;
    aws.finished(two, "tidy", "succeeded").await.unwrap();
    aws.deliver().await;
    assert_eq!(aws.run(two).await["status"], "failed");
    assert_eq!(cancel(two).await, 409);
    assert_eq!(cancel("none").await, 404);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_that_ends_before_it_can_be_stopped_is_not_cancelled() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        p.concurrency(Concurrency::group("one").cancel_in_progress());
        job(p, "job");
    });
    let old = &aws.submit("1", &one).await;
    aws.schedule(old).await;
    let new = &aws.submit("2", &one).await;
    aws.schedule(new).await;
    assert_eq!(aws.run(old).await["cancelled_by"], **new);
    aws.finished(old, "job", "succeeded").await.unwrap();
    aws.schedule(old).await;
    assert_eq!(aws.run(old).await["status"], "succeeded");
    assert_eq!(aws.statuses(new).await, "job=dispatched");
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
                job(p, "broken").retry_lost_machine(0);
                job(p, "stopped");
            }),
        )
        .await;
    aws.schedule(run).await;
    let broken = json!({ "Error": "States.Timeout", "Cause": "" });
    aws.ended(run, "broken", broken, first()).await.unwrap();
    let input = json!({ "run": run, "job": "stopped", "timeout": 60, "tries": first() });
    let input = input.to_string();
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
        "its machine stopped answering, or never started"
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
            "jobs.mac: AWS runs only Linux jobs; run this one on a Mac or on GitHub",
            "jobs.mac: needs a machine with 48 CPUs; the limit is 16",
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

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn only_its_machine_can_take_a_job() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        let make = job(p, "make");
        make.file("page", "page.txt").keep_days(20);
        let cache = DependencyCache::new().home_path("built");
        make.cache("built", cache.key_file("key"));
        job(p, "take").input(&make.file("other", "other.txt"), "x");
        job(p, "apart");
    });
    let run = &aws.submit("1", &one).await;
    aws.schedule(run).await;
    // However often it's asked for, there is one machine.
    for _ in 0..2 {
        aws.launch(run, "make", 1).await.unwrap();
    }
    aws.launch(run, "apart", 1).await.unwrap();
    let machines = aws.machines().await;
    assert_eq!(machines.len(), 2);
    let make = format!("Bearer {run}.make.");
    let (id, script) = machines.iter().find(|(_, s)| s.contains(&make)).unwrap();
    assert_eq!(aws.run(run).await["jobs"]["make"]["instance"], **id);
    let launch = pass(script);

    // Its secret gets the program, and then the job, once.
    let (status, link) = aws.worker("GET /worker/program", launch, json!({})).await;
    assert_eq!(status, 307);
    assert!(link["url"].as_str().unwrap().contains("/workers/arm-aaa"));
    let taken = |token: &str| {
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(token);
        let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        json!({ "worker": hash })
    };
    let register = "POST /worker/register";
    let wrong = format!("{run}.make.{}", "0".repeat(64));
    assert_eq!(aws.worker(register, &wrong, taken("mine")).await.0, 403);
    let other = launch.replace(".make.", ".apart.");
    assert_eq!(aws.worker(register, &other, taken("mine")).await.0, 403);
    for _ in 0..2 {
        let (status, body) = aws.worker(register, launch, taken("mine")).await;
        assert_eq!(status, 200);
        assert_eq!(body["attempt"], 1);
        assert_eq!(body["branch"], "main");
    }
    assert_eq!(aws.worker(register, launch, taken("theirs")).await.0, 403);
    assert_eq!(
        aws.worker("GET /worker/program", launch, json!({})).await.0,
        403
    );
    let statuses = aws.statuses(run).await;
    assert_eq!(statuses, "apart=dispatched make=running take=pending");

    // What it made up is good for its own things only.
    let mine = &format!("{run}.make.mine");
    let link = "POST /worker/link";
    assert_eq!(
        aws.worker(link, launch, json!({ "write": "page" })).await.0,
        403
    );
    let as_other = mine.replace(".make.", ".apart.");
    assert_eq!(
        aws.worker(link, &as_other, json!({ "write": "page" }))
            .await
            .0,
        403
    );
    let (status, page) = aws.worker(link, mine, json!({ "write": "page" })).await;
    assert_eq!(status, 200);
    let url = page["url"].as_str().unwrap();
    // Kept at least as long as it asked.
    assert!(
        url.contains(&format!("/outputs/30/{run}/make/page.tar.gz")),
        "{url}"
    );
    let key = "a".repeat(64);
    // It has no checkpoint.
    let write = json!({ "write_checkpoint": { "sha256": key } });
    for wanted in [json!("read_checkpoint"), write] {
        assert_eq!(aws.worker(link, mine, wanted).await.0, 403);
    }
    let mine_only = json!({ "read_cache": { "cache": "built", "key": key } });
    assert_eq!(
        aws.worker(link, mine, mine_only).await,
        (200, json!({ "link": null }))
    );
    for wrong in [
        json!({ "read_cache": { "cache": "other", "key": key } }),
        json!({ "read_cache": { "cache": "built", "key": "../../outputs/x" } }),
        json!({ "write_cache": { "cache": "other", "key": key, "sha256": key } }),
        json!({ "write_cache": { "cache": "built", "key": "../x", "sha256": key } }),
        json!({ "write_cache": { "cache": "built", "key": key, "sha256": "" } }),
        // It doesn't know which project this is, so nothing may be left.
        json!({ "write_cache": { "cache": "built", "key": key, "sha256": key } }),
        json!({ "write": "nothing" }),
        json!({ "read": { "job_output": { "job": "make", "output": "page" } } }),
        json!({ "read": { "source": "code" } }),
    ] {
        assert_eq!(aws.worker(link, mine, wrong).await.0, 403);
    }

    let lines =
        json!({ "lines": [{ "time": now(), "text": "hello" }, { "time": now(), "text": "" }] });
    assert_eq!(aws.worker("POST /worker/logs", mine, lines).await.0, 200);
    let logs = |job: &str| {
        json!({
            "routeKey": "GET /runs/{run}/jobs/{job}/logs",
            "pathParameters": { "run": run, "job": job },
            "requestContext": { "authorizer": { "iam": { "userArn": "a" } } },
        })
    };
    let answer = aws.platform.handle("api", logs("make")).await.unwrap();
    let body: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["lines"][0]["text"], "hello", "{body}");
    let answer = aws.platform.handle("api", logs("apart")).await.unwrap();
    assert!(answer["body"].as_str().unwrap().contains("\"lines\":[]"));

    // And only until the job is over.
    aws.finished(run, "make", "succeeded").await.unwrap();
    assert_eq!(
        aws.worker(link, mine, json!({ "write": "page" })).await.0,
        403
    );
    assert_eq!(aws.worker(register, launch, taken("mine")).await.0, 403);
    for wrong in ["", "a", "a.b.c", "..", "a.B c.d"] {
        let (status, _) = aws.worker(link, wrong, json!({})).await;
        assert!(status == 401 || status == 403);
    }
}

fn now() -> u128 {
    let since = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    since.as_millis()
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_lost_machine_is_replaced_as_often_as_allowed() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        let job = job(p, "job");
        job.retry_lost_machine(1).retry_failure(1);
    });
    let run = &aws.submit("1", &one).await;
    aws.schedule(run).await;
    aws.launch(run, "job", 1).await.unwrap();
    let (_, old) = aws.machines().await.remove(0);
    let lost = || json!({ "Error": "States.Timeout" });
    let terminate = || json!({ "event": "terminate", "run": run, "job": "job" });
    aws.platform.handle("launcher", terminate()).await.unwrap();
    assert!(aws.machines().await.is_empty());

    // Asking twice doesn't use up two.
    let next = aws.ended(run, "job", lost(), first()).await.unwrap();
    assert_eq!(next, aws.ended(run, "job", lost(), first()).await.unwrap());
    let tries = json!({ "attempt": 2, "lost": 1, "failed": 0 });
    assert_eq!(next, json!({ "again": true, "wait": 10, "tries": tries }));
    aws.launch(run, "job", 2).await.unwrap();
    // The first attempt can't come back.
    aws.launch(run, "job", 1).await.unwrap_err();
    let (_, new) = aws.machines().await.remove(0);
    let register = |script: &str| {
        let pass = pass(script).to_string();
        let aws = &aws;
        async move {
            let body = json!({ "worker": "x" });
            aws.worker("POST /worker/register", &pass, body).await.0
        }
    };
    assert_eq!(register(&old).await, 403);
    assert_eq!(register(&new).await, 200);

    // Failing has an allowance of its own.
    let failed = json!({ "status": "failed", "reason": "'a' exited with 1" });
    let next = aws.ended(run, "job", failed, tries).await.unwrap();
    let tries = json!({ "attempt": 3, "lost": 1, "failed": 1 });
    assert_eq!(next["tries"], tries);
    assert_eq!(aws.in_use().await.0, "1");
    let last = aws.ended(run, "job", lost(), tries).await.unwrap();
    assert_eq!(last, json!({ "again": false }));
    let ended = aws.run(run).await;
    assert_eq!(ended["jobs"]["job"]["status"], "failed");
    let why = "its machine stopped answering, or never started";
    assert_eq!(ended["jobs"]["job"]["reason"], why);

    // Nobody terminated the last machine, so the waker does.
    assert_eq!(aws.machines().await.len(), 1);
    aws.platform.handle("waker", json!({})).await.unwrap();
    assert!(aws.machines().await.is_empty());
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_source_has_to_be_uploaded_first() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        let code = p.source("code");
        job(p, "job").input(&code, "code");
    });
    let submit = |source: Option<&str>| {
        let mut body: Value = serde_json::from_str(&request("1", &one)).unwrap();
        body["source"] = json!(source);
        aws.call("POST /runs", "", body.to_string())
    };
    let hash = "b".repeat(64);
    let (status, body) = submit(None).await;
    assert_eq!(
        (status, &body["errors"][0]),
        (400, &json!("source: is needed by this pipeline"))
    );
    let (status, body) = submit(Some(&hash)).await;
    assert_eq!(
        (status, &body["errors"][0]),
        (400, &json!("source: hasn't been uploaded"))
    );
    assert_eq!(submit(Some("../x")).await.0, 400);

    let upload = |hash: &str| aws.call("POST /sources", "", json!({ "sha256": hash }).to_string());
    assert_eq!(upload("../x").await.0, 400);
    let (status, link) = upload(&hash).await;
    assert_eq!(status, 200);
    // S3 checks that the file is the one that was named.
    let sent = link.to_string().to_lowercase();
    assert!(sent.contains("x-amz-checksum-sha256"), "{link}");
    let s3 = aws_sdk_s3::config::Builder::from(&aws.config).force_path_style(true);
    let put = aws_sdk_s3::Client::from_conf(s3.build()).put_object();
    let put = put
        .bucket(&aws.settings.bucket)
        .key(format!("sources/{hash}.tar.gz"));
    put.send().await.unwrap();
    assert_eq!(submit(Some(&hash)).await.0, 201);
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_that_is_run_again_goes_on_from_its_last_attempt() {
    let aws = aws(LIMITS).await;
    let one = pipeline(|p| {
        p.on_request();
        let first = job(p, "first");
        job(p, "job").needs(&first);
        job(p, "last");
    });
    let run = &aws.submit("1", &one).await;
    aws.schedule(run).await;
    aws.launch(run, "first", 1).await.unwrap();
    let (_, old) = aws.machines().await.remove(0);
    aws.finished(run, "first", "failed").await.unwrap();
    aws.finished(run, "last", "succeeded").await.unwrap();
    aws.schedule(run).await;
    assert_eq!(aws.run(run).await["status"], "failed");
    assert_eq!(aws.in_use().await, ("0".into(), "0".into()));

    let again = async || {
        let body = json!({ "run": run, "again": "someone" }).to_string();
        let event = json!({ "Records": [{ "body": body }] });
        aws.platform.handle("scheduler", event).await.unwrap();
    };
    again().await;
    assert_eq!(
        aws.statuses(run).await,
        "first=dispatched job=pending last=succeeded"
    );
    assert_eq!(aws.run(run).await["status"], "active");
    assert_eq!(aws.in_use().await.0, "1");
    // The first attempt can't come back, nor its machine.
    let body = json!({ "worker": "x" });
    let register = aws.worker("POST /worker/register", pass(&old), body).await;
    assert_eq!(register.0, 403);
    aws.launch(run, "first", 1).await.unwrap_err();
    aws.launch(run, "first", 2).await.unwrap();
    // Asking again changes nothing while it runs.
    again().await;
    assert_eq!(aws.run(run).await["jobs"]["first"]["attempt"], 2);
    let tries = json!({ "attempt": 2, "lost": 0, "failed": 0 });
    let done = json!({ "status": "succeeded", "reason": "" });
    aws.ended(run, "first", done, tries).await.unwrap();
    aws.schedule(run).await;
    aws.finished(run, "job", "succeeded").await.unwrap();
    aws.schedule(run).await;
    assert_eq!(aws.run(run).await["status"], "succeeded");
    assert_eq!(aws.in_use().await, ("0".into(), "0".into()));
    // Nor when all of it has succeeded.
    again().await;
    assert_eq!(aws.run(run).await["status"], "succeeded");
}
