//! Makes the stacks in a stand-in for AWS, and runs a job through them.
//!
//! See `control-plane/tests/lifecycle.rs` for the stand-in, which has to be
//! new each time. This also needs the `aws` command.

use std::process::Command;

use aws_config::{BehaviorVersion, Region};
use aws_sdk_dynamodb::config::Credentials;
use control_plane::{Limits, Platform, Settings};
use infrastructure::{control, storage};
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

/// Does what Step Functions would with a definition.
async fn execute(platform: &Platform, definition: &Value, mut data: Value) {
    let mut at = definition["StartAt"].as_str().unwrap();
    loop {
        let state = &definition["States"][at];
        let result = match state["Type"].as_str().unwrap() {
            "Pass" => state["Result"].clone(),
            "Task" => {
                let given = state["Parameters"].as_object().unwrap().iter();
                let given = given.map(|(key, value)| match key.strip_suffix(".$") {
                    None => (key.clone(), value.clone()),
                    Some(key) => {
                        let path = value.as_str().unwrap().strip_prefix("$.").unwrap();
                        (key.into(), data[path].clone())
                    }
                });
                let event = given.collect::<serde_json::Map<_, _>>().into();
                platform.handle("recorder", event).await.unwrap()
            }
            other => panic!("can't do {other}"),
        };
        if let Some(path) = state["ResultPath"].as_str() {
            data[path.strip_prefix("$.").unwrap()] = result;
        }
        match state["Next"].as_str() {
            Some(next) => at = next,
            None => return assert_eq!(state["End"], true),
        }
    }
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
    create("pipe-storage", &storage(), &[]);
    let query = "Stacks[0].Outputs[?OutputKey=='Bucket'].OutputValue | [0]";
    let bucket = aws(&["cloudformation", "describe-stacks", "--query", query]);
    // Moto wants there to be a program, and never runs it.
    let program = std::env::temp_dir().join(format!("pipe-program-{}", std::process::id()));
    std::fs::write(&program, "").unwrap();
    let (bucket, body) = (bucket.as_str().unwrap(), program.to_str().unwrap());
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
    let email = "ParameterKey=AlertEmail,ParameterValue=someone@example.com";
    let program = "ParameterKey=Program,ParameterValue=program";
    let mut control = control(&limits);
    // Moto passes over an HTTP API, and then can't give its address.
    control["Outputs"].as_object_mut().unwrap().remove("Url");
    create("pipe-control", &control, &[email, program]);

    // The functions' settings, as they were deployed.
    let functions = aws(&["lambda", "list-functions"]);
    let functions = functions["Functions"].as_array().unwrap();
    assert_eq!(functions.len(), 4);
    let variables = |f: &Value| f["Environment"]["Variables"].clone();
    let mut all = functions.iter().map(variables);
    let set = all.find(|v| v["PIPE_FUNCTION"] == "scheduler").unwrap();
    let text = |name: &str| set[name].as_str().unwrap().to_string();
    let number = |name: &str| text(name).parse().unwrap();
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url(stand_in())
        .load()
        .await;
    let settings = Settings {
        table: text("PIPE_TABLE"),
        bucket: text("PIPE_BUCKET"),
        queue: text("PIPE_QUEUE"),
        state_machine: text("PIPE_STATE_MACHINE"),
        limits: Limits {
            jobs: number("PIPE_MAX_JOBS"),
            jobs_per_run: number("PIPE_MAX_JOBS_PER_RUN"),
            cpus: number("PIPE_MAX_CPUS"),
            job_hours: number("PIPE_MAX_JOB_HOURS"),
        },
    };
    let platform = Platform::new(&config, settings);

    let evaluation = Pipelines::new().add("test", |p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.run("a", "true");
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
    let call = |route: &str, run: &str| {
        json!({
            "routeKey": route,
            "pathParameters": { "run": run },
            "body": submission.to_string(),
            "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
        })
    };
    let answer = platform
        .handle("api", call("POST /runs", ""))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    let run = body["run"].as_str().unwrap();

    let message = json!({ "Records": [{ "body": json!({ "run": run }).to_string() }] });
    platform.handle("scheduler", message.clone()).await.unwrap();
    let definition = control["Resources"]["Job"]["Properties"]["DefinitionString"].as_str();
    let definition = &serde_json::from_str(definition.unwrap()).unwrap();
    execute(&platform, definition, json!({ "run": run, "job": "job" })).await;
    platform.handle("scheduler", message).await.unwrap();

    let answer = platform
        .handle("api", call("GET /runs/{run}", run))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["status"], "failed");
    assert_eq!(
        body["jobs"]["job"]["reason"],
        "this platform can't run commands yet"
    );
    assert!(body["jobs"]["job"]["started"].is_string());
    assert_eq!(body["jobs"]["after"]["status"], "skipped");
}
