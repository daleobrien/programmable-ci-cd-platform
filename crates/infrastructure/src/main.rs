//! `pipe-aws`: writes the platform's templates, deploys it, or deletes it.
//! It works through the `aws` command, so it uses whatever account and
//! credentials that does.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::{Args, Parser, Subcommand};
use infrastructure::{
    BUDGET_REGION, FROM_MACHINES, Limits, NAME, budget, control, machines, storage,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Parser)]
#[command(about = "Sets up the AWS side of pipe")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Write the CloudFormation templates to a folder, and do nothing else
    Templates {
        folder: PathBuf,
        #[command(flatten)]
        limits: LimitOptions,
    },
    /// Create or update the platform. This costs money
    Deploy {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        limits: LimitOptions,
        /// Where alarms and budget warnings go
        #[arg(long)]
        alert_email: String,
        /// Warn as the account's spending nears this many US dollars a month
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        monthly_dollars: u32,
    },
    /// Delete the platform, with every run and image it has
    Destroy {
        #[command(flatten)]
        place: Place,
    },
}

#[derive(Args)]
struct Place {
    #[arg(long, default_value = "ap-southeast-4")]
    region: String,
    /// The account to do it in. It has to be the one you're signed in to
    #[arg(long)]
    account: String,
}

#[derive(Args)]
struct LimitOptions {
    /// Jobs at once
    #[arg(long, default_value_t = 8)]
    max_jobs: u64,
    /// Jobs at once for one run
    #[arg(long, default_value_t = 4)]
    max_jobs_per_run: u64,
    /// CPUs at once
    #[arg(long, default_value_t = 128)]
    max_cpus: u64,
    /// The longest timeout a job may have
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=168))]
    max_job_hours: u64,
}

impl LimitOptions {
    fn limits(&self) -> Limits {
        Limits {
            jobs: self.max_jobs,
            jobs_per_run: self.max_jobs_per_run,
            cpus: self.max_cpus,
            job_hours: self.max_job_hours,
        }
    }
}

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Action::Templates { folder, limits } => templates(&folder, &limits.limits()),
        Action::Deploy {
            place,
            limits,
            alert_email,
            monthly_dollars,
        } => deploy(&place, &limits.limits(), &alert_email, monthly_dollars),
        Action::Destroy { place } => destroy(&place),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

fn failed(what: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", what.display())
}

fn templates(folder: &Path, limits: &Limits) -> Result<()> {
    fs::create_dir_all(folder).map_err(failed(folder))?;
    for (name, template) in [
        ("budget", budget()),
        ("storage", storage()),
        ("machines", machines()),
        ("control", control(limits)),
    ] {
        let file = folder.join(format!("{name}.json"));
        fs::write(&file, format!("{template:#}\n")).map_err(failed(&file))?;
    }
    Ok(())
}

/// Runs a command, and gives what it printed. Errors go straight through.
fn output(command: &mut Command) -> Result<String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let ran = command.stderr(Stdio::inherit()).output();
    let ran = ran.map_err(|e| format!("can't run {name}: {e}"))?;
    if !ran.status.success() {
        let arguments: Vec<_> = command
            .get_args()
            .take(2)
            .map(|a| a.to_string_lossy())
            .collect();
        return Err(format!("{name} {} failed", arguments.join(" ")));
    }
    let text = String::from_utf8(ran.stdout).map_err(|e| e.to_string())?;
    Ok(text.trim().into())
}

fn aws(region: &str, arguments: &[&str]) -> Result<String> {
    let mut command = Command::new("aws");
    command
        .args(arguments)
        .args(["--region", region, "--output", "text"]);
    output(command.env("AWS_PAGER", ""))
}

fn check_account(place: &Place) -> Result<()> {
    let query = ["sts", "get-caller-identity", "--query", "Account"];
    let account = aws(&place.region, &query)?;
    if account != place.account {
        let asked = &place.account;
        return Err(format!(
            "you're signed in to account {account}, not {asked}"
        ));
    }
    Ok(())
}

fn stack(name: &str) -> String {
    format!("{NAME}-{name}")
}

fn stack_output(region: &str, name: &str, key: &str) -> Result<String> {
    let query = format!("Stacks[0].Outputs[?OutputKey=='{key}'].OutputValue | [0]");
    let name = stack(name);
    let describe = ["cloudformation", "describe-stacks", "--stack-name", &name];
    let value = aws(region, &[&describe[..], &["--query", &query]].concat())?;
    // How the command writes nothing at all.
    if value.is_empty() || value == "None" {
        return Err(format!("{name} has no output {key}"));
    }
    Ok(value)
}

