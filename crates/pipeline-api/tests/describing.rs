//! What descriptions come to, and how mistakes in them are reported.

use pipeline_api::*;
use serde_json::Value;

fn machine() -> Machine {
    Machine::linux(Arch::Any)
}

/// The one pipeline `define` describes, which must be fine.
fn ir(define: impl FnOnce(&Pipeline)) -> Value {
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let pipeline = evaluation.pipelines.remove(0);
    assert_eq!(pipeline.mistakes, []);
    pipeline.document.unwrap()
}

/// Checks that `define` makes just this mistake, `lines` below its start.
#[track_caller]
fn mistake(expect: &str, lines: u32, define: impl FnOnce(&Pipeline)) {
    let start = std::panic::Location::caller().line();
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let pipeline = evaluation.pipelines.remove(0);
    assert!(pipeline.document.is_none());
    let [mistake] = &pipeline.mistakes[..] else {
        panic!("expected one mistake: {:#?}", pipeline.mistakes);
    };
    let text = format!("{}: {}", mistake.at, mistake.message);
    assert!(text.contains(expect), "expected {expect:?}, got: {text}");
    let place = mistake.place.as_ref().unwrap();
    assert_eq!(place.line, start + lines, "{text}");
    assert!(place.file.ends_with("describing.rs"));
}

#[test]
fn outside_effects_make_a_job_cautious_unless_told_otherwise() {
    let ir = ir(|p| {
        p.on_request();
        p.job("plain", machine()).run("a", "true");
        let publish = p.job("publish", machine());
        publish.external_effects().run("a", "true");
        let bold = p.job("bold", machine());
        bold.spot().retry_lost_machine(1).external_effects();
        bold.run("a", "true");
    });
    let settled = |job: &str| {
        let job = &ir["jobs"][job];
        let retry = &job["retry"];
        json!([
            job["capacity"],
            retry["infrastructure_loss"],
            retry["backoff_seconds"]
        ])
    };
    assert_eq!(settled("plain"), json!(["spot_preferred", 2, 10]));
    assert_eq!(settled("publish"), json!(["on_demand", 0, 0]));
    assert_eq!(settled("bold"), json!(["spot_preferred", 1, 10]));
}

#[test]
fn a_working_directory_applies_to_earlier_commands_too_but_not_over_their_own() {
    let ir = ir(|p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("before", "true");
        job.run("own", sh("true").working_directory("b"));
        job.working_directory("a");
    });
    let actions = &ir["jobs"]["job"]["actions"];
    assert_eq!(actions[0]["working_directory"], "a");
    assert_eq!(actions[1]["working_directory"], "b");
}

#[test]
fn a_checkout_is_where_a_jobs_paths_start() {
    let ir = ir(|p| {
        p.on_request();
        let code = p.source("code");
        let corpus = p.git_source("corpus", "https://example.com/corpus", &"a".repeat(40));
        p.job("job", machine())
            .checkout(&code)
            .rust_project()
            .input(&corpus, "../corpus")
            .checkpoint("part", minutes(1))
            .run("top", "true")
            .run("deep", sh("true").working_directory("deep"))
            .file("page", "out/page");
    });
    let job = &ir["jobs"]["job"];
    assert_eq!(job["inputs"][0]["path"], "code");
    assert_eq!(job["inputs"][1]["path"], "corpus");
    assert_eq!(job["checkpoint"]["path"], "code/part");
    assert_eq!(job["actions"][0]["working_directory"], "code");
    assert_eq!(job["actions"][1]["working_directory"], "code/deep");
    assert_eq!(job["outputs"]["page"]["path"], "code/out/page");
    assert_eq!(
        job["environment"]["toolchain_files"],
        json!(["code/rust-toolchain.toml"])
    );
    // The home folder isn't in the checkout.
    assert_eq!(
        job["dependency_caches"]["cargo"],
        json!({
            "paths": [
                { "base": "home", "path": ".cargo/registry" },
                { "base": "workspace", "path": "code/target" },
            ],
            "key_files": ["code/Cargo.lock", "code/rust-toolchain.toml"],
        })
    );
}

#[test]
fn a_checkout_comes_first_and_once() {
    mistake("must come before the job's other paths", 7, |p| {
        p.on_request();
        let code = p.source("code");
        p.job("job", machine())
            .run("a", "true")
            .file("page", "page")
            .job()
            .checkout(&code);
    });
    mistake("a job has one checkout", 5, |p| {
        p.on_request();
        let code = p.source("code");
        p.job("job", machine())
            .checkout(&code)
            .checkout(&code)
            .run("a", "true");
    });
    for path in ["../../up", "/up", "../"] {
        mistake("is not a relative path", 5, |p| {
            p.on_request();
            let code = p.source("code");
            p.job("job", machine())
                .checkout(&code)
                .working_directory(path)
                .run("a", "true");
        });
    }
}

