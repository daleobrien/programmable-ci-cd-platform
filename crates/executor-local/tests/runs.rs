//! Whole runs, of small pipelines made for the purpose.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use executor_local::{Event, Host, Outcome, Report, Settings, Stop, run};
use pipeline_api::{
    Arch, Context, DependencyCache, Job, Machine, Operand, Pipeline, Pipelines, branch, seconds, sh,
};
use pipeline_ir::{Os, parse};

/// A repository, a place for its runs, and what the last one printed.
struct Bench {
    root: PathBuf,
    settings: Settings,
    printed: Arc<Mutex<Vec<String>>>,
    stop: Stop,
}

impl Bench {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pipe-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = std::env::temp_dir().join(name);
        let (project, state) = (root.join("project"), root.join("state"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let bench = Self {
            settings: Settings {
                project,
                state,
                host: Host {
                    os: Os::Macos,
                    arch: Arch::Aarch64,
                    cpus: 8,
                    memory_bytes: 64 << 30,
                    disk_bytes: 999 << 30,
                },
                sources: BTreeMap::new(),
                parameters: BTreeMap::new(),
                secrets: BTreeMap::new(),
                jobs: Vec::new(),
                external_effects: false,
                use_caches: true,
            },
            root,
            printed: Arc::default(),
            stop: Stop::default(),
        };
        bench.git(&["init", "--quiet", "--initial-branch=main"]);
        bench.write("tracked", "one");
        bench.commit();
        bench
    }

    fn git(&self, args: &[&str]) {
        let ran = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&self.settings.project)
            .status();
        assert!(ran.unwrap().success());
    }

    fn commit(&self) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message=x"]);
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.settings.project.join(name), text).unwrap();
    }

    fn try_run(&mut self, define: impl FnOnce(&Pipeline)) -> Result<Report, String> {
        let mut evaluation = Pipelines::new()
            .add("test", |p| {
                p.on_request();
                define(p);
            })
            .evaluate();
        let evaluated = evaluation.pipelines.remove(0);
        assert_eq!(evaluated.mistakes, []);
        let pipeline = parse(&evaluated.document.unwrap().to_string()).unwrap();
        self.printed.lock().unwrap().clear();
        let printed = self.printed.clone();
        let settings = Settings {
            project: self.settings.project.clone(),
            state: self.settings.state.clone(),
            host: self.settings.host.clone(),
            sources: self.settings.sources.clone(),
            parameters: self.settings.parameters.clone(),
            secrets: self.settings.secrets.clone(),
            jobs: self.settings.jobs.clone(),
            ..self.settings
        };
        run(pipeline, settings, &self.stop, move |event| {
            if let Event::Line { job, line } = event {
                printed.lock().unwrap().push(format!("{job}: {line}"));
            }
        })
    }

    fn run(&mut self, define: impl FnOnce(&Pipeline)) -> Report {
        self.try_run(define).unwrap()
    }

    fn printed(&self, line: &str) -> bool {
        self.printed.lock().unwrap().iter().any(|l| l == line)
    }

    #[track_caller]
    fn assert_printed(&self, line: &str) {
        let printed = self.printed.lock().unwrap();
        assert!(
            printed.iter().any(|l| l == line),
            "{line:?} not in {printed:#?}"
        );
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn job(p: &Pipeline, name: &str) -> Job {
    p.job(name, Machine::any().cpus(1).memory_gib(1).disk_gib(1))
}

#[track_caller]
fn outcome<'a>(report: &'a Report, job: &str) -> &'a Outcome {
    let found = report.jobs.iter().find(|(id, _)| id.as_str() == job);
    &found
        .unwrap_or_else(|| panic!("{job} isn't in the report"))
        .1
        .outcome
}

fn failed(why: &str) -> Outcome {
    Outcome::Failed(why.into())
}

fn skipped(why: &str) -> Outcome {
    Outcome::Skipped(why.into())
}

fn left_out(why: &str) -> Outcome {
    Outcome::LeftOut(why.into())
}

#[test]
fn outputs_arrive_whole() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let make = job(p, "make");
        make.run(
            "make",
            "mkdir -p out/sub; echo '#!/bin/sh\necho ran' > out/tool; chmod 755 out/tool
             ln -s ../tool out/sub/link; echo hidden > out/.hidden; echo one > page",
        );
        let (out, page) = (make.directory("out", "out"), make.file("page", "page"));
        let take = job(p, "take");
        take.input(&out, "a/b").input(&page, "page");
        take.run(
            "take",
            "a/b/sub/link; readlink a/b/sub/link; cat a/b/.hidden page",
        );
    });
    assert!(!report.failed() && !report.partial());
    for line in ["ran", "../tool", "hidden", "one"] {
        bench.assert_printed(&format!("take: {line}"));
    }
}

