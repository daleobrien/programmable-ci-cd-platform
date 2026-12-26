//! Caches, from one job's machine to another's, by way of the control plane.
//! That runs in a stand-in for AWS, as its tests say.

#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
mod world;

use std::fs;

use executor_local::archive;
use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::pipeline;
use world::{World, world};

/// A job that adds a line to its cache and prints how many there are.
fn counts(end: &str) -> Value {
    let script = format!("mkdir -p code/kept; echo x >> code/kept/n; echo $(cat code/kept/n){end}");
    pipeline(|p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.input(&p.source("code"), "code");
        let cache = DependencyCache::new().workspace_path("code/kept");
        job.cache("kept", cache.key_file("code/key"));
        job.run("a", &script);
    })
}

struct Counter {
    world: World,
    runs: u32,
}

impl Counter {
    async fn new(name: &str) -> Self {
        let world = world(&format!("caches-{name}")).await;
        Self { world, runs: 0 }
    }

    /// Runs the job on a new machine. Gives how many lines there were, and
    /// what the log says of the cache.
    async fn run(&mut self, pipeline: Value, key: &str, with: Value) -> (usize, String) {
        self.runs += 1;
        let mut all = json!({
            "idempotency_key": self.runs.to_string(),
            "project": "example.com/a/b",
        });
        let (into, from) = (all.as_object_mut().unwrap(), with.as_object().unwrap());
        into.extend(from.clone());
        let world = &self.world;
        let run = world.submit_with(pipeline, &[("key", key)], all).await;
        world.work(&run, "job").await;
        let log = world.log(&run, "job").await;
        let count = log.iter().find(|l| l.starts_with('x')).expect("it ran");
        let count = count.matches('x').count();
        let said = log.into_iter().filter(|l| l.contains("cache"));
        (count, said.collect::<Vec<_>>().join("\n"))
    }

    async fn count(&mut self, with: Value) -> usize {
        self.run(counts(""), "1", with).await.0
    }

    /// The one cache there is, by its key in the bucket.
    async fn only(&self) -> (aws_sdk_s3::Client, String) {
        let config = aws_sdk_s3::config::Builder::from(&self.world.aws.config);
        let s3 = aws_sdk_s3::Client::from_conf(config.force_path_style(true).build());
        let list = s3.list_objects_v2().bucket(&self.world.aws.settings.bucket);
        let found = list.prefix("caches/").send().await.unwrap();
        assert_eq!(found.contents().len(), 1);
        let key = found.contents()[0].key().unwrap().to_string();
        (s3, key)
    }

