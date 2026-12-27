//! What one attempt at a job saves, and the next goes on from, on another
//! machine. That runs in a stand-in for AWS, as its tests say.

#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
mod world;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::pipeline;
use world::{World, world};

/// A job that adds its attempt to what it has saved, and shows that.
fn adds(every: u64, then: &str) -> Value {
    let script = format!("mkdir -p at; echo $N >> at/tries; echo had $(cat at/tries); {then}");
    pipeline(|p| {
        p.on_request();
        let job = p.job("job", Machine::linux(Arch::Any));
        job.retry_failure(3).retry_after(seconds(0));
        job.cancel_grace(seconds(3));
        job.checkpoint("at", seconds(every));
        job.run("a", sh(&script).env("N", Context::Attempt));
    })
}

struct Job {
    world: World,
    run: String,
    tries: Value,
}

impl Job {
    async fn new(name: &str, pipeline: Value) -> Self {
        let world = world(&format!("checkpoints-{name}")).await;
        let run = world.submit(pipeline, &[]).await;
        world.schedule(&run).await;
        let tries = json!({ "attempt": 1, "lost": 0, "failed": 0 });
        Self { world, run, tries }
    }

    /// One attempt, on a machine of its own. Gives how it ended.
    async fn attempt(&mut self) -> String {
        let attempt = self.world.attempt(&self.run, "job", &self.tries).await;
        let (finish, next) = attempt;
        self.tries = next["tries"].clone();
        finish["status"].as_str().unwrap().into()
    }

    /// The same, but one of these happens once the log has `line`.
    async fn attempt_until(&mut self, line: &str, happens: fn(&World) -> &AtomicBool) -> String {
        let (world, run, tries) = (&self.world, &self.run, &self.tries);
        let wait = async {
            let limit = Instant::now() + Duration::from_secs(30);
            while !world.log(run, "job").await.iter().any(|l| l.contains(line)) {
                assert!(Instant::now() < limit, "it never said '{line}'");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            happens(world).store(true, Ordering::Relaxed);
        };
        let ((finish, next), ()) = tokio::join!(world.attempt(run, "job", tries), wait);
        happens(world).store(false, Ordering::Relaxed);
        self.tries = next["tries"].clone();
        finish["status"].as_str().unwrap().into()
    }

    /// What the log has that starts with this.
    async fn said(&self, start: &str) -> Vec<String> {
        let log = self.world.log(&self.run, "job").await.into_iter();
        log.filter(|l| l.starts_with(start)).collect()
    }

    fn s3(&self) -> aws_sdk_s3::Client {
        let config = aws_sdk_s3::config::Builder::from(&self.world.aws.config);
        aws_sdk_s3::Client::from_conf(config.force_path_style(true).build())
    }

    /// The attempts that saved something.
    async fn saved(&self) -> Vec<String> {
        let list = self.s3().list_objects_v2();
        let list = list.bucket(&self.world.aws.settings.bucket);
        let prefix = format!("checkpoints/{}/job/", self.run);
        let found = list.prefix(&prefix).send().await.unwrap();
        let keys = found.contents().iter().map(|o| o.key().unwrap());
        keys.map(|k| k.replace(&prefix, "").replace(".tar.zst", ""))
            .collect()
    }
}

fn notice(world: &World) -> &AtomicBool {
    &world.told.notice
}

fn at_risk(world: &World) -> &AtomicBool {
    &world.told.at_risk
}

/// Nobody saves anything after this, as when a machine just goes.
fn cut_off(world: &World) -> &AtomicBool {
    &world.told.stop
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_goes_on_after_its_machine_is_taken() {
    // The end of what it writes, as it is told to stop, is saved too.
    let then = "[ $N = 2 ] || { trap 'echo last >> at/tries; exit' TERM; sleep 60 & wait; }";
    let mut job = Job::new("notice", adds(3600, then)).await;
    assert_eq!(job.attempt_until("had 1", notice).await, "lost");
    assert_eq!(job.attempt().await, "succeeded");
    assert_eq!(job.said("had").await, ["had 1", "had 1 last 2"]);
    let came = job.said("== checkpoint came").await;
    assert!(came[0].contains("from attempt 1: 0.0 MB in"), "{came:?}");
    // One that succeeded has nothing left to save.
    assert_eq!(job.saved().await, ["1"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_job_goes_on_after_its_machine_just_goes() {
    // Only what is saved as it runs is there to go on from.
    let then = "[ $N = 4 ] || sleep 60";
    let mut job = Job::new("cut-off", adds(1, then)).await;
    assert_eq!(job.attempt_until("is saved", cut_off).await, "failed");
    // Nothing changed after that, so it was saved only once.
    assert_eq!(job.said("== checkpoint is saved").await.len(), 1);
    // Without what this one saved, the next goes on from the first.
    assert_eq!(job.attempt_until("came from", cut_off).await, "failed");
    let delete = job.s3().delete_object();
    let delete = delete.bucket(&job.world.aws.settings.bucket);
    let key = format!("checkpoints/{}/job/2.tar.zst", job.run);
    delete.key(key).send().await.unwrap();
    // One that can't be read is done without.
    assert_eq!(job.attempt_until("had 1 3", cut_off).await, "failed");
    for attempt in job.saved().await {
        let put = job.s3().put_object();
        let put = put.bucket(&job.world.aws.settings.bucket);
        let key = format!("checkpoints/{}/job/{attempt}.tar.zst", job.run);
        let put = put.key(key).body(b"nonsense".to_vec().into());
        put.send().await.unwrap();
    }
    assert_eq!(job.attempt().await, "succeeded");
    assert_eq!(job.said("had").await.last().unwrap(), "had 4");
    let said = job.said("== checkpoint starts from nothing").await;
    assert!(said[0].contains("couldn't be unpacked"), "{said:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn it_saves_early_if_its_machine_may_go() {
    let then = "until [ -e at/done ]; do sleep 0.1; [ $SECONDS -lt 12 ] || touch at/done; done";
    let mut job = Job::new("at-risk", adds(3600, then)).await;
    // It isn't told to stop.
    assert_eq!(job.attempt_until("had 1", at_risk).await, "succeeded");
    assert_eq!(job.said("== checkpoint is saved").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn files_can_change_while_they_are_saved() {
    // One that grows, and others that come and go or are replaced.
    let then = "[ $N = 1 ] || { tail -n1 at/log | grep -q . && ls at | grep -c log; exit 0; }
        end=$((SECONDS + 5)); n=0
        while [ $SECONDS -lt $end ]; do
          n=$((n + 1)); seq 2000 >> at/log; mkdir -p at/d$n; echo $n > at/d$n/new
          mv at/d$n/new at/d$n/now; echo $n > at/new; mv at/new at/now; rm -rf at/d$((n - 1))
        done; exit 1";
    let mut job = Job::new("changing", adds(1, then)).await;
    assert_eq!(job.attempt().await, "failed");
    assert_eq!(job.attempt().await, "succeeded");
    assert_eq!(job.said("== checkpoint isn't").await, [""; 0]);
    assert!(job.said("== checkpoint is saved").await.len() >= 3);
    assert_eq!(job.said("had 1").await, ["had 1", "had 1 2"]);
}
