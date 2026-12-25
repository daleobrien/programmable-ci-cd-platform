//! The pipe command, on real pipeline crates.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Ran {
    ok: bool,
    out: String,
    err: String,
}

fn pipe(project: &Path, args: &[&str]) -> Ran {
    let ran = Command::new(env!("CARGO_BIN_EXE_pipe"))
        .args(args)
        .current_dir(project)
        // Shared, so that only the first crate builds the dependencies.
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("pipelines"),
        )
        .env("UNDECLARED", "seen")
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    Ran {
        ok: ran.status.success(),
        out: text(ran.stdout),
        err: text(ran.stderr),
    }
}

/// A project whose pipeline crate has this for its program.
fn project(name: &str, main: &str) -> PathBuf {
    let example = repository().join("examples/ecad/.pipe");
    let project = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let folder = project.join(".pipe");
    fs::create_dir_all(folder.join("src")).unwrap();
    let api = repository().join("crates/pipeline-api");
    let copy = |file: &str| {
        let text = fs::read_to_string(example.join(file)).unwrap();
        let text = text
            .replace("ecad-pipelines", name)
            .replace("../../../crates/pipeline-api", api.to_str().unwrap());
        fs::write(folder.join(file), text).unwrap();
    };
    copy("Cargo.toml");
    copy("Cargo.lock");
    fs::write(folder.join("src/main.rs"), main).unwrap();
    project
}

#[test]
fn ecads_pipelines_come_to_the_ir_written_by_hand() {
    let ecad = repository().join("examples/ecad");
    for name in ["ecad-ci", "ecad-publish-web", "ecad-routing-eval"] {
        let ran = pipe(&ecad, &["ir", name, "--locked"]);
        assert!(ran.ok, "{}", ran.err);
        let by_hand = repository().join(format!("crates/pipeline-ir/tests/valid/{name}.json"));
        let by_hand = pipeline_ir::parse(&fs::read_to_string(by_hand).unwrap()).unwrap();
        assert_eq!(pipeline_ir::parse(&ran.out).unwrap(), by_hand, "{name}");
    }
}

#[test]
fn check_prints_each_digest_and_works_from_below_the_project() {
    let ran = pipe(&repository().join("examples/ecad/.pipe/src"), &["check"]);
    assert!(ran.ok, "{}", ran.err);
    let digest = include_str!("../../pipeline-ir/tests/ecad-publish-web.digest");
    let line = format!("ecad-publish-web   3 jobs  {digest}");
    assert!(ran.out.contains(&line), "{}", ran.out);
    assert_eq!(ran.out.lines().count(), 3);
}

#[test]
fn graphs_show_order_and_files() {
    let ecad = repository().join("examples/ecad");
    let text = pipe(&ecad, &["graph", "ecad-publish-web"]).out;
    assert_eq!(
        text,
        "\
ecad-publish-web  (on request)
  core-x86  Linux x86_64, 4 CPUs, 8 GiB
  web       Linux x86_64, 4 CPUs, 8 GiB
  publish   Linux, 2 CPUs, 4 GiB
              after core-x86
              after web, taking page
              has a condition
              has external effects
              On-Demand
"
    );
    let mermaid = pipe(&ecad, &["graph", "ecad-publish-web", "--format=mermaid"]).out;
    assert!(
        mermaid.ends_with("  j0 -.-> j2\n  j1 -->|\"page\"| j2\n"),
        "{mermaid}"
    );
}

#[test]
fn a_pipeline_is_chosen_by_name() {
    let ecad = repository().join("examples/ecad");
    let names = "ecad-ci, ecad-publish-web, ecad-routing-eval";
    let ran = pipe(&ecad, &["ir"]);
    assert!(!ran.ok && ran.err.contains(&format!("say which pipeline: {names}")));
    let ran = pipe(&ecad, &["ir", "ecad"]);
    assert!(
        !ran.ok
            && ran
                .err
                .contains(&format!("no pipeline 'ecad'; there are: {names}"))
    );
}

#[test]
fn every_mistake_is_reported_with_its_line() {
    let project = project(
        "mistakes",
        r#"use pipeline_api::*;
fn main() -> std::process::ExitCode {
    Pipelines::new().add("one", |p| {
        p.on_request();
        p.job("Bad", Machine::any()).run("a", "true");
        p.job("empty", Machine::any());
    }).add("two", |p| {
        p.job("fine", Machine::any()).run("a", "true");
    }).write()
}
"#,
    );
    let ran = pipe(&project, &["check"]);
    assert!(!ran.ok && ran.out.is_empty());
    assert_eq!(
        ran.err.trim_end(),
        "\
error: one: jobs: \"Bad\" is not a name: 1 to 63 of a-z, 0-9, '-' and '_', starting with a letter
  --> .pipe/src/main.rs:5:11
error: one: jobs.empty: at least one action is needed
  --> .pipe/src/main.rs:6:11
error: two: triggers: at least one is needed
  --> .pipe/src/main.rs:7:8"
    );
}

#[test]
fn describing_a_pipeline_must_give_the_same_twice() {
    let project = project(
        "clock",
        r#"use pipeline_api::*;
fn main() -> std::process::ExitCode {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    Pipelines::new().add("clock", |p| {
        p.on_request();
        p.job("job", Machine::any()).run("a", &format!("echo {}", now.as_nanos()));
    }).write()
}
"#,
    );
    let ran = pipe(&project, &["check"]);
    assert!(!ran.ok);
    let expect = "first difference: clock.jobs.job.actions[0].command.script";
    assert!(ran.err.contains(expect), "{}", ran.err);
}

/// The environment is empty, and printing doesn't spoil the output.
#[test]
fn a_pipeline_crate_is_kept_apart_from_its_surroundings() {
    let project = project(
        "surroundings",
        r#"use pipeline_api::*;
fn main() -> std::process::ExitCode {
    println!("a note");
    let seen = std::env::var("UNDECLARED").unwrap_or("nothing".into());
    Pipelines::new().add("only", |p| {
        p.on_request();
        p.job("job", Machine::any()).description(&seen).run("a", "true");
    }).write()
}
"#,
    );
    let ran = pipe(&project, &["ir"]);
    assert!(ran.ok && ran.err.contains("a note"), "{}", ran.err);
    let ir = pipeline_ir::parse(&ran.out).unwrap();
    assert_eq!(ir.jobs.values().next().unwrap().description, "nothing");
}

#[test]
fn a_broken_pipeline_crate_is_an_error() {
    for (name, main, expect) in [
        ("uncompilable", "fn main() { nonsense }", "didn't build"),
        ("panics", "fn main() { panic!(\"oh no\") }", "oh no"),
        ("silent", "fn main() {}", "wrote nothing"),
        (
            "nothing",
            "fn main() { pipeline_api::Pipelines::new().write(); }",
            "describes no pipelines",
        ),
    ] {
        let ran = pipe(&project(name, main), &["check"]);
        assert!(!ran.ok && ran.out.is_empty(), "{name}");
        assert!(ran.err.contains(expect), "{name}: {}", ran.err);
    }
}

#[test]
fn a_folder_without_pipelines_says_so() {
    let ran = pipe(&std::env::temp_dir(), &["check"]);
    assert!(!ran.ok && ran.err.contains("no .pipe/Cargo.toml in "));
    let ran = pipe(&repository(), &["check", "-C", "docs"]);
    assert!(!ran.ok && ran.err.contains("docs has no .pipe/Cargo.toml"));
}
