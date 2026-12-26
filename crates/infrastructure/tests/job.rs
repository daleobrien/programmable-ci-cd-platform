//! Makes the stacks in a stand-in for AWS, and runs a job through them.
//!
//! See `control-plane/tests/lifecycle.rs` for the stand-in, which has to be
//! new each time. This also needs the `aws` command.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use aws_config::{BehaviorVersion, Region};
use aws_sdk_dynamodb::config::Credentials;
use control_plane::{Limits, Platform, Settings};
use infrastructure::{
    FROM_MACHINES, GITHUB_HOOK, GITHUB_KEY, WEB_SIGN_IN, control, deployer, machines, storage,
};
use pipeline_api::*;
use serde_json::{Value, json};

const REGION: &str = "ap-southeast-4";

fn stand_in() -> String {
    let address = std::env::var("PIPE_TEST_AWS").expect("PIPE_TEST_AWS is the stand-in's address");
    assert!(address.starts_with("http://127.0.0.1:"), "not a stand-in");
    address
}

/// A command that can only reach the stand-in.
fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("AWS_") {
            command.env_remove(name);
        }
    }
    command
        .env("AWS_ENDPOINT_URL", stand_in())
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_CONFIG_FILE", "/dev/null")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null");
    command
}

fn run(command: &mut Command) -> (bool, String) {
    let ran = command.output().unwrap();
    let text = [ran.stdout, ran.stderr].concat();
    (ran.status.success(), String::from_utf8(text).unwrap())
}

