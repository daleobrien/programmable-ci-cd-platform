//! A platform that is connected to a stand-in for GitHub, with machines that
//! only say what they're told to.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use control_plane::{Limits, Platform};
use serde_json::{Value, json};

use crate::fake::{APP, GitHub, INSTALLATION, archive, branch};
use crate::stand_in::{Aws, aws};

pub const THING: u64 = 1;
pub const SIGNED_WITH: &str = "signed with this";

pub struct Connected {
    pub aws: Aws,
    pub github: GitHub,
    /// The function that has the App's key.
    pub function: Platform,
    /// The one that GitHub calls.
    pub hook: Platform,
    /// The run and job of each execution, as those never change.
    known: Mutex<HashMap<String, (String, String)>>,
}

/// Has one repository, that is empty and has been looked at.
pub async fn connected(limits: Limits) -> Connected {
    let all = just_connected(limits).await;
    all.look().await;
    all
}

pub async fn just_connected(limits: Limits) -> Connected {
    let aws = aws(limits).await;
    let github = GitHub::new();
    let kept = json!({
        "app": APP, "slug": "pipe-someone", "key": github.key,
        "installed": {
            "id": INSTALLATION,
            "repositories": [{ "id": THING, "full_name": "someone/thing" }],
        },
    });
    let secrets = aws_sdk_secretsmanager::Client::new(&aws.config);
    let secret = secrets.create_secret().name(&aws.settings.bucket);
    let secret = secret.secret_string(kept.to_string()).send().await.unwrap();
    let mut settings = aws.settings.clone();
    settings.machines = None;
    settings.github = Some(control_plane::GitHub {
        key: secret.arn.unwrap(),
        api: github.url.clone(),
        image: "ami-1".into(),
        wait: Duration::from_millis(5),
    });
    let function = Platform::new(&aws.config, settings);
    let secret = secrets.create_secret();
    let secret = secret.name(format!("{}-hook", aws.settings.bucket));
    let secret = secret.secret_string(SIGNED_WITH).send().await.unwrap();
    let mut settings = aws.settings.clone();
    // It has nothing else.
    settings.machines = None;
    settings.table = String::new();
    settings.queue = String::new();
    settings.hook_secret = secret.arn.unwrap();
    let hook = Platform::new(&aws.config, settings);
    Connected {
        aws,
        github,
        function,
        hook,
        known: Mutex::default(),
    }
}

/// What the API makes of a request that GitHub signed.
pub fn signed(with: &str, event: &str, id: &str, body: &str) -> Value {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, with.as_bytes());
    let tag = ring::hmac::sign(&key, body.as_bytes());
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    json!({
        "routeKey": "POST /github",
        "headers": {
            "x-hub-signature-256": format!("sha256={hex}"),
            "x-github-event": event,
            "x-github-delivery": id,
        },
        "body": body,
        "isBase64Encoded": false,
    })
}

/// What a pipeline crate would write.
pub fn evaluation(pipelines: &[Value]) -> String {
    let pipelines = pipelines
        .iter()
        .map(|p| json!({ "name": p["name"], "mistakes": [], "document": p }));
    let pipelines: Vec<Value> = pipelines.collect();
    json!({ "format": pipeline_api::FORMAT, "pipelines": pipelines }).to_string()
}

impl Connected {
    /// Has a commit, named with one character, with these pipelines.
    pub fn commit(&self, digit: &str, pipelines: &[Value]) -> String {
        let evaluation = evaluation(pipelines);
        let files = [
            (".pipe/Cargo.toml", "[package]"),
            (".pipe/evaluation.json", evaluation.as_str()),
            ("which", digit),
        ];
        self.commit_with(digit, &files)
    }

    pub fn commit_with(&self, digit: &str, files: &[(&str, &str)]) -> String {
        let commit = digit.repeat(40);
        let mut state = self.github.state();
        state
            .sources
            .insert(commit.clone(), archive(&commit, files));
        commit
    }

    pub fn push(&self, name: &str, commit: &str) {
        let mut state = self.github.state();
        let branches = state.branches.entry(THING).or_default();
        branches.retain(|b| b["name"] != name);
        branches.push(branch(name, commit));
    }