#[test]
fn a_job_finds_only_what_it_declares() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let code = p.source("code");
        let make = job(p, "make");
        make.input(&code, "code").run("make", "echo x > made");
        let sneaky = job(p, "sneaky");
        sneaky.needs(&make);
        sneaky.run("read", "cat made");
        let peek = job(p, "peek");
        peek.needs(&make)
            .run("read", "cat ../../make/workspace/made");
        job(p, "bare").run(
            "list",
            "ls -A; ls -A ~; echo \"${CARGO_MANIFEST_DIR-unset}\"",
        );
    });
    assert_eq!(outcome(&report, "sneaky"), &failed("'read' exited with 1"));
    assert_eq!(outcome(&report, "peek"), &failed("'read' exited with 1"));
    let printed = bench.printed.lock().unwrap();
    let bare: Vec<_> = printed.iter().filter(|l| l.starts_with("bare")).collect();
    assert_eq!(bare, ["bare: == list", "bare: unset"]);
}

#[test]
fn a_source_is_the_working_files_less_those_git_ignores() {
    let mut bench = Bench::new();
    bench.write(".gitignore", "ignored");
    bench.write("gone", "x");
    bench.commit();
    bench.write("tracked", "two");
    bench.write("new", "x");
    bench.write("ignored", "x");
    let project = bench.settings.project.clone();
    fs::remove_file(project.join("gone")).unwrap();
    symlink("tracked", project.join("link")).unwrap();
    fs::set_permissions(project.join("new"), fs::Permissions::from_mode(0o755)).unwrap();
    // As old as can be: a job must not see that.
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1);
    let file = fs::File::open(project.join("tracked")).unwrap();
    file.set_modified(old).unwrap();

    let report = bench.run(|p| {
        let plain = job(p, "plain");
        plain
            .input(&p.source("code"), "code")
            .working_directory("code");
        plain.run("list", "echo $(ls -A); cat link; test -x new; test -L link");
        plain.run("time", "test -n \"$(find tracked -mtime -1)\"");
        plain.run(
            "context",
            sh("echo \"$BRANCH ${#COMMIT}\"")
                .env("BRANCH", Context::Branch)
                .env("COMMIT", Context::Commit),
        );
        let git = job(p, "git");
        git.input(&p.source("with-git").keep_git(), "code");
        git.run(
            "status",
            "cd code; git log --format=%s; git status --porcelain",
        );
    });
    assert!(!report.failed(), "{:#?}", bench.printed.lock().unwrap());
    bench.assert_printed("plain: .gitignore link new tracked");
    bench.assert_printed("plain: main 40");
    bench.assert_printed("git: x");
    bench.assert_printed("git:  M tracked");
}

#[test]
fn failure_spreads_as_the_plan_says() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let bad = job(p, "bad");
        bad.run("one", "echo before; exit 3");
        bad.run("two", "echo never");
        bad.run("three", sh("echo cleanup").on_failure());
        bad.run("four", sh("echo ${UNSET}; echo never").always());
        let after = job(p, "after");
        after.needs(&bad).run("a", "true");
        let last = job(p, "last");
        last.needs(&after).on_failure().run("a", "echo told");
        job(p, "always").needs(&after).always().run("a", "true");
        let fine = job(p, "fine");
        fine.run("a", "true");
        job(p, "unneeded")
            .needs(&fine)
            .on_failure()
            .run("a", "true");
    });
    assert!(report.failed());
    assert_eq!(outcome(&report, "bad"), &failed("'one' exited with 3"));
    assert_eq!(outcome(&report, "after"), &skipped("bad didn't succeed"));
    assert_eq!(outcome(&report, "last"), &Outcome::Succeeded);
    assert_eq!(outcome(&report, "always"), &Outcome::Succeeded);
    assert_eq!(
        outcome(&report, "unneeded"),
        &skipped("nothing before it failed")
    );
    bench.assert_printed("bad: cleanup");
    assert!(!bench.printed("bad: never"));
}