fn aws(arguments: &[&str]) -> Value {
    let mut command = command("aws");
    command.args(arguments).args(["--region", REGION]);
    let (worked, text) = run(command.args(["--output", "json"]));
    assert!(worked, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Makes a stack in one go. `pipe-aws` uses change sets, but Moto forgets the
/// outputs of a stack made that way.
fn create(name: &str, template: &Value, parameters: &[&str]) {
    let body = template.to_string();
    let mut create = vec!["cloudformation", "create-stack", "--stack-name", name];
    create.extend(["--template-body", &body, "--capabilities", "CAPABILITY_IAM"]);
    if !parameters.is_empty() {
        create.push("--parameters");
        create.extend(parameters);
    }
    aws(&create);
}

/// The functions, each with the settings it was deployed with.
struct Functions(BTreeMap<String, Platform>);

impl Functions {
    async fn call(&self, name: &str, event: Value) -> Result<Value, control_plane::Error> {
        self.0[name].handle(name, event).await
    }

    async fn api(&self, route: &str, run: &str, body: &Value) -> Value {
        let event = json!({
            "routeKey": route,
            "pathParameters": { "run": run },
            "body": body.to_string(),
            "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
        });
        let answer = self.call("api", event).await.unwrap();
        serde_json::from_str(answer["body"].as_str().unwrap()).unwrap()
    }

    async fn schedule(&self, run: &str) {
        let body = json!({ "run": run }).to_string();
        let message = json!({ "Records": [{ "body": body }] });
        self.call("scheduler", message).await.unwrap();
    }
}

/// Fills in a step's parameters from the state's data.
fn fill(parameters: &Value, data: &Value) -> Value {
    let Value::Object(map) = parameters else {
        return parameters.clone();
    };
    let filled = map.iter().map(|(key, value)| match key.strip_suffix(".$") {
        None => (key.clone(), fill(value, data)),
        Some(key) => {
            let path = value.as_str().unwrap();
            let value = match path {
                "$$.Task.Token" => "token".into(),
                _ => at(data, path),
            };
            (key.into(), value)
        }
    });
    filled.collect::<serde_json::Map<_, _>>().into()
}

fn at(data: &Value, path: &str) -> Value {
    let pointer = path.strip_prefix('$').unwrap().replace('.', "/");
    data.pointer(&pointer)
        .unwrap_or_else(|| panic!("no {path} in {data}"))
        .clone()
}

/// Does what Step Functions would with a definition. `outcomes` is how each
/// machine says its job ended. Gives the steps that were taken.
async fn execute(
    functions: &Functions,
    definition: &Value,
    mut data: Value,
    outcomes: &[Value],
) -> Vec<String> {
    let mut outcomes = outcomes.iter();
    let mut step = definition["StartAt"].as_str().unwrap();
    let mut taken = Vec::new();
    loop {
        taken.push(step.to_string());
        let state = &definition["States"][step];
        let mut next = &state["Next"];
        let result = match state["Type"].as_str().unwrap() {
            "Task" => {
                let given = fill(&state["Parameters"], &data);
                let resource = state["Resource"].as_str().unwrap();
                match resource {
                    "arn:aws:states:::lambda:invoke.waitForTaskToken" => {
                        assert_eq!(given["FunctionName"], "${Launcher}");
                        assert!(at(&data, state["TimeoutSecondsPath"].as_str().unwrap()).is_u64());
                        let launch = functions.call("launcher", given["Payload"].clone());
                        launch.await.unwrap();
                        outcomes.next().unwrap().clone()
                    }
                    "${Launcher}" => functions.call("launcher", given).await.unwrap(),
                    "${Recorder}" => functions.call("recorder", given).await.unwrap(),
                    other => panic!("can't call {other}"),
                }
            }
            "Choice" => {
                let choice = &state["Choices"][0];
                let value = at(&data, choice["Variable"].as_str().unwrap());
                next = match value == choice["BooleanEquals"] {
                    true => &choice["Next"],
                    false => &state["Default"],
                };
                Value::Null
            }
            "Wait" => {
                assert!(at(&data, state["SecondsPath"].as_str().unwrap()).is_u64());
                Value::Null
            }
            "Pass" => at(&data, state["InputPath"].as_str().unwrap()),
            "Succeed" => {
                assert!(outcomes.next().is_none());
                return taken;
            }
            other => panic!("can't do {other}"),
        };
        if let Some(path) = state["ResultPath"].as_str() {
            data[path.strip_prefix("$.").unwrap()] = result;
        }
        step = next.as_str().unwrap();
    }
}

fn stack_outputs(name: &str) -> BTreeMap<String, String> {
    let query = "Stacks[0].Outputs[].[OutputKey, OutputValue]";
    let stacks = ["cloudformation", "describe-stacks", "--stack-name", name];
    let pairs = aws(&[&stacks[..], &["--query", query]].concat());
    serde_json::from_value::<Vec<(String, String)>>(pairs)
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_goes_through_what_the_templates_make() {
    let limits = Limits {
        jobs: 8,
        jobs_per_run: 4,
        cpus: 128,
        job_hours: 30,
    };
    create("pipe-deployer", &deployer("repo:a@1/b@2", "{}", true), &[]);
    // Moto can't make a secret from a template, so these are given to it.
    let mut storage = storage();
    let resources = storage["Resources"].as_object_mut().unwrap();
    let kept = [GITHUB_KEY, GITHUB_HOOK, WEB_SIGN_IN];
    let kept = kept.map(|name| (name, resources.remove(name).unwrap()));
    for (name, made) in kept {
        assert_eq!(made["Type"], "AWS::SecretsManager::Secret");
        let secret = aws(&["secretsmanager", "create-secret", "--name", name]);
        storage["Outputs"][name]["Value"] = secret["ARN"].clone();
    }
    create("pipe-storage", &storage, &[]);
    let bucket = stack_outputs("pipe-storage")["Bucket"].clone();
    // Moto wants there to be a program, and never runs it.
    let program = std::env::temp_dir().join(format!("pipe-program-{}", std::process::id()));
    std::fs::write(&program, "").unwrap();
    let (bucket, body) = (bucket.as_str(), program.to_str().unwrap());
    aws(&[
        "s3api",
        "put-object",
        "--bucket",
        bucket,
        "--key",
        "program",
        "--body",
        body,
    ]);
    std::fs::remove_file(&program).unwrap();

    // Moto can't build images, so these are given to it.
    let mut machines = machines();
    let resources = machines["Resources"].as_object_mut().unwrap();
    resources.retain(|_, r| !r["Type"].as_str().unwrap().starts_with("AWS::ImageBuilder"));
    let outputs = machines["Outputs"].as_object_mut().unwrap();
    outputs.retain(|name, _| !name.starts_with("Image"));
    create("pipe-machines", &machines, &[]);
    let mut given = stack_outputs("pipe-machines");
    for name in ["ImageArm", "ImageX86"] {
        let image = aws(&["ec2", "register-image", "--name", name]);
        given.insert(name.into(), image["ImageId"].as_str().unwrap().into());
    }
    assert_eq!(
        given.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        FROM_MACHINES.into()
    );
    for (name, value) in [
        ("AlertEmail", "someone@example.com"),
        ("Program", "program"),
        ("WorkerArm", "workers/aarch64-abc"),
        ("WorkerX86", "workers/x86_64-def"),
    ] {
        given.insert(name.into(), value.into());
    }
    // A comma would otherwise end the value.
    let given = given.iter().map(|(name, value)| {
        let value = value.replace(',', "\\,");
        format!("ParameterKey={name},ParameterValue={value}")
    });
    let given: Vec<String> = given.collect();
    let given: Vec<&str> = given.iter().map(String::as_str).collect();
    let mut control = control(&limits);
    // Moto passes over an HTTP API, and then can't give its address.
    control["Outputs"].as_object_mut().unwrap().remove("Url");
    for name in ["Launcher", "Worker", "Web"] {
        let function = &mut control["Resources"][name]["Properties"];
        function["Environment"]["Variables"]["PIPE_URL"] = json!("https://api.test");
    }
    create("pipe-control", &control, &given);

    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url(stand_in())
        .load()
        .await;
    let deployed = aws(&["lambda", "list-functions"]);
    let deployed = deployed["Functions"].as_array().unwrap().iter();
    let functions = deployed.map(|function| {
        let set = &function["Environment"]["Variables"];
        let settings = Settings::read(|name| Some(set[name].as_str()?.into())).unwrap();
        let name = set["PIPE_FUNCTION"].as_str().unwrap().to_string();
        (name, Platform::new(&config, settings))
    });
    let functions = Functions(functions.collect());
    assert_eq!(functions.0.len(), 9);
    // Without an App, looking does nothing.
    let every = || json!({ "look": "everywhere" });
    functions.call("github", every()).await.unwrap();
    // It is that secret that it reads.
    let put = ["secretsmanager", "put-secret-value", "--secret-string", "x"];
    aws(&[&put[..], &["--secret-id", GITHUB_KEY]].concat());
    let why = functions.call("github", every()).await.unwrap_err();
    assert_eq!(why.to_string(), "the App's secret can't be read");
    // Nor is anyone believed without the other.
    let signature = format!("sha256={}", "0".repeat(64));
    let headers = json!({
        "x-hub-signature-256": signature, "x-github-event": "push", "x-github-delivery": "1",
    });
    let called = functions.call("hook", json!({ "headers": headers, "body": "{}" }));
    assert_eq!(called.await.unwrap()["statusCode"], 503);
    let home = functions.call("web", json!({ "routeKey": "GET /" }));
    assert_eq!(home.await.unwrap()["statusCode"], 503);

    let evaluation = Pipelines::new().add("test", |p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.retry_lost_machine(1).run("a", "true");
        let after = p.job("after", Machine::linux(Arch::Any));
        after.needs(&job).run("a", "true");
    });
    let document = evaluation.evaluate().pipelines.remove(0).document.unwrap();
    let pipeline: Value = serde_json::from_str(&document.to_string()).unwrap();
    let submission = json!({
        "idempotency_key": "one",
        "pipeline": pipeline,
        "commit": "0".repeat(40),
    });
    let answer = functions.api("POST /runs", "", &submission).await;
    let run = answer["run"].as_str().unwrap();
    functions.schedule(run).await;

    // What the scheduler really gave the state machine.
    let machine = &stack_outputs("pipe-control")["StateMachine"];
    let list = [
        "stepfunctions",
        "list-executions",
        "--state-machine-arn",
        machine,
    ];
    let executions = aws(&list);
    let execution = executions["executions"][0]["executionArn"]
        .as_str()
        .unwrap();
    let describe = ["stepfunctions", "describe-execution", "--execution-arn"];
    let input = aws(&[&describe[..], &[execution]].concat());
    let input = serde_json::from_str(input["input"].as_str().unwrap()).unwrap();
    let definition = control["Resources"]["Job"]["Properties"]["DefinitionString"].as_str();
    let definition = serde_json::from_str(definition.unwrap()).unwrap();
    let outcomes = [
        json!({ "status": "lost", "reason": "AWS took its machine back" }),
        json!({ "status": "failed", "reason": "'a' exited with 1" }),
    ];
    let taken = execute(&functions, &definition, input, &outcomes).await;
    let once = ["Run", "Terminate", "Record", "Again"];
    assert_eq!(taken[..4], once);
    assert_eq!(taken[4..6], ["Wait", "Count"]);
    assert_eq!(taken[6..10], once);
    assert_eq!(taken[10..], ["Done"]);
    functions.schedule(run).await;

    let body = functions.api("GET /runs/{run}", run, &json!({})).await;
    assert_eq!(body["status"], "failed");
    let job = &body["jobs"]["job"];
    assert_eq!(job["reason"], "'a' exited with 1");
    assert_eq!(job["attempt"], 2);
    assert_eq!(body["jobs"]["after"]["status"], "skipped");
    let query = "Reservations[].Instances[].State.Name";
    let machines = aws(&["ec2", "describe-instances", "--query", query]);
    assert_eq!(machines, json!(["terminated", "terminated"]));
}