    /// Changes a pull request, or opens it.
    pub fn pull(&self, pull: Value) {
        let mut state = self.github.state();
        let pulls = state.pulls.entry(THING).or_default();
        pulls.retain(|p| p["number"] != pull["number"]);
        pulls.push(pull);
    }

    /// What happens every five minutes, and all that follows.
    pub async fn look(&self) {
        let every = json!({ "look": "everywhere" });
        self.function.handle("github", every).await.unwrap();
        self.settle().await;
    }

    /// Delivers every message, and has machines work out pipelines, until
    /// nothing more happens.
    pub async fn settle(&self) {
        loop {
            let scheduled = self.deliver(&self.aws.settings.queue).await;
            let looked = self.deliver(&self.aws.settings.looks).await;
            let evaluated = self.evaluate().await;
            if !(scheduled || looked || evaluated) {
                return;
            }
        }
    }

    /// Has GitHub call the webhook, and gives the status of the answer.
    pub async fn call(&self, event: &str, id: &str, payload: &Value) -> u64 {
        let body = payload.to_string();
        let event = signed(SIGNED_WITH, event, id, &body);
        self.call_with(event).await
    }

    pub async fn call_with(&self, event: Value) -> u64 {
        let answer = self.hook.handle("hook", event).await.unwrap();
        answer["statusCode"].as_u64().unwrap()
    }

    async fn deliver(&self, queue: &str) -> bool {
        let sqs = aws_sdk_sqs::Client::new(&self.aws.config);
        let receive = sqs.receive_message().queue_url(queue);
        let batch = receive.max_number_of_messages(10).send().await.unwrap();
        for message in batch.messages() {
            let event = json!({ "Records": [{ "body": message.body().unwrap() }] });
            let done = match queue == self.aws.settings.looks {
                true => self.function.handle("github", event).await,
                false => self.aws.platform.handle("scheduler", event).await,
            };
            done.unwrap();
            let delete = sqs.delete_message().queue_url(queue);
            let delete = delete.receipt_handle(message.receipt_handle().unwrap());
            delete.send().await.unwrap();
        }
        !batch.messages().is_empty()
    }

    /// Every run and job whose state machine was started, oldest first.
    pub async fn started(&self) -> Vec<(String, String)> {
        let sfn = aws_sdk_sfn::Client::new(&self.aws.config);
        let list = sfn.list_executions();
        let list = list.state_machine_arn(&self.aws.settings.state_machine);
        let mut all = Vec::new();
        for execution in list.send().await.unwrap().executions {
            let arn = execution.execution_arn;
            let known = self.known.lock().unwrap().get(&arn).cloned();
            if let Some(known) = known {
                all.push(known);
                continue;
            }
            let describe = sfn.describe_execution().execution_arn(&arn).send();
            let input = describe.await.unwrap().input.unwrap();
            let input: Value = serde_json::from_str(&input).unwrap();
            let text = |name: &str| input[name].as_str().unwrap().to_string();
            let one = (text("run"), text("job"));
            self.known.lock().unwrap().insert(arn, one.clone());
            all.push(one);
        }
        all
    }

    /// Does what a machine would for each run that works out pipelines. One
    /// whose `.pipe` has no `evaluation.json` doesn't build.
    async fn evaluate(&self) -> bool {
        let mut any = false;
        for (run, job) in self.started().await {
            let there = self.run(&run).await;
            // Not one that was run again, and has yet to start again.
            if job != "evaluate" || there["jobs"][&job]["status"] != "dispatched" {
                continue;
            }
            any = true;
            let status = match self.pipe(&run).await {
                Some(written) => {
                    let key = format!("outputs/14/{run}/evaluate/evaluation.tar.gz");
                    self.put(&key, packed("evaluation.json", &written)).await;
                    "succeeded"
                }
                None => "failed",
            };
            self.end(&run, "evaluate", status).await;
        }
        any
    }