fn deploy(place: &Place, limits: &Limits, email: &str, dollars: u32) -> Result<()> {
    check_account(place)?;
    let folder = target()?.join("pipe-aws");
    templates(&folder, limits)?;
    // Built first, so that nothing has been made if they don't build.
    let functions = package(&folder)?;
    let arm = worker("aarch64")?;
    let x86 = worker("x86_64")?;

    let email = format!("AlertEmail={email}");
    let dollars = format!("MonthlyDollars={dollars}");
    // Before anything that could spend.
    apply(BUDGET_REGION, &folder, "budget", None, &[&email, &dollars])?;
    apply(&place.region, &folder, "storage", None, &[])?;
    let bucket = stack_output(&place.region, "storage", "Bucket")?;
    for (file, key) in [&functions, &arm, &x86] {
        let (from, to) = (file.to_string_lossy(), format!("s3://{bucket}/{key}"));
        let copy = ["s3", "cp", "--only-show-errors", &from, &to];
        aws(&place.region, &copy)?;
    }
    eprintln!("the first time, or when the images change, this can take half an hour");
    apply(&place.region, &folder, "machines", Some(&bucket), &[])?;
    let mut parameters = vec![
        email,
        format!("Program={}", functions.1),
        format!("WorkerArm={}", arm.1),
        format!("WorkerX86={}", x86.1),
    ];
    for name in FROM_MACHINES {
        let value = stack_output(&place.region, "machines", name)?;
        parameters.push(format!("{name}={value}"));
    }
    let parameters: Vec<&str> = parameters.iter().map(String::as_str).collect();
    apply(
        &place.region,
        &folder,
        "control",
        Some(&bucket),
        &parameters,
    )?;
    println!("{}", stack_output(&place.region, "control", "Url")?);
    Ok(())
}

/// Creates or updates a stack. AWS takes a long template only from a bucket.
fn apply(
    region: &str,
    folder: &Path,
    name: &str,
    bucket: Option<&str>,
    parameters: &[&str],
) -> Result<()> {
    eprintln!("deploying {} in {region}", stack(name));
    let file = folder.join(format!("{name}.json"));
    let (file, stack) = (file.to_string_lossy(), stack(name));
    let tag = format!("project={NAME}");
    let mut arguments = vec!["cloudformation", "deploy", "--stack-name", &stack];
    arguments.extend(["--template-file", &*file, "--tags", &tag]);
    arguments.extend([
        "--no-fail-on-empty-changeset",
        "--capabilities",
        "CAPABILITY_IAM",
    ]);
    if let Some(bucket) = bucket {
        arguments.extend(["--s3-bucket", bucket, "--s3-prefix", "templates"]);
    }
    if !parameters.is_empty() {
        arguments.push("--parameter-overrides");
        arguments.extend(parameters);
    }
    aws(region, &arguments).map(drop)
}

fn destroy(place: &Place) -> Result<()> {
    check_account(place)?;
    // First what acts, then what it uses. The budget goes last, so that it
    // watches until the end.
    remove(&place.region, "control")?;
    // Nothing starts machines now, and their network can't go before they do.
    if exists(&place.region, "storage")?
        && let Ok(table) = stack_output(&place.region, "storage", "Table")
    {
        terminate(&place.region, &table)?;
    }
    remove(&place.region, "machines")?;
    if exists(&place.region, "storage")? {
        // A bucket can't be deleted with anything in it. There is none to
        // name if the stack was never finished.
        if let Ok(bucket) = stack_output(&place.region, "storage", "Bucket") {
            let bucket = format!("s3://{bucket}");
            let empty = ["s3", "rm", "--recursive", "--only-show-errors", &bucket];
            aws(&place.region, &empty)?;
        }
        remove(&place.region, "storage")?;
    }
    remove(BUDGET_REGION, "budget")
}

/// Terminates every machine of the platform that has this table.
fn terminate(region: &str, table: &str) -> Result<()> {
    let ours = format!("Name=tag:pipe:platform,Values={table}");
    let alive = "Name=instance-state-name,Values=pending,running,stopping,stopped";
    let query = "Reservations[].Instances[].InstanceId";
    let find = ["ec2", "describe-instances", "--filters", &ours, alive];
    let found = aws(region, &[&find[..], &["--query", query]].concat())?;
    let ids: Vec<&str> = found
        .split_whitespace()
        .filter(|id| *id != "None")
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    eprintln!("terminating {} machines", ids.len());
    let terminate = ["ec2", "terminate-instances", "--instance-ids"];
    aws(region, &[&terminate[..], &ids].concat())?;
    let wait = ["ec2", "wait", "instance-terminated", "--instance-ids"];
    aws(region, &[&wait[..], &ids].concat()).map(drop)
}

