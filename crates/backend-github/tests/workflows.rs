//! What pipelines compile to, and what they refuse to.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use backend_github::{Workflow, compile};
use pipeline_api::*;
use serde_yaml_ng::Value;

fn try_compile(define: impl FnOnce(&Pipeline)) -> Result<Workflow, Vec<String>> {
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let evaluated = evaluation.pipelines.remove(0);
    assert_eq!(evaluated.mistakes, []);
    let pipeline = pipeline_ir::parse(&evaluated.document.unwrap().to_string()).unwrap();
    compile(&pipeline).map_err(|all| all.iter().map(|p| p.to_string()).collect())
}

fn workflow(define: impl FnOnce(&Pipeline)) -> Value {
    let yaml = try_compile(define).unwrap().yaml;
    serde_yaml_ng::from_str(&yaml).unwrap_or_else(|e| panic!("{e}:\n{yaml}"))
}

fn job(p: &Pipeline, name: &str) -> Job {
    let job = p.job(name, Machine::linux(Arch::Any));
    job.run("a", "true");
    job
}

#[track_caller]
fn assert_refused(expect: &[&str], define: impl FnOnce(&Pipeline)) {
    assert_eq!(try_compile(define).unwrap_err(), expect);
}

#[test]
fn each_kind_of_machine_gets_its_runner() {
    let made = workflow(|p| {
        p.on_request();
        for (name, machine) in [
            ("any", Machine::any()),
            ("intel", Machine::linux(Arch::X86_64)),
            ("arm", Machine::linux(Arch::Aarch64)),
            ("mac", Machine::macos(Arch::Any)),
            // More than the first kind of Mac has.
            ("big-mac", Machine::macos(Arch::Any).cpus(4)),
        ] {
            p.job(name, machine).run("a", "true");
        }
    });
    for (name, label) in [
        ("any", "ubuntu-24.04"),
        ("intel", "ubuntu-24.04"),
        ("arm", "ubuntu-24.04-arm"),
        ("mac", "macos-15"),
        ("big-mac", "macos-15-intel"),
    ] {
        assert_eq!(made["jobs"][name]["runs-on"], label);
    }
}

#[test]
fn what_github_cannot_do_is_refused_all_at_once() {
    assert_refused(
        &[
            "secrets.github-token: GitHub keeps names that start with GITHUB for itself",
            "secrets.x_y: would be X_Y on GitHub, as 'x-y' is",
            "jobs.big: needs 4 CPUs; ubuntu-24.04 has 2, or 4 in a public repository, which \
             extension(\"github\", json!({\"public\": true})) says it is",
            "jobs.big: needs 20 GiB of disk; ubuntu-24.04 has 13",
            "jobs.big: may take 420 minutes; GitHub stops a job after 360",
            "jobs.big: GitHub can't run a failed job again by itself",
            "jobs.big: GitHub would take 'a*' in cache 'odd' for a pattern",
        ],
        |p| {
            p.on_request();
            for secret in ["github-token", "x-y", "x_y"] {
                p.secret(secret, "");
            }
            let big = p.job("big", Machine::linux(Arch::X86_64).cpus(4).disk_gib(20));
            big.timeout(hours(7)).retry_failure(1).run("a", "true");
            let odd = DependencyCache::new().home_path("a*").key_file("k");
            big.cache("odd", odd);
        },
    );
    assert_refused(
        &["parameters.who: needs a default, since not every run is started by hand"],
        |p| {
            p.on_request().on_push(["main"]);
            p.text_parameter("who", "");
            job(p, "job");
        },
    );
    assert_refused(
        &[
            "extensions: github has no setting 'publik'",
            "jobs.job: github has no setting 'environment' for a job",
        ],
        |p| {
            p.on_request();
            p.extension("github", json!({"publik": true}));
            job(p, "job").extension("github", json!({"environment": "x"}));
        },
    );
    assert_refused(
        &["jobs.job: github's 'id_token' must be true or false"],
        |p| {
            p.on_request();
            job(p, "job").extension("github", json!({"id_token": "write"}));
        },
    );
    assert_refused(
        &["jobs.job: github's 'older_caches' must be true or false"],
        |p| {
            p.on_request();
            job(p, "job").extension("github", json!({"older_caches": "yes"}));
        },
    );
    assert_refused(&["jobs.mac: GitHub runs containers only on Linux"], |p| {
        p.on_request();
        let mac = p.job("mac", Machine::macos(Arch::Any));
        mac.container(&format!("x@sha256:{}", "0".repeat(64)));
        mac.run("a", "true");
    });
}

