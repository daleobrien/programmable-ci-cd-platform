//! `pipe run --aws`, when a job's log comes later than its result.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tiny_http::{Response, Server};

const PIPELINE: &str = r#"
use pipeline_api::*;
fn main() -> std::process::ExitCode {
    Pipelines::new().add("test", |p| {
        p.on_request();
        for name in ["late", "silent", "skipped"] {
            p.job(name, Machine::linux(Arch::Any)).run("a", "true");
        }
    }).write()
}
"#;

/// What the platform says, this long after it was first asked about the run.
/// The jobs are over after a second, but their logs take longer to show it.
fn answer(path: &str, since: Duration) -> Value {
    let over = since >= Duration::from_secs(1);
    let job = |started: bool, end: &str| {
        json!({
            "status": if over { end } else { "running" },
            "started": started.then_some("2026-12-25T09:21:04Z"),
        })
    };
    let lines = |lines: &[&str], next: &str| {
        let lines: Vec<Value> = lines.iter().map(|l| json!({ "text": l })).collect();
        json!({ "lines": lines, "next": next })
    };
    let (path, after) = path.split_once("?after=").unwrap_or((path, ""));
    match (path, after) {
        ("/runs", _) => json!({ "run": "r" }),
        ("/runs/r", _) => json!({
            "status": if over { "succeeded" } else { "active" },
            "jobs": {
                "late": job(true, "succeeded"),
                "silent": job(true, "succeeded"),
                "skipped": job(false, "skipped"),
            },
        }),
        ("/runs/r/jobs/silent/logs", _) => json!({ "lines": [], "next": null }),
        ("/runs/r/jobs/late/logs", "") if since >= Duration::from_secs(3) => {
            lines(&["one", "two"], "two")
        }
        // Whoever goes on from here has missed what comes before it.
        ("/runs/r/jobs/late/logs", "" | "lost") => lines(&[], "lost"),
        ("/runs/r/jobs/late/logs", "two") if since >= Duration::from_secs(5) => {
            lines(&["three"], "three")
        }
        ("/runs/r/jobs/late/logs", place) => lines(&[], place),
        _ => panic!("asked for {path}"),
    }
}

fn platform() -> String {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    thread::spawn(move || {
        let mut first = None;
        for request in server.incoming_requests() {
            let path = request.url().to_string();
            let since = match path.as_str() {
                "/runs" => Duration::ZERO,
                _ => first.get_or_insert_with(Instant::now).elapsed(),
            };
            let answer = answer(&path, since).to_string();
            let _ = request.respond(Response::from_string(answer));
        }
    });
    url
}

#[test]
fn a_log_that_comes_late_is_shown_whole_and_once() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("late-logs");
    let _ = fs::remove_dir_all(&folder);
    let project = folder.join("project");
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let example = repository.join("examples/ecad/.pipe");
    fs::create_dir_all(project.join(".pipe/src")).unwrap();
    for file in ["Cargo.toml", "Cargo.lock"] {
        let text = fs::read_to_string(example.join(file)).unwrap();
        let api = repository.join("crates/pipeline-api");
        let text = text
            .replace("ecad-pipelines", "late-logs")
            .replace("../../../crates/pipeline-api", api.to_str().unwrap());
        fs::write(project.join(".pipe").join(file), text).unwrap();
    }
    fs::write(project.join(".pipe/src/main.rs"), PIPELINE).unwrap();
    for arguments in [
        &["init", "--quiet", "--initial-branch=main"][..],
        &["add", "."],
        &["commit", "--quiet", "--message=one"],
    ] {
        let mut git = Command::new("git");
        git.current_dir(&project)
            .args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        assert!(git.args(arguments).status().unwrap().success());
    }

    // In place of the real command, which may not be here.
    let programs = folder.join("bin");
    fs::create_dir_all(&programs).unwrap();
    let aws = programs.join("aws");
    let credentials = r#"{"Version": 1, "AccessKeyId": "test", "SecretAccessKey": "test"}"#;
    fs::write(&aws, format!("#!/bin/sh\necho '{credentials}'\n")).unwrap();
    fs::set_permissions(&aws, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();

    let ran = Command::new(env!("CARGO_BIN_EXE_pipe"))
        .args(["run", "--aws", &platform()])
        .current_dir(&project)
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("pipelines"),
        )
        .env("PIPE_STATE", folder.join("state"))
        .env("PATH", format!("{}:{path}", programs.display()))
        .output()
        .unwrap();
    let out = String::from_utf8(ran.stdout).unwrap();
    let error = String::from_utf8(ran.stderr).unwrap();
    assert!(ran.status.success(), "{out}\n{error}");

    let of = |job: &str| -> Vec<&str> {
        let lines = out.lines().filter_map(|line| line.split_once(" | "));
        let lines = lines.filter(|(name, _)| name.trim() == job);
        lines.map(|(_, line)| line).collect()
    };
    // How each job ended is said when its log is over, and again in the end.
    assert_eq!(
        of("late"),
        ["running", "one", "two", "three", "succeeded", "succeeded"],
        "{out}"
    );
    assert_eq!(of("silent"), ["running", "succeeded", "succeeded"], "{out}");
    assert_eq!(of("skipped"), ["running", "skipped", "skipped"], "{out}");
}