    /// The answer in the only thing that such a run is given.
    async fn pipe(&self, run: &str) -> Option<String> {
        let table = &self.aws.settings.table;
        let db = aws_sdk_dynamodb::Client::new(&self.aws.config);
        let key = |t: String| aws_sdk_dynamodb::types::AttributeValue::S(t);
        let get = db.get_item().table_name(table);
        let get = get
            .key("pk", key(format!("RUN#{run}")))
            .key("sk", key("RUN".into()));
        let item = get.send().await.unwrap().item.unwrap();
        let source = item["source"].as_s().unwrap();
        let get = self.s3().get_object().bucket(&self.aws.settings.bucket);
        let get = get.key(format!("sources/{source}.tar.gz")).send().await;
        let bytes = get.unwrap().body.collect().await.unwrap().into_bytes();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().display().to_string();
            assert!(path.starts_with(".pipe/"), "{path}");
            if path == ".pipe/evaluation.json" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
                return Some(text);
            }
        }
        None
    }

    pub fn s3(&self) -> aws_sdk_s3::Client {
        let config = aws_sdk_s3::config::Builder::from(&self.aws.config);
        aws_sdk_s3::Client::from_conf(config.force_path_style(true).build())
    }

    async fn put(&self, key: &str, body: Vec<u8>) {
        let put = self.s3().put_object().bucket(&self.aws.settings.bucket);
        put.key(key).body(body.into()).send().await.unwrap();
    }

    /// Has a job's state machine say how it ended.
    pub async fn end(&self, run: &str, job: &str, status: &str) -> Value {
        let attempt = self.run(run).await["jobs"][job]["attempt"].as_u64();
        let event = json!({
            "run": run, "job": job,
            "outcome": { "status": status, "reason": if status == "failed" { "'a' exited with 1" } else { "" } },
            "tries": { "attempt": attempt.unwrap_or(1), "lost": 0, "failed": 0 },
        });
        self.aws.platform.handle("recorder", event).await.unwrap()
    }

    pub async fn run(&self, run: &str) -> Value {
        let event = json!({
            "routeKey": "GET /runs/{run}",
            "pathParameters": { "run": run },
            "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
        });
        let answer = self.aws.platform.handle("api", event).await.unwrap();
        serde_json::from_str(answer["body"].as_str().unwrap()).unwrap()
    }

    /// Runs that GitHub started, apart from working out pipelines.
    pub async fn runs(&self) -> Vec<Value> {
        let started = self.started().await;
        let started = started.into_iter().filter(|(_, job)| job != "evaluate");
        let ids: BTreeSet<String> = started.map(|(run, _)| run).collect();
        let mut runs = Vec::new();
        for id in ids {
            runs.push(self.run(&id).await);
        }
        runs
    }

    /// Each run in a few words, such as `ci push main 111`.
    pub async fn told(&self) -> BTreeSet<String> {
        let runs = self.runs().await;
        let runs = runs.iter().map(|run| {
            let of = |name: &str| run[name].as_str().unwrap().to_string();
            let from = match run["pull_request"].as_u64() {
                Some(number) => number.to_string(),
                None => of("branch"),
            };
            format!(
                "{} {} {from} {}",
                of("pipeline"),
                of("event"),
                &of("commit")[..3]
            )
        });
        runs.collect()
    }

    /// What GitHub shows on a commit: `name: state, title [button]`, with a
    /// new one in place of any older of the same name.
    pub fn shows(&self, head: &str) -> Vec<String> {
        let mut all = std::collections::BTreeMap::new();
        for check in self.checks(head) {
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            let state = match text(&check["status"]).as_str() {
                "completed" => text(&check["conclusion"]),
                other => other.to_string(),
            };
            let button = check["actions"][0]["label"].as_str();
            let button = button.map(|b| format!(" [{b}]")).unwrap_or_default();
            let title = text(&check["output"]["title"]);
            let name = text(&check["name"]);
            all.insert(name.clone(), format!("{name}: {state}, {title}{button}"));
        }
        all.into_values().collect()
    }

    pub fn checks(&self, head: &str) -> Vec<Value> {
        let state = self.github.state();
        let all = state.checks.iter().filter(|c| c["head_sha"] == head);
        all.cloned().collect()
    }

    /// Has someone press the button on the newest check of this name. GitHub
    /// couldn't deliver it, but has it on record.
    pub fn press(&self, head: &str, name: &str, by: (&str, u64)) {
        let checks = self.checks(head);
        let check = checks.iter().rfind(|c| c["name"] == name).unwrap();
        let payload = json!({
            "action": "requested_action",
            "requested_action": { "identifier": check["actions"][0]["identifier"] },
            "check_run": { "external_id": check["external_id"] },
        });
        self.sent("check_run", payload, by);
    }

    pub fn rerun(&self, head: &str, by: (&str, u64)) {
        let payload = json!({ "action": "rerequested", "check_suite": { "head_sha": head } });
        self.sent("check_suite", payload, by);
    }

    pub fn sent(&self, event: &str, mut payload: Value, by: (&str, u64)) {
        payload["sender"] = json!({ "login": by.0, "id": by.1 });
        payload["repository"] = json!({ "id": THING });
        let mut state = self.github.state();
        let id = 1000 + state.deliveries.len() as u64;
        let now = aws_smithy_types::DateTime::from(std::time::SystemTime::now());
        let now = now
            .fmt(aws_smithy_types::date_time::Format::DateTime)
            .unwrap();
        let sent = crate::fake::delivery(id, event, &now, &payload);
        state.deliveries.push(sent);
    }

    /// Has a job print something.
    pub async fn print(&self, run: &str, job: &str, lines: &[&str]) {
        let logs = aws_sdk_cloudwatchlogs::Client::new(&self.aws.config);
        let (group, stream) = (&self.aws.settings.job_logs, format!("{run}/{job}"));
        let create = logs.create_log_stream().log_group_name(group);
        create.log_stream_name(&stream).send().await.unwrap();
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
        let mut put = logs.put_log_events().log_group_name(group);
        put = put.log_stream_name(stream);
        for line in lines {
            let event = aws_sdk_cloudwatchlogs::types::InputLogEvent::builder();
            let event = event.timestamp(now.as_millis() as i64).message(*line);
            put = put.log_events(event.build().unwrap());
        }
        put.send().await.unwrap();
    }

    pub async fn allow(&self, settings: Value) {
        let text = |t: &str| aws_sdk_dynamodb::types::AttributeValue::S(t.into());
        let put = aws_sdk_dynamodb::Client::new(&self.aws.config).put_item();
        let put = put.table_name(&self.aws.settings.table);
        let put = put
            .item("pk", text(&control_plane::repository_key(THING)))
            .item("sk", text("SETTINGS"))
            .item("note", text(&settings.to_string()));
        put.send().await.unwrap();
    }

    /// As if a worker had made this many attempts at a job.
    pub async fn attempted(&self, run: &str, job: &str, attempts: u64) {
        use aws_sdk_dynamodb::types::AttributeValue::{N, S};
        let update = aws_sdk_dynamodb::Client::new(&self.aws.config).update_item();
        let update = update.table_name(&self.aws.settings.table);
        let update = update.key("pk", S(format!("RUN#{run}")));
        let update = update.key("sk", S(format!("JOB#{job}")));
        let update = update.update_expression("SET attempt = :n");
        let update = update.expression_attribute_values(":n", N(attempts.to_string()));
        update.send().await.unwrap();
    }

    /// As if a note had never been written.
    pub async fn forget(&self, name: &str) {
        let text = |t: &str| aws_sdk_dynamodb::types::AttributeValue::S(t.into());
        let delete = aws_sdk_dynamodb::Client::new(&self.aws.config).delete_item();
        let delete = delete.table_name(&self.aws.settings.table);
        let delete = delete.key("pk", text(&control_plane::repository_key(THING)));
        delete.key("sk", text(name)).send().await.unwrap();
    }

    pub async fn pause(&self, paused: bool) {
        let route = if paused {
            "POST /pause"
        } else {
            "POST /resume"
        };
        let event = json!({
            "routeKey": route,
            "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
        });
        self.aws.platform.handle("api", event).await.unwrap();
    }
}

fn packed(name: &str, text: &str) -> Vec<u8> {
    let zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(zip);
    let mut header = tar::Header::new_ustar();
    header.set_size(text.len() as u64);
    header.set_mode(0o644);
    tar.append_data(&mut header, name, text.as_bytes()).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}