#[test]
fn only_a_job_that_asks_can_prove_who_it_is() {
    let made = workflow(|p| {
        p.on_request();
        job(p, "plain");
        job(p, "no").extension("github", json!({"id_token": false}));
        job(p, "yes").extension("github", json!({"id_token": true}));
    });
    let permissions = |of: &Value| serde_json::to_value(&of["permissions"]).unwrap();
    assert_eq!(permissions(&made), json!({"contents": "read"}));
    for name in ["plain", "no"] {
        assert_eq!(permissions(&made["jobs"][name]), json!(null));
    }
    let expect = json!({"contents": "read", "id-token": "write"});
    assert_eq!(permissions(&made["jobs"]["yes"]), expect);
}

#[test]
fn only_a_job_that_asks_starts_from_an_older_cache() {
    let made = workflow(|p| {
        p.on_request();
        let kept = || DependencyCache::new().home_path("a").key_file("lock");
        job(p, "plain").cache("deps", kept());
        let older = job(p, "older");
        older.extension("github", json!({"older_caches": true}));
        older.cache("deps", kept());
    });
    let cache = |name: &str| {
        let steps = made["jobs"][name]["steps"].as_sequence().unwrap();
        let step = steps.iter().find(|s| s["name"] == "Bring back deps");
        serde_json::to_value(&step.unwrap()["with"]).unwrap()
    };
    assert_eq!(cache("plain")["restore-keys"], json!(null));
    let (key, start) = (&cache("older")["key"], &cache("older")["restore-keys"]);
    let (key, start) = (key.as_str().unwrap(), start.as_str().unwrap());
    // All but the hash, so that no other job's or machine's cache is taken.
    assert_eq!(key, format!("{start}${{{{ hashFiles('lock') }}}}"));
    assert!(start.ends_with(".older.deps-${{ runner.os }}-${{ runner.arch }}-"));
}

#[test]
fn differences_that_change_no_result_are_warnings() {
    let made = try_compile(|p| {
        p.on_pull_request().on_schedule("0 3 * * *");
        let token = p.secret("token", "");
        for name in ["one", "two"] {
            let job = job(p, name);
            job.cancel_grace(minutes(1)).retry_lost_machine(0);
            job.file("page", "page").keep_days(200);
        }
        let last = job(p, "last");
        last.when(branch().equals("main")).retry_lost_machine(0);
        last.run("b", sh("true").env("TOKEN", &token));
    })
    .unwrap();
    assert_eq!(
        made.warnings,
        [
            "one, two: GitHub gives a cancelled command 10 seconds to stop, which is less than asked for",
            "last: GitHub ignores case when it compares text, so a branch 'MAIN' passes for 'main'",
            "one, two: GitHub keeps outputs for at most 90 days",
            "GitHub may start scheduled runs late or drop them, and only runs them from the default branch",
            "last: needs a secret, so it fails for pull requests from forks, which get none",
        ]
    );
}

