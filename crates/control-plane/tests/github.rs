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
    let branches = (0..150).map(|n| branch(&format!("b/{n}"), &commit));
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
