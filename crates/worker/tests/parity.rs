//! The same pipelines, run here and on AWS, have to come to the same: how each
//! job and the run ended and why, what jobs printed, and their outputs.
//!
//! On AWS means the control plane's and worker's own code, with a stand-in
//! for AWS itself. See `control-plane/tests/lifecycle.rs`.
//!
//! Left out are the differences that `docs/capability-matrix.md` lists.

#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
mod world;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use executor_local::sources::{Checkout, take};
use executor_local::{Event, Host, Outcome, Settings, Stop, archive, output_path};
use pipeline_api::*;
use pipeline_ir::{Id, Os};
use serde_json::{Value, json};
use world::{World, world};

/// What a run came to.
#[derive(Debug, PartialEq)]
struct Came {
    status: String,
    jobs: BTreeMap<String, Ended>,
}

#[derive(Debug, Default, PartialEq)]
struct Ended {
    status: String,
    /// Nothing for a cancelled job, as only AWS knows who did it.
    why: String,
    printed: Vec<String>,
    /// Every file in every output.
    files: BTreeMap<String, String>,
}

/// Whether jobs are to be cancelled once one prints this.
const CANCEL: &str = "cancel now";

/// What a job said, whichever folder it ran in: they are named differently,
/// and on AWS each attempt has its own.
fn anywhere(text: &str, state: &Path) -> String {
    let state = state.to_str().unwrap();
    let mut parts = text.split(state);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let at = part.find("/jobs/").expect("only a job's folder is shown");
        out += "<state>";
        out += &part[at..];
    }
    out
}

/// The lines that the job's own commands printed. The two say different
/// things about inputs and retries.
fn own(lines: impl IntoIterator<Item = String>, state: &Path) -> Vec<String> {
    let lines = lines.into_iter();
    let lines = lines.map(|l| anywhere(l.trim_end(), state));
    let own = lines.filter(|l| !l.starts_with("== ") && !l.contains("; trying again in "));
    own.collect()
}

/// Everything at a path: what it is, and what's in it.
fn files(at: &Path, name: &str, found: &mut BTreeMap<String, String>) {
    let meta = fs::symlink_metadata(at).unwrap();
    let what = if meta.is_symlink() {
        format!("link to {}", fs::read_link(at).unwrap().display())
    } else if meta.is_dir() {
        for entry in fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let inside = format!("{name}/{}", entry.file_name().to_str().unwrap());
            files(&entry.path(), &inside, found);
        }
        "folder".into()
    } else {
        let runs = meta.permissions().mode() & 0o100 != 0;
        let text = fs::read_to_string(at).unwrap();
        format!("file, {}: {text}", if runs { "runs" } else { "plain" })
    };
    found.insert(name.into(), what);
}

fn git(folder: &Path, arguments: &[&str]) {
    let ran = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(arguments)
        .current_dir(folder)
        .status();
    assert!(ran.unwrap().success());
}