#[test]
fn jobs_run_after_what_the_ir_says() {
    let made = workflow(|p| {
        p.on_request();
        let first = job(p, "first");
        let shaky = job(p, "shaky");
        shaky.allow_failure();
        let second = job(p, "second");
        second.needs(&first);
        job(p, "after-shaky").needs(&first).needs(&shaky);
        job(p, "alarm").needs(&second).needs(&shaky).on_failure();
        let tidy = job(p, "tidy");
        tidy.needs(&second).always();
        job(p, "after-tidy").needs(&tidy);
    });
    let condition = |name: &str| {
        made["jobs"][name]["if"]
            .as_str()
            .unwrap_or("none")
            .to_string()
    };
    assert_eq!(condition("second"), "none");
    assert_eq!(
        condition("after-shaky"),
        "${{ !cancelled() && needs.first.result == 'success' && \
         (needs.shaky.result == 'success' || needs.shaky.result == 'failure') }}"
    );
    // An indirect dependency has to be named for its result to be read, and
    // a failure that was allowed doesn't count.
    let needs: Vec<&str> = made["jobs"]["alarm"]["needs"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    assert_eq!(needs, ["first", "second", "shaky"]);
    assert_eq!(
        condition("alarm"),
        "${{ !cancelled() && (needs.first.result == 'failure' || needs.second.result == 'failure') }}"
    );
    assert_eq!(condition("tidy"), "${{ !cancelled() }}");
    assert_eq!(
        condition("after-tidy"),
        "${{ !cancelled() && needs.tidy.result == 'success' }}"
    );
    assert_eq!(made["jobs"]["shaky"]["continue-on-error"], true);
}

#[test]
fn values_come_from_where_github_has_them() {
    let made = workflow(|p| {
        p.on_push(["main", "a+b"]).on_request();
        let dry = p.boolean_parameter("dry", "").default(true);
        let who = p
            .text_parameter("who", "")
            .choices(["me", "it's"])
            .default("it's");
        let job = job(p, "job");
        job.when(event().equals(Event::Request).or(!dry.equals(true)));
        job.run(
            "b",
            sh("true")
                .env("WHO", &who)
                .env("BRANCH", Context::Branch)
                .env("COMMIT", Context::Commit)
                .env("JOB", Context::JobId),
        );
    });
    let on = &made["on"];
    assert_eq!(on["push"]["branches"][0], "a\\+b");
    assert_eq!(on["workflow_dispatch"]["inputs"]["dry"]["default"], "true");
    // A false input must not give way to a true default.
    let dry = "fromJSON(github.event_name == 'workflow_dispatch' && toJSON(inputs.dry) || 'true')";
    assert_eq!(
        made["jobs"]["job"]["if"],
        format!("${{{{ (github.event_name == 'workflow_dispatch' || !({dry} == true)) }}}}")
    );
    let env = &made["jobs"]["job"]["steps"][1]["env"];
    assert_eq!(
        env["WHO"],
        "${{ fromJSON(github.event_name == 'workflow_dispatch' && toJSON(inputs.who) || '\"it''s\"') }}"
    );
    assert_eq!(
        env["BRANCH"],
        "${{ startsWith(github.ref, 'refs/heads/') && github.ref_name || '' }}"
    );
    assert_eq!(env["COMMIT"], "${{ github.sha }}");
    assert_eq!(env["JOB"], "job");
}

#[test]
fn text_survives_being_written_as_yaml() {
    let awkward = [
        "yes",
        "1.5",
        " lead",
        "trail ",
        "a: b # c",
        "it's \"quoted\"",
        "- item",
        "two\nlines",
        "ends\nwith one\n",
        "ends\nwith two\n\n",
        "  starts\nindented",
        "blank\n\nline",
        "spaces\n  \nonly",
        "tab\there\n\tand here",
        "return\r\nline",
        "bell\u{7} \u{85} \u{2028} é",
        "",
        "\n",
    ];
    let made = workflow(|p| {
        p.on_request();
        let job = p.job("job", Machine::any());
        let mut command = sh("true");
        for (n, text) in awkward.iter().enumerate() {
            command = command.env(&format!("V{n}"), *text);
        }
        job.run("a", command);
    });
    let env = &made["jobs"]["job"]["steps"][0]["env"];
    for (n, text) in awkward.iter().enumerate() {
        assert_eq!(env[format!("V{n}")], *text);
    }
}

/// Enough of GitHub to run what we generate: its steps, in order, with files
/// passed between jobs. It doesn't answer conditions.
struct Github {
    root: PathBuf,
    /// What `${{ ... }}` comes to.
    values: BTreeMap<String, String>,
}

impl Github {
    fn new(name: &str, values: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("pipe-github-{}-{name}", std::process::id()));
        fs::create_dir_all(root.join("kept")).unwrap();
        let text = |t: &str| t.to_string();
        Self {
            root,
            values: values.iter().map(|(k, v)| (text(k), text(v))).collect(),
        }
    }

    fn fill(&self, value: &Value, temp: &Path) -> String {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            other => panic!("not text: {other:?}"),
        };
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some((before, after)) = rest.split_once("${{ ") {
            // The only expression with one of these inside is the escape.
            let (expression, after) = after.split_once(" }}").unwrap();
            out += before;
            out += match expression {
                "'${{'" => "${{",
                "runner.temp" => temp.to_str().unwrap(),
                other => &self.values[other],
            };
            rest = after;
        }
        out + rest
    }

    /// Runs a job, and gives what it printed, or its failing step.
    fn run(&self, workflow: &Value, job: &str) -> Result<String, String> {
        let workspace = self.root.join(job);
        let temp = self.root.join(format!("{job}-temp"));
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&temp).unwrap();
        let shell = workflow["defaults"]["run"]["shell"].as_str().unwrap();
        let mut printed = String::new();
        for step in workflow["jobs"][job]["steps"].as_sequence().unwrap() {
            let with = |key: &str| PathBuf::from(self.fill(&step["with"][key], &temp));
            let uses = step["uses"].as_str().unwrap_or("");
            if uses.starts_with("actions/upload-artifact@") {
                let from = with("path");
                let kept = self.root.join("kept").join(from.file_name().unwrap());
                fs::copy(&from, kept).unwrap();
            } else if uses.starts_with("actions/download-artifact@") {
                let name = with("name");
                fs::copy(self.root.join("kept").join(&name), with("path").join(&name)).unwrap();
            } else {
                assert_eq!(uses, "", "can't do this step");
                let script = temp.join("script");
                fs::write(&script, self.fill(&step["run"], &temp)).unwrap();
                let mut words = shell.split(' ');
                let mut command = Command::new(words.next().unwrap());
                command.args(words.map(|w| w.replace("{0}", script.to_str().unwrap())));
                command.env("RUNNER_TEMP", &temp).current_dir(&workspace);
                if let Some(folder) = step["working-directory"].as_str() {
                    command.current_dir(workspace.join(folder));
                }
                if let Some(env) = step["env"].as_mapping() {
                    for (name, value) in env {
                        command.env(name.as_str().unwrap(), self.fill(value, &temp));
                    }
                }
                let ran = command.output().unwrap();
                printed += &String::from_utf8(ran.stdout).unwrap();
                if !ran.status.success() {
                    let name = step["name"].as_str().unwrap();
                    let error = String::from_utf8_lossy(&ran.stderr);
                    return Err(format!("{name}: {printed}{error}"));
                }
            }
        }
        Ok(printed)
    }
}