#[test]
fn a_job_allowed_to_fail_does_not_fail_the_run() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let shaky = job(p, "shaky");
        shaky.allow_failure().run("a", "exit 1");
        job(p, "next").needs(&shaky).run("a", "true");
        job(p, "alarm").needs(&shaky).on_failure().run("a", "true");
    });
    assert!(!report.failed());
    assert_eq!(outcome(&report, "shaky"), &failed("'a' exited with 1"));
    assert_eq!(outcome(&report, "next"), &Outcome::Succeeded);
    assert_eq!(
        outcome(&report, "alarm"),
        &skipped("nothing before it failed")
    );
}

#[test]
fn jobs_this_machine_cannot_do_are_left_out() {
    let mut bench = Bench::new();
    let define = |p: &Pipeline| {
        let linux = p.job("linux", Machine::linux(Arch::Any));
        linux.run("a", "true");
        job(p, "after").needs(&linux).run("a", "true");
        p.job("intel", Machine::macos(Arch::X86_64))
            .run("a", "true");
        p.job("big", Machine::any().cpus(96)).run("a", "true");
        let publish = job(p, "publish");
        publish.external_effects().run("a", "true");
        job(p, "fine").run("a", "true");
    };
    let report = bench.run(define);
    assert!(report.partial() && !report.failed());
    for (name, why) in [
        ("linux", "needs Linux"),
        ("after", "waits for linux"),
        ("intel", "needs x86_64"),
        ("big", "needs 96 CPUs; this machine has 8"),
        ("publish", "has external effects"),
    ] {
        assert_eq!(outcome(&report, name), &left_out(why));
    }
    bench.settings.external_effects = true;
    bench.settings.jobs = vec!["publish".into()];
    let report = bench.run(define);
    assert_eq!(report.jobs.len(), 1);
    assert_eq!(outcome(&report, "publish"), &Outcome::Succeeded);
}

/// Each waits for the other to start, so they only finish side by side.
#[test]
fn independent_jobs_run_together_if_there_is_room() {
    let mut bench = Bench::new();
    let meet = bench.root.join("meet");
    fs::create_dir(&meet).unwrap();
    let define = |p: &Pipeline| {
        for (me, other) in [("one", "two"), ("two", "one")] {
            let meet = meet.to_str().unwrap();
            let script = format!(
                "touch {meet}/{me}; for i in $(seq 40); do
                 test -e {meet}/{other} && exit 0; sleep 0.05; done; exit 1"
            );
            job(p, me).run("meet", &script);
        }
    };
    assert!(!bench.run(define).failed());
    // With one CPU the first gives up, having never seen the second.
    fs::remove_dir_all(&meet).unwrap();
    fs::create_dir(&meet).unwrap();
    bench.settings.host.cpus = 1;
    let report = bench.run(define);
    assert_eq!(outcome(&report, "one"), &failed("'meet' exited with 1"));
    assert_eq!(outcome(&report, "two"), &Outcome::Succeeded);
}

#[test]
fn a_job_out_of_time_is_stopped_with_all_it_started() {
    let mut bench = Bench::new();
    let mark = bench.root.join("mark");
    let start = Instant::now();
    let report = bench.run(|p| {
        let slow = job(p, "slow");
        slow.timeout(seconds(1)).cancel_grace(seconds(1));
        // It ignores being asked, and so does what it leaves behind.
        let script = format!(
            "trap '' TERM; (sleep 4; touch {}) & sleep 30",
            mark.display()
        );
        slow.run("wait", &script);
        slow.run("after", sh("echo never").always());
    });
    assert_eq!(
        outcome(&report, "slow"),
        &failed("ran out of time in 'wait', after 1s")
    );
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(!bench.printed("slow: never"));
    std::thread::sleep(Duration::from_secs(4).saturating_sub(start.elapsed()) + seconds(1));
    assert!(!mark.exists(), "a process outlived its job");
}

