//! What `pipe-aws` has the `aws` command do, and in what order. A script
//! stands in for that command, so nothing here can reach AWS.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, PoisonError};

struct Fake(PathBuf);

impl Fake {
    /// An `aws` that notes what it's asked, and then does this.
    fn new(name: &str, does: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pipe-aws-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}/log'\n{does}\n",
            folder.display()
        );
        fs::write(folder.join("aws"), script).unwrap();
        fs::set_permissions(folder.join("aws"), fs::Permissions::from_mode(0o755)).unwrap();
        Self(folder)
    }

    /// Whether it worked, its errors, and the start of each `aws` command.
    fn run(&self, arguments: &[&str]) -> (bool, String, Vec<String>) {
        let path = std::env::var("PATH").unwrap();
        let ran = Command::new(env!("CARGO_BIN_EXE_pipe-aws"))
            .args(arguments)
            .args(["--account", "111122223333"])
            .env("PATH", format!("{}:{path}", self.0.display()))
            .output()
            .unwrap();
        let log = fs::read_to_string(self.0.join("log")).unwrap_or_default();
        let _ = fs::remove_file(self.0.join("log"));
        let error = String::from_utf8(ran.stderr).unwrap();
        (
            ran.status.success(),
            error,
            log.lines().map(String::from).collect(),
        )
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const WORKING: &str = r#"case "$*" in
    sts*) echo 111122223333;;
    *list-stacks*) echo 1;;
    *OutputKey*Bucket*) echo the-bucket;;
    *OutputKey*Table*) echo the-table;;
    *OutputKey*pipe-machines*|*pipe-machines*OutputKey*) echo a-value;;
    *describe-instances*) echo i-1 i-2;;
    *list-secrets*) echo pipe/7/deploy-key;;
    *OutputKey*Url*) echo https://the-api;;
    *OutputKey*Settings*) echo '{"alert_email":"saved@example.com","monthly_dollars":20,"github_subject":"repo:a@1/b@2","max_jobs":3,"max_jobs_per_run":2,"max_cpus":16,"max_job_hours":5}';;
    *OutputKey*Changer*) echo the-changer;;
    *get-open-id*) echo sts.amazonaws.com;;
    *list-open-id*) echo arn:other arn:oidc-provider/token.actions.githubusercontent.com;;
esac"#;

#[track_caller]
fn assert_starts(log: &[String], expect: &[&str]) {
    assert_eq!(log.len(), expect.len(), "{log:#?}");
    for (line, start) in log.iter().zip(expect) {
        assert!(line.starts_with(start), "{line}\nisn't: {start}");
    }
}

#[test]
fn another_account_is_left_alone() {
    let fake = Fake::new("account", "echo 999999999999");
    for arguments in [["install"], ["deploy"], ["destroy"]] {
        let (worked, error, log) = fake.run(&arguments);
        assert!(!worked);
        assert_eq!(
            error,
            "error: you're signed in to account 999999999999, not 111122223333\n"
        );
        assert_starts(&log, &["sts get-caller-identity"]);
    }
}

#[test]
fn deleting_stops_what_acts_first_and_the_deployer_last() {
    let (worked, error, log) = Fake::new("destroy", WORKING).run(&["destroy"]);
    assert!(worked, "{error}");
    assert_starts(
        &log,
        &[
            "sts",
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-control --region ap-southeast-4",
            "cloudformation wait stack-delete-complete --stack-name pipe-control",
            "cloudformation list-stacks",
            "cloudformation describe-stacks --stack-name pipe-storage",
            "ec2 describe-instances --filters Name=tag:pipe:platform,Values=the-table",
            "ec2 terminate-instances --instance-ids i-1 i-2 --region ap-southeast-4",
            "ec2 wait instance-terminated --instance-ids i-1 i-2",
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-machines",
            "cloudformation wait stack-delete-complete --stack-name pipe-machines",
            "cloudformation list-stacks",
            "cloudformation describe-stacks --stack-name pipe-storage",
            "s3 rm --recursive --only-show-errors s3://the-bucket --region ap-southeast-4",
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-storage",
            "cloudformation wait stack-delete-complete --stack-name pipe-storage",
            "secretsmanager list-secrets",
            "secretsmanager delete-secret --secret-id pipe/7/deploy-key --recovery-window-in-days 30",
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-budget --region us-east-1",
            "cloudformation wait stack-delete-complete --stack-name pipe-budget",
            // Its role is what deletes the others.
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-deployer",
            "cloudformation wait stack-delete-complete --stack-name pipe-deployer",
        ],
    );
}