#[test]
fn settings_after_a_command_are_the_jobs_and_inside_it_are_its_own() {
    let ir = ir(|p| {
        p.on_request();
        let first = p.job("first", machine()).run("a", "true");
        p.job("own", machine())
            .run("a", "true")
            .run("b", sh("true").always());
        p.job("whole", machine())
            .needs(&first)
            .run("a", program(["true"]))
            .always();
    });
    let run_on = |job: &str| {
        let job = &ir["jobs"][job];
        let last = job["actions"].as_array().unwrap().last().unwrap();
        (job["run_on"].clone(), last["run_on"].clone())
    };
    assert_eq!(run_on("own"), (json!("success"), json!("always")));
    assert_eq!(run_on("whole"), (json!("always"), json!("success")));
}

#[test]
fn a_copy_is_another_job_that_can_differ() {
    let ir = ir(|p| {
        p.on_request();
        let code = p.source("code");
        let word = p.text_parameter("word", "").default("a");
        let first = p
            .job("first", machine())
            .checkout(&code)
            .rust_project()
            .run("lint", "lint")
            .run("test", sh("test").env("WORD", &word).env("N", "1"))
            .run("pack", "pack");
        first.directory("page", "page");
        let second = first
            .copy("second")
            .machine(Machine::macos(Arch::Aarch64))
            .without("lint")
            .change("test", |test| {
                test.script("test --all").env("N", "2").env("M", "3")
            })
            .change("pack", |_| sh("pack --small").working_directory("deep"));
        first.timeout(minutes(5));
        p.job("last", machine())
            .input(&second.output("page"), "page")
            .run("a", "true");
    });
    let (first, second) = (&ir["jobs"]["first"], &ir["jobs"]["second"]);
    assert_eq!(first["requires"]["os"], "linux");
    assert_eq!(second["requires"]["os"], "macos");
    assert_eq!(first["timeout_seconds"], 300);
    assert_eq!(second["timeout_seconds"], 3600);
    for same in ["inputs", "outputs", "environment", "dependency_caches"] {
        assert_eq!(first[same], second[same]);
    }
    assert_eq!(first["actions"].as_array().unwrap().len(), 3);
    assert_eq!(first["actions"][1]["env"]["N"], json!({ "literal": "1" }));
    let [test, pack] = &second["actions"].as_array().unwrap()[..] else {
        panic!("expected two actions: {second:#}");
    };
    assert_eq!(test["id"], "test");
    assert_eq!(test["command"]["script"], "test --all");
    assert_eq!(
        test["env"],
        json!({
            "WORD": { "param": "word" },
            "N": { "literal": "2" },
            "M": { "literal": "3" },
        })
    );
    assert_eq!(pack["working_directory"], "code/deep");
    assert_eq!(
        ir["jobs"]["last"]["inputs"][0]["from"],
        json!({ "job_output": { "job": "second", "output": "page" } })
    );
}

#[test]
fn what_jobs_share_can_be_a_function() {
    fn careful(job: Job) -> Job {
        job.timeout(minutes(5)).run("look", "true")
    }
    let ir = ir(|p| {
        p.on_request();
        p.job("job", machine()).apply(careful).run("a", "true");
    });
    assert_eq!(ir["jobs"]["job"]["timeout_seconds"], 300);
    assert_eq!(ir["jobs"]["job"]["actions"][0]["id"], "look");
}

#[test]
fn mistakes_in_altering_a_job_are_reported_once() {
    mistake("no command 'tset'; there are: test, pack", 5, |p| {
        p.on_request();
        p.job("job", machine())
            .run("test", "true")
            .run("pack", "true")
            .change("tset", |test| test.env("A", "1"));
    });
    mistake("no command 'a'; there are: none yet", 2, |p| {
        p.on_request();
        p.job("job", machine()).without("a").run("a", "true");
    });
    mistake("no output 'pgae'", 4, |p| {
        p.on_request();
        let job = p.job("job", machine()).run("a", "true");
        job.file("page", "page");
        let page = job.output("pgae");
        p.job("next", machine())
            .input(&page, "page")
            .run("a", "true");
    });
    mistake("action 'a' sets X twice", 4, |p| {
        p.on_request();
        p.job("job", machine())
            .run("a", sh("true").env("X", "1"))
            .change("a", |a| a.env("X", "2").env("X", "3"));
    });
    mistake("\"A-B\" is not an environment variable name", 3, |p| {
        p.on_request();
        p.job("job", machine())
            .run("a", sh("true").env("A-B", "1"))
            .change("a", |a| a.always());
    });
    mistake("jobs: 'job' is already declared at ", 3, |p| {
        p.on_request();
        let job = p.job("job", machine()).run("a", "true");
        job.copy("job");
    });
    mistake("'page' is already declared at ", 5, |p| {
        p.on_request();
        let job = p.job("job", machine()).run("a", "true");
        job.file("page", "page");
        let copy = job.copy("copy");
        copy.file("page", "other");
    });
}