#[test]
fn what_a_command_leaves_running_is_stopped() {
    let mut bench = Bench::new();
    let start = Instant::now();
    let report = bench.run(|p| {
        job(p, "job").run("leave", "sleep 30 & echo started");
    });
    assert_eq!(outcome(&report, "job"), &Outcome::Succeeded);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn cancelling_gives_commands_time_to_stop() {
    let mut bench = Bench::new();
    let stop = bench.stop.clone();
    let asker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        stop.ask();
    });
    let report = bench.run(|p| {
        let long = job(p, "long");
        long.run(
            "wait",
            "trap 'echo tidying; exit 0' TERM; echo ready; while :; do sleep 0.05; done",
        );
        long.run("after", sh("echo never").always());
        job(p, "next").needs(&long).always().run("a", "echo never");
    });
    asker.join().unwrap();
    assert!(report.cancelled());
    assert_eq!(outcome(&report, "long"), &Outcome::Cancelled);
    assert_eq!(outcome(&report, "next"), &Outcome::Cancelled);
    bench.assert_printed("long: tidying");
    assert!(!bench.printed("long: never") && !bench.printed("next: never"));
}

#[test]
fn a_failure_is_retried_afresh_but_for_its_checkpoint() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let shaky = job(p, "shaky");
        shaky.retry_failure(2).retry_after(seconds(0));
        shaky.checkpoint("saved", seconds(60));
        shaky.run(
            "try",
            sh(
                "test ! -e litter; touch litter; mkdir -p saved; echo $N >> saved/tries
                 test $N = 3; echo $(cat saved/tries)",
            )
            .env("N", Context::Attempt),
        );
        let hopeless = job(p, "hopeless");
        hopeless.retry_failure(1).retry_after(seconds(0));
        hopeless.run("try", "exit 7");
    });
    assert_eq!(outcome(&report, "shaky"), &Outcome::Succeeded);
    bench.assert_printed("shaky: 1 2 3");
    assert_eq!(outcome(&report, "hopeless"), &failed("'try' exited with 7"));
}

#[test]
fn caches_last_until_their_key_files_change() {
    let mut bench = Bench::new();
    let count = |bench: &mut Bench| {
        let report = bench.run(|p| {
            let counter = job(p, "job");
            counter.input(&p.source("code"), "code");
            let cache = DependencyCache::new()
                .path("code/built")
                .home_path(".tool/cache")
                .key_file("code/tracked");
            counter.cache("built", cache);
            // It fails, and what it built is kept all the same.
            counter.run(
                "count",
                "mkdir -p code/built ~/.tool/cache; echo x >> code/built/n
                 echo x >> ~/.tool/cache/n; echo $(cat code/built/n ~/.tool/cache/n); exit 1",
            );
        });
        assert!(report.failed());
        let printed = bench.printed.lock().unwrap();
        printed[1].matches('x').count()
    };
    assert_eq!(count(&mut bench), 2);
    assert_eq!(count(&mut bench), 4);
    bench.settings.use_caches = false;
    assert_eq!(count(&mut bench), 2);
    bench.settings.use_caches = true;
    assert_eq!(count(&mut bench), 4);
    bench.write("tracked", "two");
    assert_eq!(count(&mut bench), 2);
}

/// Runs a job that has Make build something from two files and a third that
/// need not be there. Gives what Make built again.
fn made(bench: &mut Bench, first: &str) -> Vec<String> {
    let script = format!(
        "{first}\ncd code; mkdir -p built; make --silent 2>&1 | grep -v 'up to date' || true"
    );
    bench.run(|p| {
        let make = job(p, "make");
        make.input(&p.source("code"), "code");
        let cache = |path: &str| {
            let cache = DependencyCache::new().path(path);
            cache.key_file("code/Makefile")
        };
        make.cache("built", cache("code/built"));
        make.cache("other", cache("other"));
        make.run("a", &script);
    });
    let printed = bench.printed.lock().unwrap();
    let lines = printed.iter().filter_map(|l| l.strip_prefix("make: "));
    let lines = lines.filter(|l| !l.starts_with("== "));
    lines.map(String::from).collect()
}

fn makes() -> Bench {
    let bench = Bench::new();
    bench.write(
        "Makefile",
        "all: built/a built/b\nbuilt/%: %.txt $(wildcard more)\n\tcp $< $@; echo $* $$(cat $@)\n",
    );
    bench.write("a.txt", "1");
    bench.write("b.txt", "1");
    bench
}