    async fn replace(&self, bytes: Vec<u8>) {
        let (s3, key) = self.only().await;
        let put = s3.put_object().bucket(&self.world.aws.settings.bucket);
        put.key(key).body(bytes.into()).send().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_cache_goes_from_machine_to_machine() {
    let mut counter = Counter::new("machines").await;
    let (count, said) = counter.run(counts(""), "1", json!({})).await;
    assert_eq!(count, 1);
    assert!(
        said.contains("'kept' starts empty: there is none"),
        "{said}"
    );
    assert!(said.contains("'kept' is kept: 0.0 MB in "), "{said}");
    // What a job that fails has built is worth keeping too.
    let (count, said) = counter.run(counts("; exit 1"), "1", json!({})).await;
    assert_eq!(count, 2);
    assert!(
        said.contains("'kept' came from 'main': 0.0 MB in"),
        "{said}"
    );
    assert_eq!(counter.count(json!({})).await, 3);
    // Its key file says when to start again.
    assert_eq!(counter.run(counts(""), "2", json!({})).await.0, 1);
    // Asked to do without, a run still leaves one for the next.
    let without = json!({ "use_caches": false });
    assert_eq!(counter.count(without).await, 1);
    assert_eq!(counter.count(json!({})).await, 2);
}

/// A job with two caches, which does something with them.
fn two_caches(does: &str) -> Value {
    let script = format!("mkdir -p code/one code/two; {does}; echo x");
    pipeline(|p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.input(&p.source("code"), "code");
        for name in ["one", "two"] {
            let cache = DependencyCache::new().workspace_path(&format!("code/{name}"));
            job.cache(name, cache.key_file("code/key"));
        }
        job.run("a", &script);
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_what_changed_is_sent() {
    let mut counter = Counter::new("same").await;
    let make = "echo a > code/one/a; echo b > code/two/b; echo c > code/two/.rustc_info.json";
    let sent = async |counter: &mut Counter, does: &str| {
        let said = counter.run(two_caches(does), "1", json!({})).await.1;
        let count = |what: &str| said.matches(what).count();
        let (sent, same) = (count("is kept: "), count("is as it came"));
        assert_eq!(sent + same, 2, "{said}");
        sent
    };
    assert_eq!(sent(&mut counter, make).await, 2);
    let rewritten = "cat code/one/a code/two/b; echo d > code/two/.rustc_info.json";
    assert_eq!(sent(&mut counter, rewritten).await, 0);
    // They go together, or the next job couldn't tell what is old. What is
    // written again counts, even if it says the same, as Make goes by times.
    for change in [
        "echo a > code/one/a",
        "echo new > code/two/new",
        "rm code/two/new",
        "chmod +x code/two/b",
        "mkdir code/one/empty",
    ] {
        assert_eq!(sent(&mut counter, change).await, 2, "{change}");
        assert_eq!(sent(&mut counter, "true").await, 0, "after {change}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_branch_cannot_change_what_main_reads() {
    let mut counter = Counter::new("branches").await;
    let on = |branch: &str| json!({ "branch": branch });
    assert_eq!(counter.count(on("one")).await, 1);
    assert_eq!(counter.count(on("main")).await, 1);
    assert_eq!(counter.count(on("main")).await, 2);
    // A new branch starts with main's, and goes on with its own.
    assert_eq!(counter.count(on("two")).await, 3);
    assert_eq!(counter.count(on("two")).await, 4);
    assert_eq!(counter.count(on("one")).await, 2);
    assert_eq!(counter.count(on("main")).await, 3);
    // With no branch, it can only read.
    assert_eq!(counter.count(on("")).await, 4);
    assert_eq!(counter.count(on("")).await, 4);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn projects_are_apart_and_uncommitted_changes_leave_nothing() {
    let mut counter = Counter::new("projects").await;
    assert_eq!(counter.count(json!({})).await, 1);
    let other = json!({ "project": "example.com/a/c" });
    assert_eq!(counter.count(other).await, 1);
    let changed = json!({ "uncommitted": true });
    let (count, said) = counter.run(counts(""), "1", changed).await;
    assert_eq!(count, 2);
    assert!(said.contains("aren't kept: it has uncommitted"), "{said}");
    assert_eq!(counter.count(json!({})).await, 2);
    // Nobody can say which of these belong together.
    let nameless = json!({ "project": "" });
    assert_eq!(counter.count(nameless.clone()).await, 1);
    assert_eq!(counter.count(nameless).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_bad_or_old_cache_is_done_without() {
    let mut counter = Counter::new("bad").await;
    assert_eq!(counter.count(json!({})).await, 1);
    let (s3, key) = counter.only().await;
    let get = s3.get_object().bucket(&counter.world.aws.settings.bucket);
    let good = get.key(key).send().await.unwrap().body.collect().await;
    let good = good.unwrap().into_bytes().to_vec();

    let half = good[..good.len() / 2].to_vec();
    for bad in [b"nonsense".to_vec(), Vec::new(), half] {
        counter.replace(bad).await;
        let (count, said) = counter.run(counts(""), "1", json!({})).await;
        assert_eq!(count, 1);
        assert!(said.contains("couldn't be brought"), "{said}");
    }

    let folder = counter.world.folder.join("old");
    let file = counter.world.folder.join("old.tar.zst");
    fs::write(&file, &good).unwrap();
    archive::unpack_cache(&file, &folder).unwrap();
    let times = fs::read_to_string(folder.join("times")).unwrap();
    let begun = times.lines().nth(1).unwrap();
    fs::write(folder.join("times"), times.replace(begun, "begun 1000")).unwrap();
    archive::pack_cache(&folder, &file).unwrap();
    counter.replace(fs::read(&file).unwrap()).await;
    let (count, said) = counter.run(counts(""), "1", json!({})).await;
    assert_eq!(count, 1);
    assert!(said.contains("grown for 7 days"), "{said}");
    assert_eq!(counter.count(json!({})).await, 2);
}
