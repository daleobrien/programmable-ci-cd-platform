//! A platform that is connected to a stand-in for GitHub, with machines that
//! only say what they're told to.

use std::collections::BTreeSet;
use std::time::Duration;

use control_plane::{Limits, Platform};
use serde_json::{Value, json};

use crate::fake::{APP, GitHub, INSTALLATION, archive, branch};
use crate::stand_in::{Aws, aws};

pub const THING: u64 = 1;

pub struct Connected {
    pub aws: Aws,
    pub github: GitHub,
    /// The function that has the App's key.
    pub function: Platform,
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
    Connected {
        aws,
        github,
        function,
    }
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
            let describe = sfn.describe_execution();
            let describe = describe.execution_arn(execution.execution_arn).send();
            let input = describe.await.unwrap().input.unwrap();
            let input: Value = serde_json::from_str(&input).unwrap();
            let text = |name: &str| input[name].as_str().unwrap().to_string();
            all.push((text("run"), text("job")));
        }
        all
    }

    /// Does what a machine would for each run that works out pipelines. One
    /// whose `.pipe` has no `evaluation.json` doesn't build.
    async fn evaluate(&self) -> bool {
        let mut any = false;
        for (run, job) in self.started().await {
            let there = self.run(&run).await;
            if job != "evaluate" || there["status"] != "active" {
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