#[test]
fn deleting_what_is_not_there_does_nothing() {
    let none = WORKING.replace("echo 1;", "echo 0;");
    let none = none.replace("echo pipe/7/deploy-key;", "true;");
    let (worked, error, log) = Fake::new("nothing", &none).run(&["destroy"]);
    assert!(worked, "{error}");
    assert!(
        !log.iter()
            .any(|l| l.contains("delete") && !l.contains("list-stacks"))
    );
}

#[test]
fn a_half_made_platform_can_be_deleted() {
    let unnamed = WORKING.replace("echo the-bucket", "echo None");
    let unnamed = unnamed.replace("echo the-table", "echo None");
    let (worked, error, log) = Fake::new("unnamed", &unnamed).run(&["destroy"]);
    assert!(worked, "{error}");
    assert!(
        !log.iter()
            .any(|l| l.starts_with("s3") || l.starts_with("ec2"))
    );
    let delete = "cloudformation delete-stack --stack-name pipe-storage";
    assert!(log.iter().any(|l| l.starts_with(delete)), "{log:#?}");
}

const PROGRAMS: [&str; 3] = ["functions.zip", "worker-aarch64", "worker-x86_64"];

/// What `build` would leave, without the wait.
fn built(fake: &Fake) -> String {
    let folder = fake.0.join("built");
    fs::create_dir_all(&folder).unwrap();
    for name in PROGRAMS {
        fs::write(folder.join(name), name).unwrap();
    }
    folder.to_str().unwrap().into()
}

/// Everything but the deployer, from the budget on.
#[track_caller]
fn assert_deploys(log: &[String]) {
    assert_starts(
        log,
        &[
            "cloudformation describe-stacks --stack-name pipe-deployer",
            "cloudformation deploy --stack-name pipe-budget",
            "cloudformation deploy --stack-name pipe-storage",
            "cloudformation describe-stacks --stack-name pipe-storage",
            "s3 cp --only-show-errors",
            "s3 cp --only-show-errors",
            "s3 cp --only-show-errors",
            "cloudformation deploy --stack-name pipe-machines",
            "cloudformation describe-stacks --stack-name pipe-machines",
            "cloudformation describe-stacks --stack-name pipe-machines",
            "cloudformation describe-stacks --stack-name pipe-machines",
            "cloudformation describe-stacks --stack-name pipe-machines",
            "cloudformation describe-stacks --stack-name pipe-machines",
            "cloudformation deploy --stack-name pipe-control",
            "cloudformation describe-stacks --stack-name pipe-control",
        ],
    );
    assert!(log[1].contains("--region us-east-1"));
    let control = &log[13];
    for (line, name) in [(4, "Program"), (5, "WorkerArm"), (6, "WorkerX86")] {
        let key = log[line].split("s3://the-bucket/").nth(1).unwrap();
        let key = key.split(' ').next().unwrap();
        assert!(control.contains(&format!("{name}={key}")), "{log:#?}");
    }
    assert!(control.contains("ImageArm=a-value"), "{log:#?}");
    // They are too long to send any other way.
    for line in [&log[7], control] {
        assert!(line.contains("--s3-bucket the-bucket"), "{line}");
    }
    for line in log.iter().filter(|l| l.contains("formation deploy")) {
        assert!(line.contains("--role-arn the-changer"), "{line}");
    }
}