#[test]
fn conditions_come_out_as_written() {
    let ir = ir(|p| {
        p.on_request();
        let count = p.integer_parameter("count", "").default(1);
        let dry = p.boolean_parameter("dry", "").default(false);
        let job = p.job("job", machine());
        job.run("a", "true");
        job.when(
            branch()
                .equals("main")
                .and(event().equals(Event::Request))
                .and(!dry.equals(true)),
        );
        job.when(count.equals(4).or(count.equals(5)));
    });
    let count = |n| json!({"equal": [{"param": "count"}, {"literal": n}]});
    assert_eq!(
        ir["jobs"]["job"]["when"],
        json!({"all": [
            {"all": [
                {"equal": [{"context": "branch"}, {"literal": "main"}]},
                {"equal": [{"context": "event"}, {"literal": "manual"}]},
                {"not": {"equal": [{"param": "dry"}, {"literal": true}]}},
            ]},
            {"any": [count(4), count(5)]},
        ]})
    );
}

#[test]
fn names_are_checked_where_they_are_given() {
    mistake("\"Web\" is not a name", 3, |p| {
        p.on_request();
        // Using the job afterwards isn't a second mistake.
        let job = p.job("Web", machine());
        job.run("a", "true");
        let page = job.directory("page", "page");
        let next = p.job("next", machine());
        next.input(&page, "page").needs(&job).run("a", "true");
    });
    mistake("\"../up\" is not a relative path", 4, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", "true");
        job.directory("page", "../up");
    });
    mistake("\"A-B\" is not an environment variable name", 3, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", sh("true").env("A-B", "1"));
    });
}

#[test]
fn the_same_name_twice_is_a_mistake() {
    mistake("jobs: 'job' is already declared at ", 3, |p| {
        p.on_request();
        p.job("job", machine()).run("a", "true");
        p.job("job", machine()).run("a", "true");
    });
    mistake("action 'a' sets X twice", 3, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", sh("true").env("X", "1").env("X", "2"));
    });
    let evaluation = Pipelines::new()
        .add("test", |p| {
            p.on_request().job("a", machine()).run("a", "true");
        })
        .add("test", |p| {
            p.on_request().job("a", machine()).run("a", "true");
        })
        .evaluate();
    assert!(evaluation.pipelines[0].mistakes.is_empty());
    let second = &evaluation.pipelines[1].mistakes;
    assert!(second[0].message.contains("already declared"), "{second:?}");
}

#[test]
fn handles_belong_to_their_pipeline() {
    let mut taken = None;
    let first = Pipelines::new().add("first", |p| {
        let job = p.job("build", machine());
        taken = Some((
            p.source("code"),
            job.file("page", "page"),
            job,
            p.secret("token", ""),
            p.boolean_parameter("dry", ""),
        ));
    });
    let (code, page, build, token, dry) = taken.unwrap();
    let mut evaluation = first
        .add("second", |p| {
            p.on_request();
            let job = p.job("job", machine());
            job.input(&code, "code").input(&page, "page").needs(&build);
            job.when(dry.equals(true));
            job.run("a", sh("true").env("TOKEN", &token));
        })
        .evaluate();
    let mistakes = evaluation.pipelines.remove(1).mistakes;
    let messages: Vec<&str> = mistakes.iter().map(|m| m.message.as_str()).collect();
    assert_eq!(
        messages,
        [
            "uses source 'code' of another pipeline, 'first'",
            "uses output 'page' of another pipeline, 'first'",
            "uses job 'build' of another pipeline, 'first'",
            "uses a parameter of another pipeline, 'first'",
            "uses secret 'token' of another pipeline, 'first'",
        ]
    );
}

#[test]
fn what_only_the_whole_shows_is_reported_where_the_job_is() {
    mistake("dependency cycle: a -> b -> a", 0, |p| {
        p.on_request();
        let a = p.job("a", machine());
        let b = p.job("b", machine());
        a.needs(&b).run("a", "true");
        b.needs(&a).run("a", "true");
    });
    mistake("jobs.job: at least one action is needed", 2, |p| {
        p.on_request();
        p.job("job", machine());
    });
    mistake("triggers: at least one is needed", 0, |p| {
        p.job("job", machine()).run("a", "true");
    });
    mistake("the default is out of range", 2, |p| {
        p.on_request();
        p.integer_parameter("n", "").range(1..=4).default(5);
        p.job("job", machine()).run("a", "true");
    });
}

#[test]
fn values_the_ir_cannot_hold_are_mistakes() {
    mistake("1.5s is not a whole number of seconds", 4, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", "true");
        job.timeout(std::time::Duration::from_millis(1500));
    });
    mistake("the settings for 'aws' must be an object", 4, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", "true");
        job.extension("aws", json!(["c8g.24xlarge"]));
    });
    mistake("a container brings its own toolchain", 5, |p| {
        p.on_request();
        let job = p.job("job", machine());
        job.run("a", "true");
        job.container(&format!("rust@sha256:{}", "a".repeat(64)));
        job.toolchain_file("rust-toolchain.toml");
    });
}
