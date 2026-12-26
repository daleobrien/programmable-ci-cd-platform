//! Which pipelines a commit has, from GitHub to a machine and back. All of it
//! is real but GitHub, and AWS, as `jobs.rs` says.

#[path = "../../github/tests/fake/mod.rs"]
mod fake;
#[path = "../../control-plane/tests/stand_in/mod.rs"]
mod stand_in;
#[allow(dead_code, reason = "each test uses some of it")]
mod world;

use control_plane::Platform;
use fake::{APP, GitHub, INSTALLATION, archive};
use pipeline_api::{Arch, Machine};
use serde_json::{Value, json};
use world::World;

struct Connected {
    world: World,
    github: GitHub,
    /// The function that has the App's key.
    function: Platform,
}

async fn connected(name: &str) -> Connected {
    let world = world::world(name).await;
    let github = GitHub::new();
    let kept = json!({
        "app": APP, "slug": "pipe-someone", "key": github.key,
        "installed": {
            "id": INSTALLATION,
            "repositories": [{ "id": 1, "full_name": "someone/thing" }],
        },
    });
    let secrets = aws_sdk_secretsmanager::Client::new(&world.aws.config);
    let secret = secrets.create_secret().name(&world.aws.settings.bucket);
    let secret = secret.secret_string(kept.to_string()).send().await.unwrap();
    let mut settings = world.aws.settings.clone();
    // It has no leave to start one.
    settings.machines = None;
    settings.github = Some(control_plane::GitHub {
        key: secret.arn.unwrap(),
        api: github.url.clone(),
        image: "ami-1".into(),
        wait: std::time::Duration::from_millis(10),
    });
    let function = Platform::new(&world.aws.config, settings);
    Connected {
        world,
        github,
        function,
    }
}

impl Connected {
    /// A commit named with one digit, with these files.
    fn commit(&self, digit: &str, files: &[(&str, &str)]) -> String {
        let commit = digit.repeat(40);
        let mut state = self.github.state();
        state
            .sources
            .insert(commit.clone(), archive(&commit, files));
        commit
    }

    async fn try_ask(&self, repository: &str, commit: &str) -> Result<Value, String> {
        let event = json!({ "repository": repository, "commit": commit });
        let answer = self.function.handle("github", event).await;
        answer.map_err(|e| e.to_string())
    }

    async fn ask(&self, commit: &str) -> Value {
        self.try_ask("someone/thing", commit).await.unwrap()
    }

    /// Has a machine do the run that the answer waits for.
    async fn evaluate(&self, answer: &Value) -> Value {
        assert_eq!(answer["state"], "waiting", "{answer}");
        let run = answer["run"].as_str().unwrap();
        let ended = self.world.work(run, "evaluate").await;
        self.world.schedule(run).await;
        ended
    }

    /// Deletes what is kept under a prefix, and gives how much that was.
    async fn forget(&self, prefix: &str) -> usize {
        let s3 = aws_sdk_s3::config::Builder::from(&self.world.aws.config).force_path_style(true);
        let s3 = aws_sdk_s3::Client::from_conf(s3.build());
        let bucket = &self.world.aws.settings.bucket;
        let list = s3.list_objects_v2().bucket(bucket).prefix(prefix);
        let list = list.send().await.unwrap();
        for object in list.contents() {
            let delete = s3.delete_object().bucket(bucket);
            delete.key(object.key().unwrap()).send().await.unwrap();
        }
        list.contents().len()
    }
}

/// A pipeline crate that needs nothing from the internet. Each has its own
/// name, as tests can share Cargo's target folder.
fn pipe(name: &str, main: &str) -> [(&'static str, String); 3] {
    let package = format!("name = \"{name}\"\nversion = \"0.0.0\"\n");
    [
        (
            ".pipe/Cargo.toml",
            format!("[package]\n{package}edition = \"2024\"\n[workspace]\n"),
        ),
        (
            ".pipe/Cargo.lock",
            format!("version = 4\n\n[[package]]\n{package}"),
        ),
        (".pipe/src/main.rs", main.into()),
    ]
}

fn with<'a>(pipe: &'a [(&str, String)], more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let pipe = pipe.iter().map(|(path, text)| (*path, text.as_str()));
    pipe.chain(more.iter().copied()).collect()
}

fn writes(what: &Value) -> String {
    format!(
        r####"fn main() {{
    // Nothing but what it is meant to have.
    assert!(!std::path::Path::new("../a.txt").exists());
    assert_eq!(std::env::vars().filter(|(name, _)| !name.starts_with("__CF")).count(), 1);
    std::fs::write(std::env::var("PIPE_OUTPUT").unwrap(), r###"{what}"###).unwrap();
}}"####
    )
}