#[test]
fn only_what_changed_is_built_again() {
    let mut bench = makes();
    assert_eq!(made(&mut bench, ""), ["a 1", "b 1"]);
    // A run started within the same second gives new files a time that is
    // still to come, and what is built from those is built once more.
    let apart = || std::thread::sleep(Duration::from_millis(1100));
    apart();
    assert_eq!(made(&mut bench, ""), [""; 0]);
    bench.write("a.txt", "2");
    apart();
    assert_eq!(made(&mut bench, ""), ["a 2"]);
    // As it was, but not as it was last built.
    bench.write("a.txt", "1");
    apart();
    assert_eq!(made(&mut bench, ""), ["a 1"]);
    bench.write("more", "");
    apart();
    assert_eq!(made(&mut bench, ""), ["a 1", "b 1"]);
    apart();
    assert_eq!(made(&mut bench, ""), [""; 0]);
    // It isn't known what the caches were built from if one is lost.
    let state = &bench.settings.state;
    fs::remove_dir_all(state.join("caches/make/other")).unwrap();
    apart();
    assert_eq!(made(&mut bench, ""), ["a 1", "b 1"]);
}

#[test]
fn what_a_job_changed_before_building_is_new_the_next_time() {
    let mut bench = makes();
    assert_eq!(made(&mut bench, "echo 9 > code/a.txt"), ["a 9", "b 1"]);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, ""), ["a 1"]);
    // The same, hiding it by keeping the time, and by putting it back.
    let hide = "touch -r code/a.txt t; echo 8 > code/a.txt; touch -r t code/a.txt; \
                rm code/built/a";
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, hide), ["a 8"]);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, ""), ["a 1"]);
    let undo = "echo 7 > code/a.txt; rm code/built/a; make -s -C code; echo -n 1 > code/a.txt; \
                touch -t 200001010000 code/a.txt";
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, undo), ["a 7"]);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, ""), ["a 1"]);
}

#[test]
fn what_failed_half_way_is_built_the_next_time() {
    let mut bench = makes();
    assert_eq!(made(&mut bench, ""), ["a 1", "b 1"]);
    bench.write("a.txt", "2");
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, "exit 1"), [""; 0]);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(made(&mut bench, ""), ["a 2"]);
}

#[test]
fn cargo_builds_only_what_changed() {
    let mut bench = Bench::new();
    let project = bench.settings.project.clone();
    for name in ["one", "two"] {
        fs::create_dir_all(project.join(name).join("src")).unwrap();
        let toml = format!("[package]\nname = \"{name}\"\nedition = \"2024\"\n");
        bench.write(&format!("{name}/Cargo.toml"), &toml);
    }
    bench.write("two/Cargo.toml", "[package]\nname = \"two\"\nedition = \"2024\"\n[dependencies]\none = { path = \"../one\" }\n");
    bench.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"one\", \"two\"]\nresolver = \"3\"\n",
    );
    bench.write("one/src/lib.rs", "pub const N: u32 = 1;");
    bench.write("two/src/main.rs", "fn main() { println!(\"{}\", one::N) }");
    let build = |bench: &mut Bench| {
        std::thread::sleep(Duration::from_millis(1100));
        let report = bench.run(|p| {
            let build = job(p, "build");
            build.input(&p.source("code"), "code");
            let cache = DependencyCache::new().path("code/target");
            build.cache("cargo", cache.key_file("code/Cargo.toml"));
            build.run("a", "cd code; cargo build --offline 2>&1 | grep -o 'Compiling [a-z]*' || true; target/debug/two");
        });
        assert!(!report.failed(), "{:?}", bench.printed);
        bench.printed.lock().unwrap()[1..]
            .join(" ")
            .replace("build: ", "")
    };
    assert_eq!(build(&mut bench), "Compiling one Compiling two 1");
    assert_eq!(build(&mut bench), "1");
    bench.write(
        "two/src/main.rs",
        "fn main() { println!(\"{}\", one::N + 1) }",
    );
    assert_eq!(build(&mut bench), "Compiling two 2");
    bench.write("one/src/lib.rs", "pub const N: u32 = 5;");
    assert_eq!(build(&mut bench), "Compiling one Compiling two 6");
}

#[test]
fn an_output_that_is_missing_or_of_the_wrong_kind_fails_the_job() {
    let mut bench = Bench::new();
    let report = bench.run(|p| {
        let none = job(p, "none");
        none.run("a", "true");
        none.file("page", "page");
        let folder = job(p, "folder");
        folder.run("a", "mkdir page");
        folder.file("page", "page");
        let link = job(p, "link");
        link.run("a", "touch real; ln -s real page");
        link.file("page", "page");
    });
    let why = failed("left no file 'page' for output 'page'");
    assert_eq!(outcome(&report, "none"), &why);
    assert_eq!(outcome(&report, "folder"), &why);
    assert_eq!(outcome(&report, "link"), &why);
}