#[test]
fn deploying_keeps_the_stacks_email_and_leaves_the_deployer_alone() {
    // What was saved doesn't matter, as the stacks have their own.
    let fake = Fake::new("deploy", &WORKING.replace("saved@example.com", "pipe"));
    let folder = built(&fake);
    let (worked, error, log) = fake.run(&["deploy", "--from", &folder]);
    assert!(worked, "{error}");
    let saved = "cloudformation describe-stacks --stack-name pipe-deployer";
    assert_starts(&log[..3], &["sts", "cloudformation list-stacks", saved]);
    assert_deploys(&log[3..]);
    for line in &log {
        assert!(
            !line.contains("AlertEmail") && !line.contains("MonthlyDollars"),
            "{line}"
        );
    }
    let control = fs::read_to_string(format!("{folder}/control.json")).unwrap();
    assert!(control.contains(r#""PIPE_MAX_CPUS": "16""#));
}

#[test]
fn nothing_is_deployed_before_it_is_installed() {
    let none = WORKING.replace("echo 1;", "echo 0;");
    let (worked, error, log) = Fake::new("early", &none).run(&["deploy"]);
    assert!(!worked);
    assert!(error.contains("run ./install.sh first"), "{error}");
    assert_eq!(log.len(), 2, "{log:#?}");
}

#[test]
fn settings_that_cannot_be_read_are_not_taken_for_none() {
    let denied = WORKING.replace(
        "*OutputKey*Settings*) echo",
        "*OutputKey*Settings*) exit 1; echo",
    );
    let arguments = [
        "install",
        "--alert-email",
        "a@example.com",
        "--monthly-dollars",
        "1",
    ];
    let (worked, error, log) = Fake::new("denied", &denied).run(&arguments);
    assert!(!worked);
    assert_eq!(error, "error: aws cloudformation describe-stacks failed\n");
    assert_eq!(log.len(), 3, "{log:#?}");
}

#[test]
fn a_first_install_needs_to_be_told() {
    let none = WORKING.replace("echo 1;", "echo 0;");
    let fake = Fake::new("untold", &none);
    let (worked, error, _) = fake.run(&["install"]);
    assert!(!worked);
    assert_eq!(error, "error: say --github-subject\n");
    let (worked, error, _) = fake.run(&["install", "--github-subject", "repo:a@1/*"]);
    assert!(!worked);
    assert_eq!(error, "error: 'repo:a@1/*' isn't one GitHub repository\n");
}

#[test]
fn an_email_that_is_not_one_is_refused_even_if_saved() {
    let expect = "error: 'pipe' isn't an email address; give one with --alert-email\n";
    let saved = WORKING.replace("saved@example.com", "pipe");
    let asked = ["install", "--alert-email", "pipe"];
    for (does, arguments) in [(saved.as_str(), &["install"][..]), (WORKING, &asked)] {
        let (worked, error, log) = Fake::new("email", does).run(arguments);
        assert!(!worked);
        assert_eq!(error, expect);
        assert!(!log.iter().any(|l| l.contains("deploy --")), "{log:#?}");
    }
}

/// Installs, and gives every command and the deployer's template. An install
/// writes that to Cargo's target folder, which every test shares, so there is
/// only one at a time until it has been read.
#[track_caller]
fn install(fake: &Fake, arguments: &[&str]) -> (Vec<String>, String) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    // Another test failing is no reason for this one to.
    let _lock = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (worked, error, log) = fake.run(&[&["install"], arguments].concat());
    assert!(worked, "{error}");
    let deployer = "cloudformation deploy --stack-name pipe-deployer";
    let line = log.iter().find(|l| l.starts_with(deployer)).unwrap();
    let file = line.split("--template-file ").nth(1).unwrap();
    let template = fs::read_to_string(file.split(' ').next().unwrap()).unwrap();
    (log, template)
}

#[test]
#[ignore = "builds the programs, which is slow the first time"]
fn installing_makes_the_deployer_first_and_keeps_other_settings() {
    let fake = Fake::new("install", WORKING);
    let (log, template) = install(&fake, &["--max-jobs", "6"]);
    let start = [
        "sts",
        "cloudformation list-stacks",
        "cloudformation describe-stacks --stack-name pipe-deployer",
        "iam list-open-id-connect-providers",
        "cloudformation list-stacks",
        "cloudformation list-stack-resources --stack-name pipe-deployer",
        "iam get-open-id-connect-provider",
        "cloudformation deploy --stack-name pipe-deployer",
    ];
    assert_starts(&log[..start.len()], &start);
    // It isn't there to be used yet.
    assert!(!log[7].contains("--role-arn"));
    assert_deploys(&log[start.len()..]);
    let given = |line: &&String| line.contains("AlertEmail=saved@example.com");
    assert_eq!(log.iter().filter(given).count(), 2, "{log:#?}");
    let template: serde_json::Value = serde_json::from_str(&template).unwrap();
    assert!(template["Resources"].get("Provider").is_none());
    let settings = template["Outputs"]["Settings"]["Value"].as_str().unwrap();
    let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
    assert_eq!(settings["max_jobs"], 6);
    assert_eq!(settings["max_cpus"], 16);
    assert_eq!(settings["alert_email"], "saved@example.com");
}

#[test]
#[ignore = "builds the programs, which is slow the first time"]
fn installing_again_mends_a_mistyped_email_from_the_stack_that_uses_it() {
    let does = WORKING.replace("saved@example.com", "pipe").replace(
        "    *OutputKey*Url*)",
        "    *pipe-control*ParameterKey*AlertEmail*) echo used@example.com;;\n    *OutputKey*Url*)",
    );
    let (log, template) = install(&Fake::new("mend", &does), &[]);
    let given = |line: &&String| line.contains("AlertEmail=used@example.com");
    assert_eq!(log.iter().filter(given).count(), 2, "{log:#?}");
    assert!(template.contains("used@example.com"));
}

/// Runs install.sh with a stand-in for everything it uses. Gives whether it
/// worked, what it said, and every command.
fn install_script(name: &str, installed: bool, arguments: &[&str]) -> (bool, String, String) {
    let describes = match installed {
        true => WORKING.to_string(),
        false => WORKING.replace("*OutputKey*Pipeline*", "*nothing*"),
    };
    let there = if installed { "exit 0" } else { "exit 1" };
    let fake = Fake::new(
        name,
        &format!(
            "case \"$*\" in *Pipeline*) echo the-role; exit;; *describe-stacks*) {there};; esac\n{describes}"
        ),
    );
    let log = fake.0.join("log");
    for (tool, does) in [
        (
            "gh",
            r#"case "$*" in *view*) echo a/b;; *oidc*) echo repo:a@1/b@2;; *secret*) cat >&2;; esac"#,
        ),
        ("cargo", ""),
        ("rustup", ""),
        ("zig", ""),
        ("cargo-zigbuild", ""),
    ] {
        let script = format!(
            "#!/bin/sh\necho \"{tool} $*\" >> '{}'\n{does}\n",
            log.display()
        );
        fs::write(fake.0.join(tool), script).unwrap();
        fs::set_permissions(fake.0.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::var("PATH").unwrap();
    let ran = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh"))
        .args(arguments)
        .env("PATH", format!("{}:{path}", fake.0.display()))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8(ran.stderr).unwrap();
    (ran.status.success(), said, fs::read_to_string(log).unwrap())
}

#[test]
fn the_script_installs_and_tells_github_the_role() {
    let given = ["--yes", "--alert-email", "a@b.c", "--monthly-dollars", "5"];
    for (name, installed, arguments) in [("first", false, &given[..]), ("again", true, &["--yes"])]
    {
        let (worked, said, log) = install_script(name, installed, arguments);
        assert!(worked, "{said}");
        assert_eq!(said, "the-role");
        let install = "cargo run --quiet --locked -p infrastructure -- install \
                       --region ap-southeast-4 --account 111122223333 --github-subject repo:a@1/b@2";
        assert_eq!(log.matches(install).count(), 1, "{log}");
        assert_eq!(
            log.contains("--alert-email a@b.c --monthly-dollars 5"),
            !installed
        );
        let last = log.lines().last().unwrap();
        assert_eq!(last, "gh secret set AWS_DEPLOY_ROLE --repo a/b");
    }
}

#[test]
fn the_script_changes_nothing_without_a_yes() {
    for (name, installed, why) in [
        ("unasked", true, "stopped, and nothing was changed"),
        ("unanswered", false, "nobody to ask"),
    ] {
        let (worked, said, log) = install_script(name, installed, &[]);
        assert!(!worked);
        assert!(said.contains(why), "{said}");
        assert!(
            !log.contains("cargo run") && !log.contains("secret"),
            "{log}"
        );
    }
}

#[test]
fn it_stays_off_until_it_is_turned_on() {
    let busy = Fake::new("busy", WORKING);
    let (worked, error, log) = busy.run(&["install", "--off"]);
    assert!(
        !worked && error.contains("cancel their runs first"),
        "{error}"
    );
    assert!(!log.iter().any(|l| l.contains("deploy --")), "{log:#?}");

    // The pipeline goes by what was saved.
    let fake = Fake::new("still-off", &turned_off());
    let folder = built(&fake);
    let (worked, error, _) = fake.run(&["deploy", "--from", &folder]);
    assert!(worked, "{error}");
    let control = fs::read_to_string(format!("{folder}/control.json")).unwrap();
    assert!(control.contains(r#""State": "DISABLED""#));
}

/// Has been turned off, and has no machines.
fn turned_off() -> String {
    let idle = WORKING.replace("echo i-1 i-2;", "echo None;");
    idle.replace(r#""max_job_hours":5"#, r#""max_job_hours":5,"on":false"#)
}

#[test]
#[ignore = "builds the programs, which is slow the first time"]
fn installing_turns_it_off_or_on_only_when_told() {
    let idle = WORKING.replace("echo i-1 i-2;", "echo None;");
    for (name, does, arguments, on) in [
        ("off", &idle, &["--off"][..], false),
        ("other", &turned_off(), &["--max-jobs", "2"], false),
        ("on", &turned_off(), &["--on"], true),
    ] {
        let (_, deployer) = install(&Fake::new(name, does), arguments);
        assert!(deployer.contains(&format!(r#""on\":{on}"#)), "{deployer}");
    }
}
