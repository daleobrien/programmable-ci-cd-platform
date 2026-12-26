//! `pipe run --aws`, all the way to a job's machine and back.

#[allow(dead_code, reason = "each test uses some of it")]
#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
#[path = "../../worker/tests/world/mod.rs"]
mod world;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use world::{World, world};

const PIPELINE: &str = r#"
use pipeline_api::*;
fn main() -> std::process::ExitCode {
    Pipelines::new().add("test", |p| {
        p.on_request();
        let who = p.text_parameter("who", "").default("nobody");
        let code = p.source("code");
        let make = p.job("make", Machine::linux(Arch::Any));
        make.input(&code, "code");
        make.run("say", "cat code/new.txt; ls -A code; mkdir out; echo \"for $WHO\" > out/page")
            .env("WHO", &who);
        let page = make.directory("page", "out");
        let take = p.job("take", Machine::linux(Arch::Any));
        take.input(&page, "in").run("look", "cat in/page; exit 4");
        let after = p.job("after", Machine::linux(Arch::Any));
        after.needs(&take).run("a", "true");
        let mac = p.job("mac", Machine::macos(Arch::Any));
        mac.run("a", "true");
    }).write()
}
"#;

fn git(folder: &Path, arguments: &[&str]) {
    let mut git = Command::new("git");
    git.current_dir(folder)
        .args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
    let ran = git.args(arguments).output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
}

/// Does what Step Functions would for whatever the scheduler starts.
async fn run_jobs(world: &World) {
    let sfn = aws_sdk_sfn::Client::new(&world.aws.config);
    let mut done = 0;
    while done < 2 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let list = sfn.list_executions();
        let list = list.state_machine_arn(&world.aws.settings.state_machine);
        let started = list.send().await.unwrap().executions;
        for execution in &started[..started.len().saturating_sub(done)] {
            let describe = sfn.describe_execution();
            let input = describe.execution_arn(&execution.execution_arn).send();
            let input = input.await.unwrap().input.unwrap();
            let input: Value = serde_json::from_str(&input).unwrap();
            let (run, job) = (
                input["run"].as_str().unwrap(),
                input["job"].as_str().unwrap(),
            );
            world.work(run, job).await;
            world.schedule(run).await;
            done += 1;
        }
        // The queue would have it look at a new run.
        world.wake().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_goes_there_and_back() {
    let world = world("cli").await;
    let project = world.folder.join("project");
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let example = repository.join("examples/ecad/.pipe");
    fs::create_dir_all(project.join(".pipe/src")).unwrap();
    for file in ["Cargo.toml", "Cargo.lock"] {
        let text = fs::read_to_string(example.join(file)).unwrap();
        let api = repository.join("crates/pipeline-api");
        let text = text
            .replace("ecad-pipelines", "there-and-back")
            .replace("../../../crates/pipeline-api", api.to_str().unwrap());
        fs::write(project.join(".pipe").join(file), text).unwrap();
    }
    fs::write(project.join(".pipe/src/main.rs"), PIPELINE).unwrap();
    fs::write(project.join(".gitignore"), "ignored\n").unwrap();
    fs::write(project.join("ignored"), "").unwrap();
    git(&project, &["init", "--quiet", "--initial-branch=main"]);
    git(&project, &["add", "."]);
    git(&project, &["commit", "--quiet", "--message=one"]);
    let address = "https://me:secret@example.com/a/b.git";
    git(&project, &["remote", "add", "origin", address]);
    // Work that isn't committed goes too, as it does in a local run.
    fs::write(project.join("new.txt"), "not committed\n").unwrap();

    let outputs = world.folder.join("outputs");
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pipelines");
    let mut pipe = Command::new(env!("CARGO_BIN_EXE_pipe"));
    pipe.args([
        "run",
        "--aws",
        &world.url,
        "--param",
        "who=you",
        "--no-cache",
        "--priority",
        "high",
        // And so not the Mac's, which would be refused.
        "--jobs",
        "after",
        "--outputs",
    ])
    .arg(&outputs)
    .current_dir(&project)
    .env("CARGO_TARGET_DIR", target)
    .env("PIPE_STATE", world.folder.join("state"))
    .env("AWS_ACCESS_KEY_ID", "test")
    .env("AWS_SECRET_ACCESS_KEY", "test")
    .env_remove("AWS_SESSION_TOKEN")
    .env_remove("AWS_PROFILE");
    let ran = tokio::task::spawn_blocking(move || pipe.output().unwrap());
    let limit = Duration::from_secs(100);
    let jobs = tokio::time::timeout(limit, run_jobs(&world)).await;
    let ran = ran.await.unwrap();
    let out = String::from_utf8(ran.stdout).unwrap();
    let error = String::from_utf8(ran.stderr).unwrap();
    assert!(jobs.is_ok(), "{out}\n{error}");
    assert!(!ran.status.success());

    let lines: Vec<&str> = out.lines().collect();
    let has = |line: &str| assert!(lines.contains(&line), "no '{line}' in:\n{out}\n{error}");
    assert!(lines[0].ends_with("with uncommitted changes"), "{out}");
    let run = lines.iter().find_map(|l| l.strip_prefix("run ")).unwrap();
    let path = serde_json::json!({ "run": run });
    let run = world.api("GET /runs/{run}", path, Value::Null).await;
    assert_eq!(run["project"], "example.com/a/b");
    assert_eq!(run["uncommitted"], true);
    assert_eq!(run["priority"], "high");
    has("make  | not committed");
    has("make  | .gitignore");
    assert!(
        !out.contains("| ignored") && !out.contains("| .git\n"),
        "{out}"
    );
    has("take  | for you");
    has("make  | succeeded (m8g.large, spot)");
    has("take  | failed: 'look' exited with 4 (m8g.large, spot)");
    has("after | skipped: take didn't succeed");
    has("test failed");
    // Once while it goes, and once at the end.
    assert_eq!(out.matches("== say").count(), 1);
    let page = fs::read_to_string(outputs.join("make/page/out/page"));
    assert_eq!(page.unwrap(), "for you\n");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_can_be_stopped_from_anywhere() {
    let world = world("cancel").await;
    let pipeline = stand_in::pipeline(|p| {
        use pipeline_api::*;
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.run("a", "true");
    });
    // So that its job doesn't start, as nothing here would end it.
    world.api("POST /pause", json!({}), json!({})).await;
    let run = world.submit(pipeline, &[]).await;
    let cancel = |run: &str| {
        let mut pipe = Command::new(env!("CARGO_BIN_EXE_pipe"));
        pipe.args(["cancel", run, "--aws", &world.url])
            .current_dir(&world.folder)
            .env("AWS_ACCESS_KEY_ID", "test")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .env_remove("AWS_SESSION_TOKEN")
            .env_remove("AWS_PROFILE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        pipe.spawn().unwrap()
    };
    let mut asked = cancel(&run);
    let limit = Instant::now() + Duration::from_secs(60);
    while asked.try_wait().unwrap().is_none() {
        if Instant::now() > limit {
            asked.kill().unwrap();
        }
        world.wake().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ran = asked.wait_with_output().unwrap();
    let out = String::from_utf8(ran.stdout).unwrap();
    assert!(ran.status.success(), "{out}");
    assert!(out.contains("job | cancelled: stopped by "), "{out}");
    assert!(out.ends_with("\ntest cancelled\n"), "{out}");

    let ran = cancel("../pause").wait_with_output().unwrap();
    assert!(!ran.status.success());
    let error = String::from_utf8(ran.stderr).unwrap();
    assert!(error.contains("isn't a run"), "{error}");
}