#[test]
fn parameters_conditions_and_secrets_reach_the_job() {
    let mut bench = Bench::new();
    let define = |p: &Pipeline| {
        p.source("code");
        let count = p.integer_parameter("count", "").range(1..=9).default(4);
        let who = p.text_parameter("who", "").choices(["me", "you"]);
        let token = p.secret("token", "");
        let main = job(p, "main");
        main.when(branch().equals("main").and(count.equals(5)));
        main.run(
            "say",
            sh("echo \"$COUNT $WHO ${#TOKEN} $TOKEN\"")
                .env("COUNT", &count)
                .env("WHO", &who)
                .env("TOKEN", &token),
        );
        let other = job(p, "other");
        other.when(!branch().equals("main")).run("a", "true");
    };
    let error = |bench: &mut Bench| bench.try_run(define).err().unwrap();
    let mut give = |name: &str, value: &str| {
        let given = &mut bench.settings.parameters;
        given.insert(name.into(), value.into());
    };
    give("count", "12");
    give("nope", "1");
    assert_eq!(
        error(&mut bench),
        "no parameter 'nope'\nparameter 'count' must be at most 9\n\
         parameter 'who' has no default, so it must be given"
    );
    let given = [("count", "5"), ("who", "$(me)")];
    bench.settings.parameters = given.map(|(n, v)| (n.into(), v.into())).into();
    assert_eq!(error(&mut bench), "parameter 'who' must be one of: me, you");
    bench.settings.parameters.insert("who".into(), "me".into());
    assert_eq!(
        error(&mut bench),
        "secret 'token' is needed, and wasn't given"
    );
    let secrets = [("token".to_string(), "hunter2".to_string())];
    bench.settings.secrets = secrets.into();
    let report = bench.run(define);
    bench.assert_printed("main: 5 me 7 ***");
    let folder = &report.jobs.values().next().unwrap().folder;
    let log = fs::read_to_string(folder.join("log")).unwrap();
    assert_eq!(log, "== say\n5 me 7 ***\n");
    let why = skipped("its condition doesn't hold");
    assert_eq!(outcome(&report, "other"), &why);
}

#[test]
fn the_branch_and_commit_are_known_without_a_source() {
    let mut bench = Bench::new();
    let define = |p: &Pipeline| {
        let main = job(p, "main");
        main.when(branch().equals("main"));
        main.run("a", sh("echo ${#COMMIT}").env("COMMIT", Context::Commit));
    };
    let report = bench.run(define);
    assert_eq!(outcome(&report, "main"), &Outcome::Succeeded);
    bench.assert_printed("main: 40");
    // It needn't be in Git at all.
    fs::remove_dir_all(bench.settings.project.join(".git")).unwrap();
    let report = bench.run(define);
    assert_eq!(
        outcome(&report, "main"),
        &skipped("its condition doesn't hold")
    );
}

#[test]
fn a_source_can_come_from_another_folder() {
    let mut bench = Bench::new();
    let other = Bench::new();
    other.write("tracked", "other");
    let folder = other.settings.project.clone();
    bench.settings.sources.insert("far".into(), folder);
    let define = |p: &Pipeline| {
        // The address isn't used, so this works with no network.
        let commit = "0".repeat(40);
        let far = p.git_source("far", "https://example.invalid/x", &commit);
        let read = job(p, "read");
        read.input(&far, "far")
            .run("read", "echo $(cat far/tracked)");
    };
    assert!(!bench.run(define).failed());
    bench.assert_printed("read: other");
}

#[test]
fn a_pipeline_runs_once_at_a_time() {
    let mut bench = Bench::new();
    let lock = fs::File::create(bench.settings.state.join("lock")).unwrap();
    lock.lock().unwrap();
    let error = bench.try_run(|p| {
        job(p, "job").run("a", "true");
    });
    assert_eq!(error.err().unwrap(), "'test' is already running here");
}

#[test]
fn a_repository_can_hold_paths_of_any_name() {
    let mut bench = Bench::new();
    bench.write("a b\n\"c\"", "odd");
    let report = bench.run(|p| {
        let read = job(p, "read");
        read.input(&p.source("code"), "code");
        read.run("read", "echo $(cat code/a*)");
    });
    assert!(!report.failed());
    bench.assert_printed("read: odd");
    assert!(Path::new(&bench.root).exists());
}