/// With a file that is committed, one that isn't, and one that Git ignores.
fn project(folder: &Path) {
    fs::create_dir_all(folder.join("src")).unwrap();
    git(folder, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(folder.join("src/committed"), "one\n").unwrap();
    fs::write(folder.join(".gitignore"), "ignored\n").unwrap();
    git(folder, &["add", "--all"]);
    git(folder, &["commit", "--quiet", "--message=x"]);
    fs::write(folder.join("src/new"), "two\n").unwrap();
    fs::write(folder.join("ignored"), "").unwrap();
}

fn here(pipeline: &Value, project: &Path, state: &Path) -> Came {
    let pipeline = pipeline_ir::parse(&pipeline.to_string()).unwrap();
    fs::create_dir_all(state).unwrap();
    let settings = Settings {
        project: project.into(),
        state: state.into(),
        host: Host {
            os: Os::Linux,
            arch: Arch::Aarch64,
            cpus: 64,
            memory_bytes: 999 << 30,
            disk_bytes: 999 << 30,
        },
        sources: BTreeMap::new(),
        parameters: BTreeMap::new(),
        secrets: BTreeMap::new(),
        jobs: Vec::new(),
        // They always run on AWS.
        external_effects: true,
        use_caches: true,
    };
    let stop = Stop::default();
    let printed: Arc<Mutex<BTreeMap<Id, Vec<String>>>> = Arc::default();
    let (asked, lines) = (stop.clone(), printed.clone());
    let listen = move |event: Event| {
        if let Event::Line { job, line } = event {
            let mut lines = lines.lock().unwrap();
            lines.entry(job.clone()).or_default().push(line.into());
            if line == CANCEL {
                asked.ask();
            }
        }
    };
    let report = executor_local::run(pipeline.clone(), settings, &stop, listen).unwrap();
    let mut printed = printed.lock().unwrap();
    let jobs = report.jobs.iter().map(|(id, finished)| {
        let (status, why) = match &finished.outcome {
            Outcome::Succeeded => ("succeeded", String::new()),
            Outcome::Failed(why) => ("failed", anywhere(why, state)),
            Outcome::Skipped(why) => ("skipped", why.clone()),
            Outcome::Cancelled => ("cancelled", String::new()),
            Outcome::LeftOut(why) => panic!("{id} was left out: {why}"),
        };
        let mut found = BTreeMap::new();
        if status == "succeeded" {
            let job = &pipeline.jobs[id];
            for output in job.outputs.keys() {
                let path = output_path(&finished.folder, job, output);
                files(&path, output.as_str(), &mut found);
            }
        }
        let ended = Ended {
            status: status.into(),
            why,
            printed: own(printed.remove(id).unwrap_or_default(), state),
            files: found,
        };
        (id.to_string(), ended)
    });
    let jobs = jobs.collect();
    let status = match (report.cancelled(), report.failed()) {
        (true, _) => "cancelled",
        (_, true) => "failed",
        _ => "succeeded",
    };
    Came {
        status: status.into(),
        jobs,
    }
}

/// Sends a run as `pipe run --aws` does.
async fn send(world: &World, pipeline: &Value, project: &Path, key: &str) -> String {
    let checkout = Checkout::open(project).unwrap();
    let (copy, file) = (world.folder.join("sent"), world.folder.join("sent.tar.gz"));
    let _ = fs::remove_dir_all(&copy);
    let source = pipeline_ir::Source::Triggering { keep_git: false };
    take(&source, Some(&checkout), &copy).unwrap();
    archive::pack_contents(&copy, &file).unwrap();
    let hash = archive::hash(&file).unwrap();
    let link = world.api("POST /sources", json!({}), json!({ "sha256": hash }));
    let link = link.await;
    tokio::task::spawn_blocking(move || links::upload(&link, &file).unwrap())
        .await
        .unwrap();
    let submission = json!({
        "idempotency_key": key,
        "pipeline": pipeline,
        "commit": checkout.commit,
        "branch": checkout.branch,
        "project": checkout.project,
        "uncommitted": checkout.changed,
        "source": hash,
    });
    let answer = world.api("POST /runs", json!({}), submission).await;
    answer["run"].as_str().unwrap().into()
}

/// Does what Step Functions would for one job, until it's over.
async fn see_through(world: &World, run: &str, job: &str) {
    let mut tries = json!({ "attempt": 1, "lost": 0, "failed": 0 });
    loop {
        let (_, next) = world.attempt(run, job, &tries).await;
        if next["again"] != true {
            return;
        }
        tries = next["tries"].clone();
    }
}

/// Stops a run once a job has printed the word for it.
async fn cancel_when_asked(world: &World, run: &str, job: &str) {
    let limit = Instant::now() + Duration::from_secs(30);
    while !world.log(run, job).await.iter().any(|l| l == CANCEL) {
        assert!(Instant::now() < limit, "{job} never printed '{CANCEL}'");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let route = "POST /runs/{run}/cancel";
    world.api(route, json!({ "run": run }), json!({})).await;
    world.wake().await;
}

async fn on_aws(world: &World, pipeline: &Value, project: &Path, key: &str, cancels: bool) -> Came {
    let run = &send(world, pipeline, project, key).await;
    world.wake().await;
    let found = loop {
        world.schedule(run).await;
        let path = json!({ "run": run });
        let found = world.api("GET /runs/{run}", path, json!({})).await;
        if found["status"] != "active" {
            break found;
        }
        let jobs = found["jobs"].as_object().unwrap().iter();
        let ready = jobs.filter(|(_, job)| job["status"] == "dispatched");
        let ready: Vec<&String> = ready.map(|(id, _)| id).collect();
        assert!(!ready.is_empty(), "it is stuck: {found}");
        for job in ready {
            let through = see_through(world, run, job);
            match cancels {
                true => drop(tokio::join!(through, cancel_when_asked(world, run, job))),
                false => through.await,
            }
        }
    };
    let mut jobs = BTreeMap::new();
    for (id, job) in found["jobs"].as_object().unwrap() {
        let text = |name: &str| job[name].as_str().unwrap_or_default().to_string();
        let mut ended = Ended {
            status: text("status"),
            why: anywhere(&text("reason"), &world.folder.join(run)),
            printed: own(world.log(run, id).await, &world.folder.join(run)),
            files: BTreeMap::new(),
        };
        if ended.status == "cancelled" {
            ended.why.clear();
        }
        let outputs = pipeline["jobs"][id]["outputs"].as_object().unwrap();
        for output in outputs.keys().filter(|_| ended.status == "succeeded") {
            let path = json!({ "run": run, "job": id, "output": output });
            let route = "GET /runs/{run}/jobs/{job}/outputs/{output}";
            let link = world.api(route, path, json!({})).await;
            let to = world.folder.join("brought").join(id).join(output);
            let file = world.folder.join("brought.tar.gz");
            let folder = to.clone();
            tokio::task::spawn_blocking(move || {
                links::download(&link, &file).unwrap();
                archive::unpack(&file, &folder, false).unwrap();
            })
            .await
            .unwrap();
            // It keeps its own name in there.
            let only = fs::read_dir(&to).unwrap().next().unwrap().unwrap();
            files(&only.path(), output, &mut ended.files);
        }
        jobs.insert(id.clone(), ended);
    }
    let status = found["status"].as_str().unwrap().into();
    Came { status, jobs }
}

/// Runs a pipeline in both places. Gives what it came to, if that is the same.
async fn both(name: &str, define: impl FnOnce(&Pipeline)) -> Came {
    let pipeline = stand_in::pipeline(|p| {
        p.on_request();
        define(p);
    });
    let world = world(&format!("parity-{name}")).await;
    let folder = world.folder.join("project");
    project(&folder);
    let (given, from, state) = (pipeline.clone(), folder.clone(), world.folder.join("here"));
    let here = tokio::task::spawn_blocking(move || here(&given, &from, &state));
    let here = here.await.unwrap();
    let cancels = here.status == "cancelled";
    let there = on_aws(&world, &pipeline, &folder, "one", cancels).await;
    assert_eq!(here, there, "here is on the left, and AWS on the right");
    here
}

/// Runs a job with caches again and again, changing the project in between.
/// Gives what it printed each time, if that is the same in both places.
async fn again(name: &str, changes: &[fn(&Path)], define: impl FnOnce(&Pipeline)) -> Vec<String> {
    let pipeline = stand_in::pipeline(|p| {
        p.on_request();
        define(p);
    });
    let world = world(&format!("parity-{name}")).await;
    let folder = world.folder.join("project");
    project(&folder);
    let address = "git@example.com:a/b.git";
    git(&folder, &["remote", "add", "origin", address]);
    let mut printed = Vec::new();
    for (n, change) in changes.iter().enumerate() {
        change(&folder);
        git(&folder, &["add", "--all"]);
        git(
            &folder,
            &["commit", "--quiet", "--message=x", "--allow-empty"],
        );
        // What is made in the same second as its sources is made again.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let (given, from, state) = (pipeline.clone(), folder.clone(), world.folder.join("here"));
        let here = tokio::task::spawn_blocking(move || here(&given, &from, &state));
        let here = here.await.unwrap();
        let there = on_aws(&world, &pipeline, &folder, &n.to_string(), false).await;
        assert_eq!(
            here, there,
            "time {n}: here is on the left, and AWS on the right"
        );
        assert_eq!(here.status, "succeeded");
        let lines = here.jobs.values().flat_map(|job| job.printed.clone());
        printed.push(lines.collect::<Vec<_>>().join(" "));
    }
    printed
}

impl Came {
    /// The run's status, then each job's.
    fn statuses(&self) -> String {
        let jobs = self.jobs.iter().map(|(id, j)| format!("{id}={}", j.status));
        let jobs: Vec<String> = jobs.collect();
        format!("{}: {}", self.status, jobs.join(" "))
    }
}

fn job(p: &Pipeline, name: &str, script: &str) -> Job {
    let job = p.job(name, Machine::any());
    job.run("a", script);
    job
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn failures_spread() {
    let came = both("failures", |p| {
        let good = job(p, "good", "echo fine");
        let bad = job(p, "bad", "echo oh dear; exit 3");
        job(p, "after-good", "true").needs(&good);
        let after_bad = job(p, "after-bad", "true");
        after_bad.needs(&bad);
        job(p, "after-both", "true").needs(&good).needs(&bad);
        job(p, "alarm", "echo ring").needs(&after_bad).on_failure();
        job(p, "no-alarm", "true").needs(&good).on_failure();
        job(p, "tidy", "echo swept").needs(&after_bad).always();
    });
    assert_eq!(
        came.await.statuses(),
        "failed: after-bad=skipped after-both=skipped after-good=succeeded alarm=succeeded \
         bad=failed good=succeeded no-alarm=skipped tidy=succeeded"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn an_allowed_failure_counts_as_success() {
    let came = both("allowed", |p| {
        let may = job(p, "may", "exit 1");
        may.allow_failure();
        job(p, "after", "true").needs(&may);
        job(p, "alarm", "true").needs(&may).on_failure();
    });
    let expect = "succeeded: after=succeeded alarm=skipped may=failed";
    assert_eq!(came.await.statuses(), expect);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn conditions_see_the_same() {
    let came = both("conditions", |p| {
        let word = p.text_parameter("word", "").default("yes");
        job(p, "main", "true").when(branch().equals("main"));
        job(p, "other", "true").when(branch().equals("other"));
        let asked = job(p, "asked", "true");
        asked.when(
            event()
                .equals(pipeline_api::Event::Request)
                .and(word.equals("yes")),
        );
        let not = job(p, "not", "true");
        not.when(word.equals("no"));
        job(p, "after-not", "true").needs(&not);
        job(p, "publish", "true").external_effects();
    });
    assert_eq!(
        came.await.statuses(),
        "succeeded: after-not=skipped asked=succeeded main=succeeded not=skipped \
         other=skipped publish=succeeded"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn files_arrive_the_same() {
    let came = both("files", |p| {
        let code = p.source("code");
        let make = p.job("make", Machine::any());
        make.input(&code, "code");
        make.run(
            "a",
            "cd code; find . | sort; cat src/*; mkdir -p ../out/in ../out/empty; cd ../out
echo x > 'in/a file'; echo y > runs; chmod 755 runs; ln -s in/a* link; ln -s nowhere lost",
        );
        make.run("b", "echo é > page");
        let out = make.directory("out", "out");
        let page = make.file("page", "page");
        let take = p.job("take", Machine::any());
        take.input(&code, "code");
        take.input(&out, "code/made").input(&page, "in/other-name");
        take.run("a", "find . | sort; cat code/made/link in/other-name");
        take.run(
            "b",
            "echo changed > code/made/runs; echo new > code/made/new",
        );
        take.directory("all", "code/made");
        // What wasn't declared isn't there.
        job(p, "apart", "ls -A; exit 0").needs(&make);
    });
    let came = came.await;
    let expect = "succeeded: apart=succeeded make=succeeded take=succeeded";
    assert_eq!(came.statuses(), expect);
    assert!(came.jobs["apart"].printed.is_empty());
    assert!(!came.jobs["make"].printed.contains(&"./ignored".into()));
    assert_eq!(came.jobs["make"].files["out/link"], "link to in/a file");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn commands_find_the_same_around_them() {
    let came = both("surroundings", |p| {
        let word = p.text_parameter("word", "").default("a 'quoted' $word");
        let number = p.integer_parameter("number", "").default(-3);
        let yes = p.boolean_parameter("yes", "").default(true);
        let show = p.job("show", Machine::any());
        show.run("names", "env | cut -d= -f1 | sort; ls -A ~ \"$TMPDIR\"");
        show.run(
            "values",
            sh("echo \"$A|$B|$C|$D|$E|$F|$G\"")
                .env("A", &word)
                .env("B", &number)
                .env("C", &yes)
                .env("D", Context::Commit)
                .env("E", Context::Branch)
                .env("F", Context::JobId)
                .env("G", Context::Attempt),
        );
        show.run("exec", program(["printf", "%s\n", "$HOME", "a  b", ""]));
        show.run("makes", "mkdir deep; touch deep/here");
        show.run("inside", sh("ls").working_directory("deep"));
    });
    let came = came.await;
    let printed = &came.jobs["show"].printed;
    let values = printed.iter().find(|l| l.contains('|')).unwrap();
    assert!(values.starts_with("a 'quoted' $word|-3|true|"), "{values}");
    assert!(values.ends_with("|main|show|1"), "{values}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_jobs_commands_fail_the_same() {
    let came = both("commands", |p| {
        let steps = job(p, "steps", "echo one; exit 5");
        steps.run("b", "echo not this");
        steps.run("c", sh("echo mend; exit 6").on_failure());
        steps.run("d", sh("echo last").always());
        job(p, "pipe", "false | true; echo not this");
        job(
            p,
            "unset",
            "echo $NOTHING_LIKE_THIS 2>/dev/null; echo not this",
        )
        .allow_failure();
        job(p, "signal", "kill -9 $$");
        let nowhere = p.job("nowhere", Machine::any());
        nowhere.run("a", sh("true").working_directory("not/there"));
        let missing = p.job("missing", Machine::any());
        missing.run("a", program(["no-such-program-anywhere"]));
        job(p, "leaves", "(sleep 1; echo not this) & echo done");
    });
    let came = came.await;
    assert_eq!(came.jobs["steps"].why, "'a' exited with 5");
    assert_eq!(came.jobs["steps"].printed, ["one", "mend", "last"]);
    assert_eq!(came.jobs["leaves"].printed, ["done"]);
    assert_eq!(
        came.statuses(),
        "failed: leaves=succeeded missing=failed nowhere=failed pipe=failed signal=failed \
         steps=failed unset=failed"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn time_runs_out_the_same() {
    let came = both("time", |p| {
        let slow = job(p, "slow", "echo began; sleep 20");
        slow.timeout(seconds(1)).cancel_grace(seconds(1));
        slow.run("b", sh("echo not this").always());
        job(p, "alarm", "true").needs(&slow).on_failure();
    });
    let came = came.await;
    assert_eq!(came.statuses(), "failed: alarm=succeeded slow=failed");
    assert_eq!(came.jobs["slow"].printed, ["began"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn retries_are_the_same() {
    let came = both("retries", |p| {
        let again = |name: &str, script: &str, times: u64| {
            let job = p.job(name, Machine::any());
            job.run("a", sh(script).env("N", Context::Attempt));
            job.retry_failure(times).retry_after(seconds(0));
            job
        };
        // Each starts afresh.
        again("second", "echo try $N; ls; touch left; [ $N = 2 ]", 3);
        again("never", "echo try $N; exit $N", 2);
        again("slow", "echo try $N; sleep 20", 1)
            .timeout(seconds(1))
            .cancel_grace(seconds(1));
        // Except for what it saved.
        let saves = "ls; mkdir -p at; echo $N >> at/tries; touch left; echo $(cat at/tries)";
        again("saves", &format!("{saves}; [ $N = 3 ]"), 2).checkpoint("at", seconds(60));
        // Trying again would make no difference to these.
        again("no-output", "echo try $N", 2).file("page", "page");
        again("wrong-output", "echo try $N; mkdir page", 2).file("page", "page");
    });
    let came = came.await;
    assert_eq!(came.jobs["second"].printed, ["try 1", "try 2"]);
    assert_eq!(came.jobs["never"].why, "'a' exited with 3");
    assert_eq!(came.jobs["slow"].printed, ["try 1", "try 2"]);
    let saved = ["1", "at", "1 2", "at", "1 2 3"];
    assert_eq!(came.jobs["saves"].printed, saved);
    assert_eq!(came.jobs["no-output"].printed, ["try 1"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn caches_save_the_same_work() {
    let changes: [fn(&Path); 5] = [
        |at| {
            fs::write(at.join("a.txt"), "1").unwrap();
            fs::write(at.join("b.txt"), "1").unwrap();
            let rule = "built/%: %.txt\n\t@cp $< $@; echo $* $$(cat $@)\n";
            fs::write(at.join("Makefile"), format!("all: built/a built/b\n{rule}")).unwrap();
        },
        |_| {},
        |at| fs::write(at.join("a.txt"), "2").unwrap(),
        |at| fs::write(at.join("a.txt"), "1").unwrap(),
        |at| fs::write(at.join("src/new"), "nothing to do with it").unwrap(),
    ];
    let printed = again("caches", &changes, |p| {
        let make = p.job("make", Machine::any());
        make.input(&p.source("code"), "code");
        let cache = DependencyCache::new().path("code/built");
        make.cache("built", cache.key_file("code/.gitignore"));
        make.run(
            "a",
            "cd code; mkdir -p built; make | grep -v 'Nothing' || true",
        );
    });
    assert_eq!(printed.await, ["a 1 b 1", "", "a 2", "a 1", ""]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn cancelling_is_the_same() {
    let came = both("cancelling", |p| {
        let script = format!(
            "trap 'echo tidied; exit 0' TERM; echo '{CANCEL}'; sleep 30 & wait; echo not this"
        );
        let long = job(p, "long", &script);
        long.run("b", sh("echo not this").always());
        long.retry_failure(2).cancel_grace(seconds(5));
        job(p, "after", "true").needs(&long);
        job(p, "tidy", "true").needs(&long).always();
        job(p, "alarm", "true").needs(&long).on_failure();
    });
    let came = came.await;
    assert_eq!(
        came.statuses(),
        "cancelled: after=cancelled alarm=cancelled long=cancelled tidy=cancelled"
    );
    assert_eq!(came.jobs["long"].printed, [CANCEL, "tidied"]);
}