impl Drop for Github {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn outputs_arrive_whole() {
    let made = workflow(|p| {
        p.on_request();
        let make = p.job("make", Machine::any());
        make.run(
            "make",
            "mkdir -p 'in/my out/sub'; cd 'in/my out'; echo '#!/bin/sh\necho ran' > tool
             chmod 755 tool; ln -s ../tool sub/link; echo hidden > .hidden; echo one > ../-page",
        );
        let out = make.directory("out", "in/my out");
        let page = make.file("page", "in/-page");
        let take = p.job("take", Machine::any());
        take.run("before", "true");
        take.input(&out, "a/b").input(&page, "page");
        take.run(
            "take",
            "a/b/sub/link; readlink a/b/sub/link; cat a/b/.hidden page; ls -A a/b",
        );
    });
    let github = Github::new("outputs", &[]);
    github.run(&made, "make").unwrap();
    assert_eq!(
        github.run(&made, "take").unwrap(),
        "ran\n../tool\nhidden\none\n.hidden\nsub\ntool\n"
    );
}

#[test]
fn a_missing_output_fails_the_job() {
    let made = workflow(|p| {
        p.on_request();
        for (name, script) in [
            ("none", "true"),
            ("wrong", "mkdir page"),
            ("link", "touch real; ln -s real page"),
        ] {
            let job = p.job(name, Machine::any());
            job.run("a", script);
            job.file("page", "page");
        }
    });
    let github = Github::new("missing", &[]);
    for name in ["none", "wrong", "link"] {
        let error = github.run(&made, name).unwrap_err();
        assert!(
            error.contains("::error::The job left no file page"),
            "{error}"
        );
    }
}

#[test]
fn commands_get_exactly_the_text_they_were_given() {
    let odd = "it's $HOME `x` \"q\" ${{ github.sha }} \\ end";
    let made = workflow(|p| {
        p.on_request();
        let job = p.job("job", Machine::any());
        job.run("exec", program(["printf", "%s|", odd, "", "two\nlines"]));
        job.run(
            "env",
            sh("printf '%s|' \"$ODD\"; printf '%s' '${{ x }}'").env("ODD", odd),
        );
        job.run("strict", "echo \"$UNSET\"; echo never");
    });
    let github = Github::new("text", &[]);
    let error = github.run(&made, "job").unwrap_err();
    assert!(
        error.starts_with(&format!("strict: {odd}||two\nlines|{odd}|${{{{ x }}}}")),
        "{error}"
    );
    assert!(!error.contains("never"));
}

#[test]
fn a_run_given_the_wrong_things_stops_at_once() {
    let made = workflow(|p| {
        p.on_request();
        let count = p.integer_parameter("how-many", "").range(-1..=9).default(4);
        let token = p.secret("a-token", "");
        let job = p.job("job", Machine::any());
        job.run("a", sh("echo ran").env("N", &count).env("T", &token));
    });
    let run = |count, token| {
        let values = [("inputs.how-many", count), ("secrets.A_TOKEN", token)];
        Github::new("given", &values).run(&made, "job")
    };
    for good in ["-1", "0", "9"] {
        assert_eq!(run(good, "t").unwrap(), "ran\n");
    }
    for bad in [
        "10",
        "-2",
        "1.5",
        "",
        "a",
        "08",
        "1e1",
        "99999999999999999999",
    ] {
        let error = run(bad, "t").unwrap_err();
        let expect = format!("::error::The parameter how-many can't be {bad}\n");
        assert!(error.contains(&expect), "{error}");
    }
    let error = run("4", "").unwrap_err();
    assert!(
        error.contains("::error::The secret A_TOKEN isn't set"),
        "{error}"
    );
}
