//! Whole jobs, from a machine's secret to its result, against the control
//! plane's own code. That runs in a stand-in for AWS, as its tests say.

#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
mod world;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use pipeline_api::*;
use serde_json::json;
use stand_in::pipeline;
use world::world;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn files_and_logs_go_from_job_to_job() {
    let world = world("files").await;
    let one = pipeline(|p| {
        p.on_request();
        let code = p.source("code");
        let make = p.job("make", Machine::linux(Arch::Any));
        make.input(&code, "code");
        make.run("build", sh("cat code/src/main; mkdir -p site/a; echo x > site/a/b; chmod 750 site/a/b; ln -s a/b site/link").env("RUN", Context::RunId));
        let site = make.directory("site", "site");
        let take = p.job("take", Machine::linux(Arch::Any));
        take.input(&site, "in");
        take.run(
            "look",
            sh("readlink in/link; cat in/link; [ -x in/a/b ]; echo; echo \"$N é\"")
                .env("N", Context::Attempt),
        );
    });
    let run = &world.submit(one, &[("src/main", "hello\n")]).await;
    let succeeded = json!({ "status": "succeeded", "reason": "" });
    assert_eq!(world.work(run, "make").await, succeeded);
    let log = world.log(run, "make").await;
    assert!(log[0].starts_with("== inputs took"), "{log:?}");
    assert_eq!(log[1..], ["== build", "hello"]);
    assert_eq!(world.work(run, "take").await, succeeded);
    let log = world.log(run, "take").await;
    assert_eq!(log[1..], ["== look", "a/b", "x", " ", "1 é"]);

    // And whoever asked for the run can have them.
    let path = json!({ "run": run, "job": "make", "output": "site" });
    let route = "GET /runs/{run}/jobs/{job}/outputs/{output}";
    let link = world.api(route, path, json!({})).await;
    assert!(link["url"].as_str().unwrap().contains("site.tar.gz"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_failure_says_why() {
    let world = world("failure").await;
    let one = pipeline(|p| {
        p.on_request();
        let wrong = p.job("wrong", Machine::linux(Arch::Any));
        wrong.run("a", "for i in $(seq 12000); do echo $i; done; exit 3");
        let missing = p.job("missing", Machine::linux(Arch::Any));
        missing.run("a", "true");
        missing.file("page", "page.txt");
    });
    let run = &world.submit(one, &[]).await;
    let failed = json!({ "status": "failed", "reason": "'a' exited with 3" });
    assert_eq!(world.work(run, "wrong").await, failed);
    let ended = world.work(run, "missing").await;
    assert_eq!(ended["status"], "broken");
    assert_eq!(ended["reason"], "left no file 'page.txt' for output 'page'");
    // More than goes in one batch.
    let get = aws_sdk_cloudwatchlogs::Client::new(&world.aws.config).filter_log_events();
    let get = get.log_group_name(&world.aws.settings.job_logs);
    let get = get.log_stream_names(format!("{run}/wrong"));
    let mut pages = get.into_paginator().send();
    let mut lines = Vec::new();
    while let Some(page) = pages.next().await {
        let events = page.unwrap().events.unwrap_or_default().into_iter();
        lines.extend(events.map(|e| e.message.unwrap()));
    }
    assert_eq!(
        lines.iter().filter(|l| l.parse::<u32>().is_ok()).count(),
        12000
    );
    assert_eq!(lines.last().unwrap(), "== 'a' exited with 3");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_stops_when_told_or_when_its_machine_is_going() {
    let world = world("stop").await;
    let one = pipeline(|p| {
        p.on_request();
        for name in ["stopped", "taken"] {
            p.job(name, Machine::linux(Arch::Any)).run("a", "sleep 60");
        }
    });
    let run = &world.submit(one, &[]).await;
    let began = Instant::now();
    world.told.stop.store(true, Ordering::Relaxed);
    assert_eq!(world.work(run, "stopped").await["status"], "failed");
    world.told.stop.store(false, Ordering::Relaxed);
    world.told.notice.store(true, Ordering::Relaxed);
    let ended = world.work(run, "taken").await;
    assert_eq!(ended["status"], "lost");
    assert_eq!(ended["reason"], "AWS took its machine back");
    assert!(began.elapsed() < Duration::from_secs(20));
}

/// Says that GitHub started a run, and whether of the default branch.
async fn from_github(world: &world::World, run: &str, repository: u64, trusted: bool) {
    use aws_sdk_dynamodb::types::AttributeValue::S;
    let origin = json!({
        "repository": repository, "head": "0".repeat(40), "event": "push",
        "pull_request": null, "trusted": trusted,
    });
    let update = aws_sdk_dynamodb::Client::new(&world.aws.config).update_item();
    let update = update.table_name(&world.aws.settings.table);
    let update = update.key("pk", S(format!("RUN#{run}")));
    let update = update.key("sk", S("RUN".into()));
    let update = update.update_expression("SET origin = :o");
    let update = update.expression_attribute_values(":o", S(origin.to_string()));
    update.send().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_gets_only_the_secrets_that_it_names() {
    let world = world("secrets").await;
    // Other tests share the stand-in, and this repository is only here.
    let secrets = aws_sdk_secretsmanager::Client::new(&world.aws.config);
    for (name, value) in [
        ("pipe/7001/key", "first-line\nfirst-line-and-more"),
        ("pipe/7001/other", "not-for-this-job"),
        ("pipe/7002/key", "of-another-repository"),
    ] {
        let create = secrets.create_secret().name(name);
        create.secret_string(value).send().await.unwrap();
    }
    let one = pipeline(|p| {
        p.on_request();
        let key = p.secret("key", "What it needs");
        let other = p.secret("other", "For another job");
        let missing = p.secret("missing", "Nobody gave it");
        let uses = p.job("uses", Machine::linux(Arch::Any));
        uses.run(
            "a",
            sh("[ ${#KEY} = 30 ]; echo \"it is $KEY\"; env").env("KEY", &key),
        );
        uses.run("b", "[ -z \"${KEY-}\" ]; echo nothing here");
        let later = p.job("later", Machine::linux(Arch::Any));
        later.run("a", sh("true").env("KEY", &other));
        let none = p.job("none", Machine::linux(Arch::Any));
        none.run("a", sh("true").env("KEY", &missing));
    });
    let run = &world.submit(one, &[]).await;
    from_github(&world, run, 7001, true).await;
    let ended = world.work(run, "uses").await;
    let log = world.log(run, "uses").await.join("\n");
    assert_eq!(ended["status"], "succeeded", "{log}");
    assert!(log.contains("it is ***\n***"), "{log}");
    for secret in ["first-line", "and-more", "not-for-this-job", "of-another"] {
        assert!(!log.contains(secret), "{log}");
    }
    let ended = world.work(run, "none").await;
    assert_eq!(ended["status"], "broken");
    let why = ended["reason"].as_str().unwrap();
    assert!(why.contains("secret 'missing'"), "{why}");

    // It was let in, and is still given nothing if the run isn't trusted.
    world.schedule(run).await;
    from_github(&world, run, 7001, false).await;
    let first = json!({ "attempt": 1, "lost": 0, "failed": 0 });
    let ended = world.attempt(run, "later", &first).await.0;
    assert_eq!(ended["status"], "broken");
    let why = ended["reason"].as_str().unwrap();
    assert!(why.contains("default branch"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_that_only_says_it_is_of_main_gets_no_secrets() {
    let world = world("claims").await;
    let one = pipeline(|p| {
        p.on_request();
        let key = p.secret("key", "What it needs");
        p.job("uses", Machine::linux(Arch::Any))
            .run("a", sh("true").env("KEY", &key));
    });
    let with = json!({ "project": "github.com/someone/thing", "branch": "main" });
    let run = &world.submit_with(one, &[], with).await;
    world.schedule(run).await;
    let there = world
        .api("GET /runs/{run}", json!({ "run": run }), json!({}))
        .await;
    assert_eq!(there["jobs"]["uses"]["status"], "failed", "{there}");
    assert_eq!(there["status"], "failed");
}