fn evaluation(mistakes: Value) -> Value {
    let document = stand_in::pipeline(|p| {
        p.on_request();
        p.job("job", Machine::linux(Arch::Any)).run("a", "true");
    });
    json!({
        "format": pipeline_api::FORMAT,
        "pipelines": [{ "name": "test", "mistakes": mistakes, "document": document }],
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_machine_works_out_the_pipelines_once() {
    let all = connected("evaluate").await;
    let pipe = pipe("pipe-test-known", &writes(&evaluation(json!([]))));
    let one = all.commit("1", &with(&pipe, &[("a.txt", "one")]));
    let waiting = all.ask(&one).await;
    // However often it's asked, there is one run.
    assert_eq!(all.ask(&one).await, waiting);
    let ended = all.evaluate(&waiting).await;
    let run = waiting["run"].as_str().unwrap();
    let log = all.world.log(run, "evaluate").await;
    assert_eq!(ended["status"], "succeeded", "{log:#?}");
    let known = all.ask(&one).await;
    assert_eq!(known["state"], "known", "{known}");
    assert_eq!(known["pipelines"], json!(["test"]));

    // The source is there, and wasn't fetched again.
    let source = known["source"].as_str().unwrap();
    assert_eq!(all.forget(&format!("sources/{source}")).await, 1);
    let fetched = |all: &Connected| {
        let state = all.github.state();
        let asked = state.asked.iter().filter(|a| a.contains("/tarball/"));
        asked.count()
    };
    assert_eq!(fetched(&all), 1);
    // Though it is if it has gone.
    assert_eq!(all.ask(&one).await, known);
    assert_eq!(fetched(&all), 2);

    // Another commit that leaves the pipelines alone needs no machine.
    let two = all.commit("2", &with(&pipe, &[("a.txt", "two")]));
    let answer = all.ask(&two).await;
    assert_eq!(answer["state"], "known");
    assert_ne!(answer["source"], known["source"]);

    // It's worked out again if everything about it has gone.
    assert_eq!(all.forget("pipelines/evaluated/").await, 1);
    assert_eq!(all.ask(&one).await, known);
    assert_eq!(all.forget("pipelines/evaluated/").await, 1);
    assert_eq!(all.forget("outputs/").await, 1);
    let again = all.ask(&one).await;
    assert_eq!(again["state"], "waiting");
    assert_ne!(again["run"], waiting["run"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn what_a_machine_says_is_checked() {
    let all = connected("mistakes").await;
    let mistake = json!([{ "at": "jobs.job", "message": "is wrong", "place": null }]);
    let mut invalid = evaluation(json!([]));
    invalid["pipelines"][0]["document"]["jobs"] = json!({});
    for (digit, what, why) in [
        ("1", evaluation(mistake), "test: jobs.job: is wrong"),
        ("2", invalid, "error: test: "),
        ("3", json!({ "format": 999 }), "999"),
    ] {
        let pipe = pipe(&format!("pipe-test-wrong-{digit}"), &writes(&what));
        let commit = all.commit(digit, &with(&pipe, &[]));
        let ended = all.evaluate(&all.ask(&commit).await).await;
        assert_eq!(ended["status"], "succeeded");
        let answer = all.ask(&commit).await;
        assert_eq!(answer["state"], "mistakes", "{answer}");
        let reason = answer["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
    }
    assert_eq!(all.forget("pipelines/evaluated/").await, 3);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_crate_that_does_not_work_fails_its_commit_only() {
    let all = connected("broken").await;
    let changes = r#"fn main() {
    let now = std::time::SystemTime::now();
    std::fs::write(std::env::var("PIPE_OUTPUT").unwrap(), format!("{now:?}")).unwrap();
}"#;
    for (digit, main, step, says) in [
        ("1", "fn main() { nonsense }", "build", "nonsense"),
        ("2", changes, "evaluate", "aren't the same every time"),
        ("3", "fn main() {}", "evaluate", "wrote nothing"),
    ] {
        let pipe = pipe(&format!("pipe-test-broken-{digit}"), main);
        let commit = all.commit(digit, &with(&pipe, &[]));
        let waiting = all.ask(&commit).await;
        let ended = all.evaluate(&waiting).await;
        assert_eq!(ended["status"], "failed");
        let run = waiting["run"].as_str().unwrap();
        let log = all.world.log(run, "evaluate").await.join("\n");
        assert!(log.contains(says), "{log}");
        let answer = all.ask(&commit).await;
        let reason = format!("'{step}' exited with ");
        assert_eq!(answer["state"], "failed", "{answer}");
        assert!(
            answer["reason"].as_str().unwrap().starts_with(&reason),
            "{answer}"
        );
        assert_eq!(answer["run"], waiting["run"]);
        // Another commit might have better luck.
        let next = all.commit(
            &format!("{}", digit.parse::<u8>().unwrap() + 3),
            &with(&pipe, &[]),
        );
        let next = all.ask(&next).await;
        assert_eq!(next["state"], "waiting");
        assert_ne!(next["run"], waiting["run"]);
    }
    assert_eq!(all.forget("pipelines/evaluated/").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_whole_commits_of_our_repositories_are_fetched() {
    let all = connected("ours").await;
    let commit = all.commit("1", &[("a.txt", "one"), (".pipeline", "not it")]);
    let answer = all.ask(&commit).await;
    assert_eq!(answer["state"], "no_pipelines");
    let missing = "9".repeat(40);
    for (repository, commit, why) in [
        ("someone/other", commit.as_str(), "isn't one of ours"),
        ("someone/thing", "main", "must be a full commit ID"),
        ("someone/thing", &missing, "GitHub: "),
    ] {
        let error = all.try_ask(repository, commit).await.unwrap_err();
        assert!(error.contains(why), "{error}");
    }
    // The other functions can't do it at all.
    let event = json!({ "repository": "someone/thing", "commit": commit });
    let platform = &all.world.aws.platform;
    assert!(platform.handle("github", event).await.is_err());
}