fn exists(region: &str, name: &str) -> Result<bool> {
    let query = format!("length(StackSummaries[?StackName=='{}'])", stack(name));
    let mut list = vec!["cloudformation", "list-stacks", "--query", &query];
    list.push("--stack-status-filter");
    // Every status but DELETE_COMPLETE that a stack of ours can be left in.
    list.extend([
        "CREATE_COMPLETE",
        "CREATE_FAILED",
        "ROLLBACK_COMPLETE",
        "ROLLBACK_FAILED",
    ]);
    list.extend([
        "UPDATE_COMPLETE",
        "UPDATE_ROLLBACK_COMPLETE",
        "UPDATE_ROLLBACK_FAILED",
    ]);
    list.extend(["DELETE_FAILED", "REVIEW_IN_PROGRESS"]);
    // One count for each page.
    let counts = aws(region, &list)?;
    Ok(counts.split_whitespace().any(|n| n != "0"))
}

fn remove(region: &str, name: &str) -> Result<()> {
    if !exists(region, name)? {
        return Ok(());
    }
    let stack = stack(name);
    eprintln!("deleting {stack} in {region}");
    let target = ["--stack-name", &stack];
    let delete = ["cloudformation", "delete-stack"];
    aws(region, &[&delete[..], &target].concat())?;
    let wait = ["cloudformation", "wait", "stack-delete-complete"];
    aws(region, &[&wait[..], &target].concat()).map(drop)
}

fn cargo() -> Command {
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()));
    cargo.current_dir(env!("CARGO_MANIFEST_DIR"));
    cargo
}

fn target() -> Result<PathBuf> {
    let metadata = output(cargo().args(["metadata", "--no-deps", "--format-version=1"]))?;
    let metadata: Value = serde_json::from_str(&metadata).map_err(|e| e.to_string())?;
    let folder = metadata["target_directory"].as_str();
    Ok(folder.ok_or("cargo gave no target folder")?.into())
}

/// Builds the functions' program and packs it the way Lambda wants. Gives
/// the file, and a name for it that changes when it does.
fn package(folder: &Path) -> Result<(PathBuf, String)> {
    // The C library of Amazon Linux 2023, which is what Lambda runs.
    const TARGET: &str = "aarch64-unknown-linux-gnu";
    eprintln!("building the functions");
    let build = [
        "zigbuild",
        "--release",
        "--locked",
        "--quiet",
        "-p",
        "control-plane",
    ];
    output(cargo().args(build).arg(format!("--target={TARGET}.2.34")))?;
    let program = target()?.join(TARGET).join("release/control-plane");
    let program = fs::read(&program).map_err(failed(&program))?;

    let file = folder.join("functions.zip");
    let options = zip::write::SimpleFileOptions::default()
        .unix_permissions(0o755)
        // The same program always makes the same file.
        .last_modified_time(zip::DateTime::default());
    let mut archive = zip::ZipWriter::new(File::create(&file).map_err(failed(&file))?);
    let zipped = archive.start_file("bootstrap", options);
    zipped.map_err(|e| e.to_string())?;
    archive.write_all(&program).map_err(failed(&file))?;
    archive.finish().map_err(|e| e.to_string())?;

    Ok((file, format!("functions/{}.zip", hash(&program))))
}

/// Builds the program that runs jobs, for one processor. It holds all that it
/// needs, so it runs whatever is on the image. A machine checks what it gets
/// against the hash in the name.
fn worker(arch: &str) -> Result<(PathBuf, String)> {
    let build = format!("{arch}-unknown-linux-musl");
    eprintln!("building the worker for {arch}");
    let arguments = [
        "zigbuild",
        "--release",
        "--locked",
        "--quiet",
        "-p",
        "worker",
    ];
    output(cargo().args(arguments).args(["--target", &build]))?;
    let file = target()?.join(build).join("release/pipe-worker");
    let program = fs::read(&file).map_err(failed(&file))?;
    Ok((file, format!("workers/{arch}-{}", hash(&program))))
}

fn hash(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}
