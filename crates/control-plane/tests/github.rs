//! What is new on GitHub starts runs. `lifecycle.rs` says what this needs.

#[allow(dead_code, reason = "each test uses some of it")]
mod connected;
#[path = "../../github/tests/fake/mod.rs"]
mod fake;
mod stand_in;

use std::collections::BTreeSet;

use connected::{THING, connected, just_connected};
use control_plane::Limits;
use fake::{branch, pull};
use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::{LIMITS, pipeline};

fn named(name: &str, define: impl FnOnce(&Pipeline)) -> Value {
    let mut made = pipeline(define);
    made["name"] = name.into();
    made
}

fn job(p: &Pipeline, name: &str) -> Job {
    let job = p.job(name, Machine::linux(Arch::Any));
    job.timeout(minutes(10)).run("a", "true");
    job
}

/// Runs for pushes to `main`, and for pull requests.
fn ci() -> Value {
    named("ci", |p| {
        p.on_push(["main"]).on_pull_request();
        job(p, "build");
    })
}

fn set<const N: usize>(all: [&str; N]) -> BTreeSet<String> {
    all.map(String::from).into()
}

/// A pull request as GitHub has it, once it knows what the merge would be.
fn ready(number: u64, head: &str, merge: &str) -> Value {
    let mut pull = pull(number, head, Some(THING), THING);
    pull["mergeable"] = true.into();
    pull["merge_commit_sha"] = merge.into();
    pull
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_push_starts_the_pipelines_that_are_for_it() {
    let all = just_connected(LIMITS).await;
    let other = named("other", |p| {
        p.on_push(["release"]);
        job(p, "build");
    });
    let by_hand = named("by-hand", |p| {
        p.on_request();
        job(p, "build");
    });
    let pipelines = [ci(), other, by_hand];
    let old = all.commit("1", &pipelines);
    all.push("main", &old);
    all.push("release", &old);
    // What was there when it was connected isn't news.
    all.look().await;
    assert_eq!(all.started().await, []);

    let new = all.commit("2", &pipelines);
    all.push("main", &new);
    all.push("topic", &new);
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 222"]));
    let run = &all.runs().await[0];
    assert_eq!(run["project"], "github.com/someone/thing");
    assert_eq!(run["submitted_by"], "github");
    // Looking again changes nothing.
    let started = all.started().await;
    all.look().await;
    assert_eq!(all.started().await, started);

    // Two pushes between looks: the newest runs. `.pipe` is the same, so no
    // machine is needed to know what to start.
    all.commit("3", &pipelines);
    let newest = all.commit("4", &pipelines);
    all.push("main", &newest);
    all.push("release", &newest);
    all.look().await;
    let expect = [
        "ci push main 222",
        "ci push main 444",
        "other push release 444",
    ];
    assert_eq!(all.told().await, set(expect));
    let evaluated = all.started().await;
    let evaluated = evaluated.iter().filter(|(_, job)| job == "evaluate");
    assert_eq!(evaluated.count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_branch_can_go_and_come_back() {
    let all = connected(LIMITS).await;
    for (digit, expect) in [("1", 1), ("2", 2), ("1", 2)] {
        // The last is forced back to where it was, which has its results.
        let commit = all.commit(digit, &[ci()]);
        all.push("main", &commit);
        all.look().await;
        assert_eq!(all.runs().await.len(), expect);
    }
    all.github.state().branches.clear();
    all.look().await;
    all.push("main", &all.commit("3", &[ci()]));
    all.look().await;
    assert_eq!(all.runs().await.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_pull_request_runs_as_it_would_be_merged() {
    let all = connected(LIMITS).await;
    let head = all.commit("1", &[ci()]);
    all.commit("a", &[ci()]);
    // GitHub hasn't worked it out yet, and says an old one.
    let mut early = ready(5, &head, &"9".repeat(40));
    early["mergeable"] = Value::Null;
    all.pull(early);
    // Anyone can open this one.
    let mut fork = ready(6, &head, &"a".repeat(40));
    fork["head"]["repo"]["id"] = 99.into();
    all.pull(fork);
    // And this can't be merged.
    let mut clash = ready(7, &head, &"9".repeat(40));
    clash["mergeable"] = false.into();
    all.pull(clash);
    all.look().await;
    assert_eq!(all.started().await, []);

    all.pull(ready(5, &head, &"a".repeat(40)));
    all.look().await;
    assert_eq!(all.told().await, set(["ci pull_request 5 aaa"]));
    // It keeps no caches, as it isn't a branch's.
    assert_eq!(all.runs().await[0]["branch"], "");

    // Its base has moved on, which changes the merge. That isn't a push to it.
    all.commit("b", &[ci()]);
    all.pull(ready(5, &head, &"b".repeat(40)));
    all.look().await;
    assert_eq!(all.runs().await.len(), 1);

    let head = all.commit("2", &[ci()]);
    all.commit("c", &[ci()]);
    all.pull(ready(5, &head, &"c".repeat(40)));
    // This one is mended.
    all.commit("d", &[ci()]);
    all.pull(ready(7, &head, &"d".repeat(40)));
    all.look().await;
    let expect = [
        "ci pull_request 5 aaa",
        "ci pull_request 5 ccc",
        "ci pull_request 7 ddd",
    ];
    assert_eq!(all.told().await, set(expect));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn pull_requests_do_not_take_each_others_place() {
    let all = connected(LIMITS).await;
    let ci = named("ci", |p| {
        p.on_pull_request();
        let only = Concurrency::group("ci").per_branch();
        p.concurrency(only.cancel_in_progress());
        job(p, "build");
    });
    for (number, head, merge) in [(1, "1", "a"), (2, "2", "b")] {
        let head = all.commit(head, std::slice::from_ref(&ci));
        let merge = all.commit(merge, std::slice::from_ref(&ci));
        all.pull(ready(number, &head, &merge));
    }
    all.look().await;
    let runs = all.runs().await;
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run["cancelled_by"].is_null()));
    // But a push to one does take the place of its last.
    let head = all.commit("3", std::slice::from_ref(&ci));
    let merge = all.commit("c", std::slice::from_ref(&ci));
    all.pull(ready(1, &head, &merge));
    all.look().await;
    let runs = all.runs().await;
    let cancelled = runs.iter().filter(|run| run["cancelled_by"].is_string());
    let cancelled: Vec<_> = cancelled.map(|run| &run["commit"]).collect();
    assert_eq!(cancelled, [&json!("a".repeat(40))]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn conditions_see_what_happened() {
    let all = connected(LIMITS).await;
    let ci = named("ci", |p| {
        p.on_push(["main"]).on_pull_request();
        job(p, "push").when(event().equals(Event::Push));
        job(p, "pull").when(event().equals(Event::PullRequest));
        job(p, "main").when(branch_is_main());
    });
    fn branch_is_main() -> Condition {
        pipeline_api::branch().equals("main")
    }
    let commit = all.commit("1", std::slice::from_ref(&ci));
    all.commit("a", std::slice::from_ref(&ci));
    all.push("main", &commit);
    all.pull(ready(1, &commit, &"a".repeat(40)));
    all.look().await;
    for run in all.runs().await {
        let jobs = run["jobs"].as_object().unwrap().iter();
        let ran = jobs.filter(|(_, job)| job["status"] == "dispatched");
        let ran: Vec<_> = ran.map(|(name, _)| name.as_str()).collect();
        match run["event"].as_str().unwrap() {
            "push" => assert_eq!(ran, ["main", "push"]),
            _ => assert_eq!(ran, ["pull"]),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_repository_has_limits_of_its_own() {
    let all = connected(Limits { cpus: 64, ..LIMITS }).await;
    all.allow(json!({ "jobs": 2, "cpus": 8, "job_hours": 1, "leave_out": ["ci.mac"] }))
        .await;
    let ci = named("ci", |p| {
        p.on_push(["main"]);
        for name in ["a", "b", "c"] {
            job(p, name);
        }
        // Refused here, but it isn't to run here.
        let mac = p.job("mac", Machine::macos(Arch::Any));
        mac.run("a", "true");
        let after = p.job("after", Machine::linux(Arch::Any));
        after.needs(&mac).timeout(minutes(10)).run("a", "true");
    });
    let big = named("big", |p| {
        p.on_push(["main"]);
        let job = p.job("a", Machine::linux(Arch::Any).cpus(16));
        job.timeout(minutes(10)).run("a", "true");
    });
    let long = named("long", |p| {
        p.on_push(["main"]);
        job(p, "a").timeout(hours(2));
    });
    all.push("main", &all.commit("1", &[ci, big, long]));
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 111"]));
    let id = all.runs().await[0]["run"].as_str().unwrap().to_string();
    let statuses = async || {
        let run = all.run(&id).await;
        let jobs = run["jobs"].as_object().unwrap().iter();
        let jobs = jobs.map(|(name, job)| format!("{name}={}", job["status"].as_str().unwrap()));
        jobs.collect::<Vec<_>>().join(" ")
    };
    // Two at once, though a run may have three.
    let expect = "a=dispatched after=skipped b=dispatched c=pending mac=skipped";
    assert_eq!(statuses().await, expect);
    let run = all.run(&id).await;
    assert_eq!(run["left_out"], json!(["mac"]));
    assert_eq!(
        run["jobs"]["mac"]["reason"],
        "left out by the repository's settings"
    );

    // Others can use the rest of the platform meanwhile.
    let mut other = pipeline(|p| {
        p.on_request();
        job(p, "a");
    });
    other["name"] = "other".into();
    let body = json!({ "idempotency_key": "1", "pipeline": other, "commit": "0".repeat(40) });
    let event = json!({
        "routeKey": "POST /runs", "body": body.to_string(),
        "requestContext": { "authorizer": { "iam": { "userArn": "someone" } } },
    });
    let answer = all.aws.platform.handle("api", event).await.unwrap();
    let other: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    all.settle().await;
    let other = all.run(other["run"].as_str().unwrap()).await;
    assert_eq!(other["jobs"]["a"]["status"], "dispatched");

    all.end(&id, "a", "succeeded").await;
    all.settle().await;
    let expect = "a=succeeded after=skipped b=dispatched c=dispatched mac=skipped";
    assert_eq!(statuses().await, expect);
    for job in ["b", "c"] {
        all.end(&id, job, "succeeded").await;
    }
    all.settle().await;
    assert_eq!(all.run(&id).await["status"], "succeeded");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn nothing_starts_while_it_is_off_or_paused() {
    let all = connected(LIMITS).await;
    all.push("main", &all.commit("1", &[ci()]));
    all.allow(json!({ "enabled": false })).await;
    all.look().await;
    assert_eq!(all.started().await, []);
    all.allow(json!({})).await;
    all.pause(true).await;
    all.look().await;
    assert_eq!(all.started().await, []);
    // Only the newest then.
    all.push("main", &all.commit("2", &[ci()]));
    all.pause(false).await;
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 222"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn one_that_cannot_be_started_holds_up_no_other() {
    let all = connected(LIMITS).await;
    let wants_git = named("wants-git", |p| {
        p.on_push(["main"]);
        let code = p.source("code").keep_git();
        job(p, "a").input(&code, "code");
    });
    let asks = named("asks", |p| {
        p.on_push(["main"]);
        p.text_parameter("what", "Must be given");
        job(p, "a");
    });
    // GitHub hasn't got this commit's source, and this .pipe doesn't build.
    all.push("a", &"8".repeat(40));
    all.push("b", &all.commit_with("7", &[(".pipe/Cargo.toml", "wrong")]));
    // Nor has this any pipelines.
    all.push("c", &all.commit_with("6", &[("a", "a")]));
    all.push("main", &all.commit("1", &[wants_git, asks, ci()]));
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 111"]));
    let started = all.started().await;
    all.look().await;
    assert_eq!(all.started().await, started);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn what_github_cannot_say_now_is_asked_again() {
    let all = connected(LIMITS).await;
    all.push("main", &all.commit("1", &[ci()]));
    for status in [403, 502] {
        all.github.state().fails_with = Some(status);
        all.look().await;
        assert_eq!(all.started().await, []);
    }
    all.github.state().fails_with = None;
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 111"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_lost_message_only_delays_a_push() {
    let all = connected(LIMITS).await;
    all.push("main", &all.commit("1", &[ci()]));
    let drop = async |queue: &String| {
        let sqs = aws_sdk_sqs::Client::new(&all.aws.config);
        sqs.purge_queue().queue_url(queue).send().await.unwrap();
    };
    let every = json!({ "look": "everywhere" });
    all.function.handle("github", every).await.unwrap();
    drop(&all.aws.settings.looks).await;
    all.settle().await;
    assert_eq!(all.started().await, []);
    all.look().await;
    assert_eq!(all.runs().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_repository_with_many_branches_is_seen_whole() {
    let all = connected(LIMITS).await;
    let commit = all.commit("1", &[ci()]);
    let branches = (0..105).map(|n| branch(&format!("b/{n}"), &commit));
    all.github
        .state()
        .branches
        .insert(THING, branches.collect());
    all.push("main", &commit);
    all.look().await;
    assert_eq!(all.told().await, set(["ci push main 111"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn an_app_that_nobody_has_approved_does_nothing() {
    let all = just_connected(LIMITS).await;
    let secret = all.aws.settings.bucket.clone();
    let secrets = aws_sdk_secretsmanager::Client::new(&all.aws.config);
    let empty = secrets.create_secret().name(format!("{secret}-empty"));
    let empty = empty.send().await.unwrap().arn.unwrap();
    let kept = json!({ "app": 1, "slug": "a", "key": "a", "installed": null });
    let put = secrets.put_secret_value().secret_id(&secret);
    put.secret_string(kept.to_string()).send().await.unwrap();
    for key in [empty, secret] {
        let mut settings = all.aws.settings.clone();
        settings.github = Some(control_plane::GitHub {
            key,
            api: all.github.url.clone(),
            image: "ami-1".into(),
            wait: std::time::Duration::ZERO,
        });
        let function = control_plane::Platform::new(&all.aws.config, settings);
        let every = json!({ "look": "everywhere" });
        function.handle("github", every).await.unwrap();
    }
    assert_eq!(all.github.state().asked, Vec::<String>::new());
}

const SOMEONE: (&str, u64) = ("someone", 11);

/// Has `ci`, whose `test` needs `build`, and `lint` may fail.
fn three() -> Value {
    named("ci", |p| {
        p.on_push(["main"]);
        let build = job(p, "build");
        job(p, "lint").allow_failure();
        job(p, "test").needs(&build);
        job(p, "other");
    })
}

async fn with_three() -> (connected::Connected, String, String) {
    let all = connected(LIMITS).await;
    let people = [("someone", 11, "admin"), ("reader", 12, "read")];
    let people = people.map(|(name, id, may)| (name.to_string(), id, may.to_string()));
    all.github.state().people.extend(people);
    let head = all.commit("1", &[three()]);
    all.push("main", &head);
    all.look().await;
    let run = all.runs().await[0]["run"].as_str().unwrap().to_string();
    (all, head, run)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn github_shows_how_each_job_goes() {
    let (all, head, run) = with_three().await;
    let started = [
        "ci / build: in_progress, Starting a machine [Cancel]",
        "ci / lint: in_progress, Starting a machine [Cancel]",
        "ci / other: in_progress, Starting a machine [Cancel]",
        "ci / test: queued, Waiting [Cancel]",
        "pipe: success, Started ci",
    ];
    assert_eq!(all.shows(&head), started);
    // Nothing new, so nothing is said.
    let writes = || {
        let state = all.github.state();
        let writes = state.asked.iter().filter(|a| !a.starts_with("GET"));
        writes.filter(|a| a.contains("check-runs")).count()
    };
    let before = writes();
    all.look().await;
    assert_eq!(writes(), before);

    all.print(
        &run,
        "build",
        &["\u{1b}[31mno such file\u{1b}[0m", "``` @x"],
    )
    .await;
    all.end(&run, "build", "failed").await;
    all.end(&run, "lint", "failed").await;
    all.end(&run, "other", "succeeded").await;
    all.settle().await;
    let over = [
        "ci / build: failure, 'a' exited with 1 [Run again]",
        "ci / lint: neutral, Failed, which it may: 'a' exited with 1 [Run again]",
        "ci / other: success, Succeeded",
        "ci / test: skipped, build didn't succeed",
        "pipe: success, Started ci",
    ];
    assert_eq!(all.shows(&head), over);
    // One check for each, changed as it went.
    let checks = all.checks(&head);
    assert_eq!(checks.len(), 5);
    let build = checks.iter().find(|c| c["name"] == "ci / build").unwrap();
    let text = build["output"]["text"].as_str().unwrap();
    assert!(text.ends_with("````\nno such file\n``` @x\n````"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn what_could_not_be_shown_is_shown_later() {
    let (all, head, run) = with_three().await;
    all.github.state().fails_with = Some(502);
    for job in ["build", "lint", "other"] {
        all.end(&run, job, "succeeded").await;
    }
    all.settle().await;
    all.end(&run, "test", "succeeded").await;
    all.settle().await;
    // It is over, whatever GitHub does.
    assert_eq!(all.run(&run).await["status"], "succeeded");
    all.github.state().fails_with = None;
    // Even while nothing new may start.
    all.pause(true).await;
    all.look().await;
    let shows = all.shows(&head);
    assert!(shows.iter().all(|s| s.contains(": success, ")), "{shows:?}");
    assert_eq!(all.checks(&head).len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_check_that_was_made_and_not_noted_is_used() {
    let (all, head, run) = with_three().await;
    all.forget(&format!("COMMIT#{head}#{run}")).await;
    all.end(&run, "other", "succeeded").await;
    all.settle().await;
    assert_eq!(all.checks(&head).len(), 5);
    assert!(
        all.shows(&head)
            .contains(&"ci / other: success, Succeeded".to_string())
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_button_runs_a_job_again_with_what_waited_for_it() {
    let (all, head, run) = with_three().await;
    all.end(&run, "build", "failed").await;
    all.end(&run, "lint", "failed").await;
    all.end(&run, "other", "succeeded").await;
    all.settle().await;
    assert_eq!(all.run(&run).await["status"], "failed");

    // Nobody who can't push can do that, nor someone who took a name over.
    all.press(&head, "ci / build", ("reader", 12));
    all.press(&head, "ci / build", ("nobody", 13));
    all.press(&head, "ci / build", ("someone", 99));
    all.look().await;
    assert_eq!(all.run(&run).await["status"], "failed");

    all.press(&head, "ci / build", SOMEONE);
    all.look().await;
    let again = [
        "ci / build: in_progress, Starting a machine [Cancel]",
        "ci / lint: neutral, Failed, which it may: 'a' exited with 1 [Run again]",
        "ci / other: success, Succeeded",
        "ci / test: queued, Waiting [Cancel]",
        "pipe: success, Started ci",
    ];
    assert_eq!(all.shows(&head), again);
    let of_build = async || {
        let started = all.started().await;
        started.iter().filter(|(_, job)| job == "build").count()
    };
    assert_eq!(of_build().await, 2);
    // It was pressed once, however often it's found on record.
    all.end(&run, "build", "failed").await;
    all.settle().await;
    all.look().await;
    assert_eq!(of_build().await, 2);

    all.press(&head, "ci / build", SOMEONE);
    all.look().await;
    assert_eq!(of_build().await, 3);
    all.end(&run, "build", "succeeded").await;
    all.settle().await;
    all.end(&run, "test", "succeeded").await;
    all.settle().await;
    assert_eq!(all.run(&run).await["status"], "succeeded");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_button_cancels_one_job() {
    let (all, head, run) = with_three().await;
    all.press(&head, "ci / test", SOMEONE);
    all.press(&head, "ci / build", SOMEONE);
    all.look().await;
    let shows = all.shows(&head);
    let by = "stopped by someone on GitHub";
    assert_eq!(shows[0], "ci / build: in_progress, Stopping");
    assert_eq!(shows[3], format!("ci / test: cancelled, {by} [Run again]"));
    // Its worker stops, which it says as a failure.
    all.end(&run, "build", "failed").await;
    all.settle().await;
    let shows = all.shows(&head);
    assert_eq!(shows[0], format!("ci / build: cancelled, {by} [Run again]"));
    // The others go on.
    assert_eq!(
        shows[2],
        "ci / other: in_progress, Starting a machine [Cancel]"
    );
    for job in ["lint", "other"] {
        all.end(&run, job, "succeeded").await;
    }
    all.settle().await;
    let status = all.run(&run).await["status"].clone();
    assert!(status != "active" && status != "succeeded", "{status}");

    // `test` needs `build`, so both run.
    all.press(&head, "ci / test", SOMEONE);
    all.look().await;
    for job in ["build", "test"] {
        all.end(&run, job, "succeeded").await;
        all.settle().await;
    }
    assert_eq!(all.run(&run).await["status"], "succeeded");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn re_run_is_for_all_that_did_not_succeed() {
    let (all, head, run) = with_three().await;
    all.end(&run, "build", "failed").await;
    all.end(&run, "lint", "failed").await;
    all.end(&run, "other", "succeeded").await;
    all.settle().await;
    all.rerun(&head, ("reader", 12));
    all.look().await;
    assert_eq!(all.run(&run).await["status"], "failed");
    all.rerun(&head, SOMEONE);
    all.look().await;
    let jobs = all.run(&run).await["jobs"].clone();
    let status = |job: &str| jobs[job]["status"].as_str().unwrap().to_string();
    let now = ["build", "lint", "test", "other"].map(status);
    assert_eq!(now, ["dispatched", "dispatched", "pending", "succeeded"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_late_word_of_an_old_attempt_changes_nothing() {
    let (all, head, run) = with_three().await;
    for job in ["build", "lint", "other"] {
        all.end(&run, job, "failed").await;
    }
    all.settle().await;
    all.attempted(&run, "build", 1).await;
    all.press(&head, "ci / build", SOMEONE);
    all.look().await;
    let event = |attempt: u64| {
        let input = json!({
            "run": run, "job": "build", "timeout": 60,
            "tries": { "attempt": attempt, "lost": 0, "failed": 0 },
        });
        json!({
            "source": "aws.states",
            "detail": { "status": "FAILED", "input": input.to_string() },
        })
    };
    let status = async || all.run(&run).await["jobs"]["build"]["status"].clone();
    all.aws.platform.handle("recorder", event(1)).await.unwrap();
    assert_eq!(status().await, "dispatched");
    // But that of the one that is there does.
    all.aws.platform.handle("recorder", event(2)).await.unwrap();
    assert_eq!(status().await, "failed");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn github_says_why_nothing_started() {
    let all = connected(LIMITS).await;
    let people = ("someone".to_string(), 11, "write".to_string());
    all.github.state().people.push(people);
    let big = named("big", |p| {
        p.on_push(["main"]);
        let job = p.job("a", Machine::linux(Arch::Any).cpus(16));
        job.timeout(hours(9)).run("a", "true");
    });
    let refused = all.commit("1", &[big]);
    let broken = all.commit_with("2", &[(".pipe/Cargo.toml", "wrong")]);
    let without = all.commit_with("3", &[("a", "a")]);
    let other = all.commit("4", &[three()]);
    all.push("main", &refused);
    all.push("broken", &broken);
    all.push("without", &without);
    all.push("other", &other);
    all.look().await;
    let shows = all.shows(&refused);
    assert!(shows[0].starts_with("pipe: failure, big: "), "{shows:?}");
    let expect = "pipe: failure, can't tell which pipelines there are: \
                  'a' exited with 1 [Run again]";
    assert_eq!(all.shows(&broken), [expect]);
    assert_eq!(all.shows(&without), Vec::<String>::new());

    // It may have been the network, so it can be tried again.
    let evaluations = async || {
        let started = all.started().await;
        started.iter().filter(|(_, job)| job == "evaluate").count()
    };
    let before = evaluations().await;
    all.press(&broken, "pipe", SOMEONE);
    all.look().await;
    assert_eq!(evaluations().await, before + 1);
    assert_eq!(all.shows(&broken), [expect]);

    // Once more is allowed, asking again starts it.
    all.allow(json!({ "cpus": 16, "job_hours": 24 })).await;
    all.rerun(&refused, SOMEONE);
    all.look().await;
    assert_eq!(all.shows(&refused).len(), 2, "{:?}", all.shows(&refused));
}

fn pushed(name: &str) -> Value {
    json!({ "ref": name, "repository": { "id": THING } })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_webhook_takes_the_wait_away() {
    let all = connected(LIMITS).await;
    let people = ("someone".to_string(), 11, "write".to_string());
    all.github.state().people.push(people);
    let head = all.commit("1", &[three()]);
    all.push("main", &head);
    let status = all.call("push", "a", &pushed("refs/heads/main")).await;
    assert_eq!(status, 202);
    // Nobody has looked by the clock.
    all.settle().await;
    assert_eq!(all.told().await, set(["ci push main 111"]));

    let head = all.commit("2", &[ci()]);
    all.commit("a", &[ci()]);
    all.pull(ready(5, &head, &"a".repeat(40)));
    let opened = json!({ "action": "opened", "repository": { "id": THING } });
    assert_eq!(all.call("pull_request", "b", &opened).await, 202);
    all.settle().await;
    assert_eq!(all.runs().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_press_counts_once_whichever_way_it_comes() {
    let (all, head, run) = with_three().await;
    for job in ["build", "lint", "other"] {
        all.end(&run, job, "failed").await;
    }
    all.settle().await;
    // GitHub has it on record, and sends it twice.
    all.press(&head, "ci / build", SOMEONE);
    let sent = all.github.state().deliveries[0].clone();
    let (id, payload) = (sent["guid"].as_str().unwrap(), &sent["request"]["payload"]);
    for _ in 0..2 {
        assert_eq!(all.call("check_run", id, payload).await, 202);
    }
    all.settle().await;
    assert_eq!(all.run(&run).await["jobs"]["build"]["status"], "dispatched");
    all.end(&run, "build", "failed").await;
    all.settle().await;
    all.look().await;
    assert_eq!(all.run(&run).await["jobs"]["build"]["status"], "failed");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_what_github_signed_is_believed() {
    let all = connected(LIMITS).await;
    all.push("main", &all.commit("1", &[ci()]));
    let body = pushed("refs/heads/main").to_string();
    let good = connected::signed(connected::SIGNED_WITH, "push", "a", &body);
    let with = |change: fn(&mut Value)| {
        let mut event = good.clone();
        change(&mut event);
        event
    };
    for wrong in [
        connected::signed("something else", "push", "a", &body),
        connected::signed("", "push", "a", &body),
        with(|e| e["body"] = pushed("refs/heads/other").to_string().into()),
        with(|e| e["headers"]["x-hub-signature-256"] = "sha256=00".into()),
        with(|e| e["headers"] = json!({})),
        json!({}),
    ] {
        assert_eq!(all.call_with(wrong).await, 401);
    }
    // Signed, but nothing that could be new.
    for (event, payload) in [
        ("ping", json!({ "zen": "x" })),
        ("push", pushed("refs/tags/v1")),
        (
            "check_run",
            json!({ "action": "created", "repository": { "id": THING } }),
        ),
        (
            "check_suite",
            json!({ "action": "requested", "repository": { "id": THING } }),
        ),
        (
            "pull_request",
            json!({ "action": "labeled", "repository": { "id": THING } }),
        ),
        ("push", json!({ "ref": "refs/heads/main" })),
    ] {
        assert_eq!(all.call(event, "a", &payload).await, 200, "{event}");
    }
    let not_json = connected::signed(connected::SIGNED_WITH, "push", "a", "{");
    assert_eq!(all.call_with(not_json).await, 400);
    all.settle().await;
    assert_eq!(all.started().await, []);

    // One that isn't ours is passed on, and then left.
    let other = json!({ "ref": "refs/heads/main", "repository": { "id": 99 } });
    assert_eq!(all.call("push", "a", &other).await, 202);
    all.settle().await;
    assert_eq!(all.started().await, []);

    // API Gateway writes some bodies in Base64.
    use base64::Engine;
    let mut event = good.clone();
    event["body"] = base64::engine::general_purpose::STANDARD
        .encode(&body)
        .into();
    event["isBase64Encoded"] = true.into();
    assert_eq!(all.call_with(event).await, 202);
    all.settle().await;
    assert_eq!(all.runs().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn without_a_secret_nobody_can_sign() {
    let all = just_connected(LIMITS).await;
    let secrets = aws_sdk_secretsmanager::Client::new(&all.aws.config);
    let name = format!("{}-none", all.aws.settings.bucket);
    let secret = secrets.create_secret().name(name).send().await.unwrap();
    let mut settings = all.aws.settings.clone();
    settings.hook_secret = secret.arn.unwrap();
    let hook = control_plane::Platform::new(&all.aws.config, settings);
    let body = pushed("refs/heads/main").to_string();
    let event = connected::signed("", "push", "a", &body);
    let status = async |event: &Value| {
        let answer = hook.handle("hook", event.clone()).await.unwrap();
        answer["statusCode"].as_u64().unwrap()
    };
    assert_eq!(status(&event).await, 503);

    // That isn't remembered for long, nor is a secret that has been replaced.
    for (n, new) in ["one", "two"].iter().enumerate() {
        let put = secrets.put_secret_value();
        let put = put.secret_id(format!("{}-none", all.aws.settings.bucket));
        put.secret_string(*new).send().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
        let event = connected::signed(new, "push", "a", &body);
        assert_eq!(status(&event).await, 202, "{n}");
    }
    let old = connected::signed("one", "push", "a", &body);
    assert_eq!(status(&old).await, 401);
}

/// One whose second job asks for a secret.
fn publishes() -> Value {
    named("ci", |p| {
        p.on_push(["main", "side"]).on_pull_request().on_request();
        let key = p.secret("deploy-key", "Lets it publish");
        let build = job(p, "build");
        let publish = job(p, "publish");
        publish.needs(&build);
        publish.run("b", sh("true").env("KEY", &key));
        job(p, "after").needs(&publish);
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_the_default_branch_gets_secrets() {
    let all = connected(LIMITS).await;
    let commits = ["1", "2", "3"].map(|n| all.commit(n, &[publishes()]));
    all.push("main", &commits[0]);
    all.push("side", &commits[1]);
    let pull = ready(9, &"4".repeat(40), &commits[2]);
    all.pull(pull);
    all.look().await;
    let runs = all.runs().await;
    assert_eq!(runs.len(), 3);
    for run in runs {
        let id = run["run"].as_str().unwrap();
        all.end(id, "build", "succeeded").await;
        all.settle().await;
        let run = all.run(id).await;
        let publish = &run["jobs"]["publish"];
        if run["commit"] == commits[0] {
            assert_eq!(publish["status"], "dispatched", "{run}");
            continue;
        }
        // It had no machine, and nothing goes on after it.
        assert_eq!(publish["status"], "failed", "{run}");
        let why = publish["reason"].as_str().unwrap();
        assert!(why.contains("default branch"), "{why}");
        assert_eq!(run["jobs"]["after"]["status"], "skipped");
        assert_eq!(run["status"], "failed");
        let started = all.started().await;
        assert!(!started.contains(&(id.to_string(), "publish".into())));
    }
    let shown = all.shows(&"4".repeat(40)).join("\n");
    assert!(shown.contains("publish (pull request): failure"), "{shown}");
}
