//! What `pipe-aws` has the `aws` command do, and in what order. A script
//! stands in for that command, so nothing here can reach AWS.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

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
    *OutputKey*Url*) echo https://the-api;;
esac"#;

#[track_caller]
fn assert_starts(log: &[String], expect: &[&str]) {
    assert_eq!(log.len(), expect.len(), "{log:#?}");
    for (line, start) in log.iter().zip(expect) {
        assert!(line.starts_with(start), "{line}\nisn't: {start}");
    }
}

const DEPLOY: [&str; 5] = [
    "deploy",
    "--alert-email",
    "someone@example.com",
    "--monthly-dollars",
    "20",
];

#[test]
fn another_account_is_left_alone() {
    let fake = Fake::new("account", "echo 999999999999");
    for arguments in [&DEPLOY[..], &["destroy"]] {
        let (worked, error, log) = fake.run(arguments);
        assert!(!worked);
        assert_eq!(
            error,
            "error: you're signed in to account 999999999999, not 111122223333\n"
        );
        assert_starts(&log, &["sts get-caller-identity"]);
    }
}

#[test]
fn deleting_stops_what_acts_first_and_the_budget_last() {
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
            "cloudformation list-stacks",
            "cloudformation delete-stack --stack-name pipe-budget --region us-east-1",
            "cloudformation wait stack-delete-complete --stack-name pipe-budget",
        ],
    );
}

#[test]
fn deleting_what_is_not_there_does_nothing() {
    let none = WORKING.replace("echo 1;", "echo 0;");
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

#[test]
#[ignore = "builds the functions, which is slow the first time"]
fn deploying_starts_with_the_budget() {
    let (worked, error, log) = Fake::new("deploy", WORKING).run(&DEPLOY);
    assert!(worked, "{error}");
    assert_starts(
        &log,
        &[
            "sts",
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
    assert!(log[1].contains("MonthlyDollars=20") && log[1].contains("--region us-east-1"));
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
}
