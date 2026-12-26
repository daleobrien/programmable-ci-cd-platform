//! `pipe-aws`: writes the platform's templates, deploys it, or deletes it.
//! It works through the `aws` command, so it uses whatever account and
//! credentials that does.

mod connect;

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::{Args, Parser, Subcommand};
use infrastructure::{
    BUDGET_REGION, FROM_MACHINES, Limits, NAME, budget, control, deployer, machines, storage,
    turn_off,
};
use serde_json::{Value, json};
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
    Templates { folder: PathBuf },
    /// Set the platform up, or change its settings. This costs money
    ///
    /// Settings not given stay as they were. It also lets the repository's
    /// pipeline deploy from then on.
    Install {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        settings: SettingOptions,
    },
    /// Update the platform, with the settings it was installed with
    Deploy {
        #[command(flatten)]
        place: Place,
        /// Use the programs that `build` left here, rather than build them
        #[arg(long, value_name = "FOLDER")]
        from: Option<PathBuf>,
    },
    /// Build what runs on AWS, for `deploy --from`. This needs no account
    Build { folder: PathBuf },
    /// Connect the platform to GitHub, through a GitHub App of your own
    ///
    /// GitHub asks you to approve the App, and which repositories it may see.
    /// Run it again to change those.
    Github {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        options: connect::Options,
    },
    /// Show what a repository on GitHub may do here, or change it
    ///
    /// Anyone who can push to the repository can use all of it. What isn't
    /// given stays as it is.
    Repository {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        options: connect::RepositoryOptions,
    },
    /// Say who may look at the platform's pages
    ///
    /// They sign in with GitHub. The first time, it asks for a secret of the
    /// App's that only its owner can have GitHub make.
    Web {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        options: connect::WebOptions,
    },
    /// Name the secrets that a repository's jobs can have, or change one
    ///
    /// Anyone who can push to its default branch can use them. Each costs about
    /// $0.40 a month. Their values are never shown.
    Secret {
        #[command(flatten)]
        place: Place,
        #[command(flatten)]
        options: connect::SecretOptions,
    },
    /// Delete the platform, with every run, image and secret it has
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

#[derive(Args, Default)]
struct SettingOptions {
    /// Where alarms and budget warnings go
    #[arg(long)]
    alert_email: Option<String>,
    /// Warn as the account's spending nears this many US dollars a month
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    monthly_dollars: Option<u64>,
    /// How GitHub names the repository in its tokens, such as
    /// repo:owner@1/name@2
    #[arg(long)]
    github_subject: Option<String>,
    /// Jobs at once [default: 8]
    #[arg(long)]
    max_jobs: Option<u64>,
    /// Jobs at once for one run [default: 4]
    #[arg(long)]
    max_jobs_per_run: Option<u64>,
    /// CPUs at once [default: 128]
    #[arg(long)]
    max_cpus: Option<u64>,
    /// The longest timeout a job may have [default: 30]
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=168))]
    max_job_hours: Option<u64>,
    /// Turn the platform off: nothing in it runs until `--on`, whatever is
    /// pushed, pressed or asked for. Runs, settings and secrets are kept
    #[arg(long, conflicts_with = "on")]
    off: bool,
    /// Turn it on again
    #[arg(long)]
    on: bool,
}

const LIMITS: Limits = Limits {
    jobs: 8,
    jobs_per_run: 4,
    cpus: 128,
    job_hours: 30,
};

/// What someone chose. The deployer stack keeps it, so that every deployment
/// uses the same.
struct Settings {
    alert_email: String,
    monthly_dollars: u64,
    github_subject: String,
    limits: Limits,
    on: bool,
}

impl Settings {
    /// What was asked for, then what was `saved`, then the defaults.
    fn new(asked: &SettingOptions, saved: &Value) -> Result<Self> {
        let text = |asked: &Option<String>, key: &str| {
            let saved = || saved[key].as_str().map(String::from);
            let missing = || format!("say --{}", key.replace('_', "-"));
            asked.clone().or_else(saved).ok_or_else(missing)
        };
        let github_subject = text(&asked.github_subject, "github_subject")?;
        if !github_subject.starts_with("repo:") || github_subject.contains('*') {
            return Err(format!("'{github_subject}' isn't one GitHub repository"));
        }
        let alert_email = text(&asked.alert_email, "alert_email")?;
        // AWS would refuse it too, but only once it had been saved.
        if !is_email(&alert_email) {
            return Err(format!(
                "'{alert_email}' isn't an email address; give one with --alert-email"
            ));
        }
        Ok(Self {
            alert_email,
            monthly_dollars: number(asked.monthly_dollars, saved, "monthly_dollars")
                .ok_or("say --monthly-dollars")?,
            github_subject,
            limits: limits(asked, saved),
            on: (is_on(saved) || asked.on) && !asked.off,
        })
    }

    fn json(&self) -> String {
        json!({
            "alert_email": self.alert_email,
            "monthly_dollars": self.monthly_dollars,
            "github_subject": self.github_subject,
            "max_jobs": self.limits.jobs,
            "max_jobs_per_run": self.limits.jobs_per_run,
            "max_cpus": self.limits.cpus,
            "max_job_hours": self.limits.job_hours,
            "on": self.on,
        })
        .to_string()
    }
}

/// It is, unless someone has turned it off.
fn is_on(saved: &Value) -> bool {
    saved["on"].as_bool().unwrap_or(true)
}

fn is_email(text: &str) -> bool {
    let parts = text.split_once('@');
    parts.is_some_and(|(name, domain)| !name.is_empty() && domain.contains('.'))
}

fn number(asked: Option<u64>, saved: &Value, key: &str) -> Option<u64> {
    asked.or_else(|| saved[key].as_u64())
}

fn limits(asked: &SettingOptions, saved: &Value) -> Limits {
    let or = |asked, key, default| number(asked, saved, key).unwrap_or(default);
    Limits {
        jobs: or(asked.max_jobs, "max_jobs", LIMITS.jobs),
        jobs_per_run: or(
            asked.max_jobs_per_run,
            "max_jobs_per_run",
            LIMITS.jobs_per_run,
        ),
        cpus: or(asked.max_cpus, "max_cpus", LIMITS.cpus),
        job_hours: or(asked.max_job_hours, "max_job_hours", LIMITS.job_hours),
    }
}

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Action::Templates { folder } => {
            let example = deployer("repo:owner@1/name@2", "{}", true);
            templates(&folder, &LIMITS, true)
                .and_then(|()| write_template(&folder, "deployer", &example))
        }
        Action::Install { place, settings } => install(&place, &settings),
        Action::Deploy { place, from } => deploy(&place, from.as_deref()),
        Action::Build { folder } => build(&folder),
        Action::Github { place, options } => connect::connect(&place, &options),
        Action::Repository { place, options } => connect::repository(&place, &options),
        Action::Web { place, options } => connect::web(&place, &options),
        Action::Secret { place, options } => connect::secret(&place, &options),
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

fn templates(folder: &Path, limits: &Limits, on: bool) -> Result<()> {
    fs::create_dir_all(folder).map_err(failed(folder))?;
    let mut control = control(limits);
    if !on {
        turn_off(&mut control);
    }
    for (name, template) in [
        ("budget", budget()),
        ("storage", storage()),
        ("machines", machines()),
        ("control", control),
    ] {
        write_template(folder, name, &template)?;
    }
    Ok(())
}

fn write_template(folder: &Path, name: &str, template: &Value) -> Result<()> {
    let file = folder.join(format!("{name}.json"));
    fs::write(&file, format!("{template:#}\n")).map_err(failed(&file))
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

/// The same, with something that mustn't be seen among the arguments, where any
/// program could read it. They name it as `file:///dev/stdin`.
fn aws_given(region: &str, arguments: &[&str], given: &str) -> Result<String> {
    let mut command = Command::new("aws");
    command
        .args(arguments)
        .args(["--region", region, "--output", "text"]);
    command.env("AWS_PAGER", "").stdin(Stdio::piped());
    let child = command.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = child.spawn().map_err(|e| format!("can't run aws: {e}"))?;
    let told = child
        .stdin
        .take()
        .map(|mut to| to.write_all(given.as_bytes()));
    let ran = child.wait_with_output().map_err(|e| e.to_string())?;
    match (ran.status.success(), told) {
        (true, Some(Ok(()))) => Ok(String::from_utf8_lossy(&ran.stdout).trim().into()),
        _ => Err(format!("aws {} failed", arguments[..2].join(" "))),
    }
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
    let value = output_if_any(region, name, key)?;
    value.ok_or_else(|| format!("{} has no output {key}", stack(name)))
}

/// Nothing if the stack is there without it, as when it was never finished.
fn output_if_any(region: &str, name: &str, key: &str) -> Result<Option<String>> {
    let query = format!("Stacks[0].Outputs[?OutputKey=='{key}'].OutputValue | [0]");
    let name = stack(name);
    let describe = ["cloudformation", "describe-stacks", "--stack-name", &name];
    let value = aws(region, &[&describe[..], &["--query", &query]].concat())?;
    // How the command writes nothing at all.
    Ok(Some(value).filter(|v| !v.is_empty() && v != "None"))
}

/// What the last `install` chose, or null if there wasn't one.
fn saved(region: &str) -> Result<Value> {
    if !exists(region, "deployer")? {
        return Ok(Value::Null);
    }
    match output_if_any(region, "deployer", "Settings")? {
        Some(text) => serde_json::from_str(&text).map_err(|e| format!("the saved settings: {e}")),
        None => Ok(Value::Null),
    }
}

/// The email that alarms go to now, if there are any alarms yet.
fn email_in_use(region: &str) -> Result<Option<String>> {
    if !exists(region, "control")? {
        return Ok(None);
    }
    let query = "Stacks[0].Parameters[?ParameterKey=='AlertEmail'].ParameterValue | [0]";
    let name = stack("control");
    let describe = ["cloudformation", "describe-stacks", "--stack-name", &name];
    let email = aws(region, &[&describe[..], &["--query", query]].concat())?;
    Ok(Some(email).filter(|e| is_email(e)))
}

fn install(place: &Place, asked: &SettingOptions) -> Result<()> {
    check_account(place)?;
    let region = &place.region;
    let mut saved = saved(region)?;
    // An early install could save a mistyped one. Saving the right one again
    // mends that.
    let mistyped = saved["alert_email"].as_str().is_some_and(|e| !is_email(e));
    if asked.alert_email.is_none()
        && mistyped
        && let Some(email) = email_in_use(region)?
    {
        saved["alert_email"] = json!(email);
    }
    let settings = Settings::new(asked, &saved)?;
    // Nothing would be left to end its run.
    if asked.off && !machines_of(region)?.is_empty() {
        return Err("it has machines running; cancel their runs first".into());
    }
    let folder = target()?.join("pipe-aws");
    // Built first, so that nothing has been made if they don't build.
    build(&folder)?;
    let make_provider = !provider_is_someone_elses(region)?;
    let template = deployer(&settings.github_subject, &settings.json(), make_provider);
    write_template(&folder, "deployer", &template)?;
    apply(region, &folder, "deployer", &[], &[])?;
    // As the pipeline will, so that what it lacks shows now.
    deploy_stacks(
        place,
        &settings.limits,
        settings.on,
        Some(&settings),
        &folder,
    )?;
    if !settings.on {
        // Any that started meanwhile, as nothing else would end them.
        terminate(region, &machines_of(region)?)?;
    }
    Ok(())
}

/// Whether the account has GitHub's provider without us. It can't have two,
/// and ours has to stay in our stack's template.
fn provider_is_someone_elses(region: &str) -> Result<bool> {
    let query = "OpenIDConnectProviderList[].Arn";
    let all = aws(
        region,
        &["iam", "list-open-id-connect-providers", "--query", query],
    )?;
    let github = "oidc-provider/token.actions.githubusercontent.com";
    let Some(provider) = all.split_whitespace().find(|arn| arn.ends_with(github)) else {
        return Ok(false);
    };
    if exists(region, "deployer")? {
        let query = "StackResourceSummaries[?LogicalResourceId=='Provider'].PhysicalResourceId";
        let name = stack("deployer");
        let list = [
            "cloudformation",
            "list-stack-resources",
            "--stack-name",
            &name,
        ];
        if aws(region, &[&list[..], &["--query", query]].concat())? == provider {
            return Ok(false);
        }
    }
    let mut get = vec![
        "iam",
        "get-open-id-connect-provider",
        "--query",
        "ClientIDList",
    ];
    get.extend(["--open-id-connect-provider-arn", provider]);
    let audiences = aws(region, &get)?;
    if !audiences
        .split_whitespace()
        .any(|a| a == "sts.amazonaws.com")
    {
        return Err(format!("{provider} needs the audience sts.amazonaws.com"));
    }
    Ok(true)
}

fn deploy(place: &Place, from: Option<&Path>) -> Result<()> {
    check_account(place)?;
    let saved = saved(&place.region)?;
    if saved.is_null() {
        let region = &place.region;
        return Err(format!(
            "it isn't installed in {region}; run ./install.sh first"
        ));
    }
    let (limits, on) = (limits(&SettingOptions::default(), &saved), is_on(&saved));
    match from {
        Some(folder) => deploy_stacks(place, &limits, on, None, folder),
        None => {
            let folder = target()?.join("pipe-aws");
            build(&folder)?;
            deploy_stacks(place, &limits, on, None, &folder)
        }
    }
}

/// Every stack but the deployer, with the programs in `folder`. Without
/// `chosen`, the stacks keep the email and budget that they have.
fn deploy_stacks(
    place: &Place,
    limits: &Limits,
    on: bool,
    chosen: Option<&Settings>,
    folder: &Path,
) -> Result<()> {
    let region = &place.region;
    templates(folder, limits, on)?;
    let functions = program(folder, FUNCTIONS, |hash| format!("functions/{hash}.zip"))?;
    let arm = program(folder, WORKER_ARM, |hash| format!("workers/aarch64-{hash}"))?;
    let x86 = program(folder, WORKER_X86, |hash| format!("workers/x86_64-{hash}"))?;

    // CloudFormation does the work as this, whoever asked.
    let changer = stack_output(region, "deployer", "Changer")?;
    let role = ["--role-arn", &changer];
    // The command keeps a stack's own value for any that it isn't given.
    let email = chosen.map(|c| format!("AlertEmail={}", c.alert_email));
    let dollars = chosen.map(|c| format!("MonthlyDollars={}", c.monthly_dollars));
    let watch: Vec<&str> = [&email, &dollars]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    // Before anything that could spend.
    apply(BUDGET_REGION, folder, "budget", &role, &watch)?;
    apply(region, folder, "storage", &role, &[])?;
    let bucket = stack_output(region, "storage", "Bucket")?;
    for (file, key) in [&functions, &arm, &x86] {
        let (from, to) = (file.to_string_lossy(), format!("s3://{bucket}/{key}"));
        let copy = ["s3", "cp", "--only-show-errors", &from, &to];
        aws(region, &copy)?;
    }
    // AWS takes a long template only from a bucket.
    let through = ["--s3-bucket", &bucket, "--s3-prefix", "templates"];
    let options = [&role[..], &through].concat();
    eprintln!("the first time, or when the images change, this can take half an hour");
    apply(region, folder, "machines", &options, &[])?;
    let mut parameters = vec![
        format!("Program={}", functions.1),
        format!("WorkerArm={}", arm.1),
        format!("WorkerX86={}", x86.1),
    ];
    for name in FROM_MACHINES {
        let value = stack_output(region, "machines", name)?;
        parameters.push(format!("{name}={value}"));
    }
    parameters.extend(email);
    let parameters: Vec<&str> = parameters.iter().map(String::as_str).collect();
    apply(region, folder, "control", &options, &parameters)?;
    println!("{}", stack_output(region, "control", "Url")?);
    if !on {
        println!("the platform is off; ./install.sh --on turns it on");
    }
    Ok(())
}

/// Creates or updates a stack.
fn apply(
    region: &str,
    folder: &Path,
    name: &str,
    options: &[&str],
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
    arguments.extend(options);
    if !parameters.is_empty() {
        arguments.push("--parameter-overrides");
        arguments.extend(parameters);
    }
    aws(region, &arguments).map(drop)
}

fn destroy(place: &Place) -> Result<()> {
    check_account(place)?;
    // First what acts, then what it uses. The budget goes after them,
    // so that it watches until the end.
    remove(&place.region, "control")?;
    // Nothing starts machines now, and their network can't go before they do.
    terminate(&place.region, &machines_of(&place.region)?)?;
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
    connect::remove_secrets(&place.region)?;
    remove(BUDGET_REGION, "budget")?;
    // CloudFormation deleted the others with this one's role.
    remove(&place.region, "deployer")
}

/// Every machine that the platform has.
fn machines_of(region: &str) -> Result<Vec<String>> {
    if !exists(region, "storage")? {
        return Ok(Vec::new());
    }
    // There is none to name if the stack was never finished.
    let Ok(table) = stack_output(region, "storage", "Table") else {
        return Ok(Vec::new());
    };
    let ours = format!("Name=tag:pipe:platform,Values={table}");
    let alive = "Name=instance-state-name,Values=pending,running,stopping,stopped";
    let query = "Reservations[].Instances[].InstanceId";
    let find = ["ec2", "describe-instances", "--filters", &ours, alive];
    let found = aws(region, &[&find[..], &["--query", query]].concat())?;
    let ids = found.split_whitespace().filter(|id| *id != "None");
    Ok(ids.map(String::from).collect())
}

fn terminate(region: &str, ids: &[String]) -> Result<()> {
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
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

// What `build` leaves in a folder.
const FUNCTIONS: &str = "functions.zip";
const WORKER_ARM: &str = "worker-aarch64";
const WORKER_X86: &str = "worker-x86_64";

fn build(folder: &Path) -> Result<()> {
    fs::create_dir_all(folder).map_err(failed(folder))?;
    package(&folder.join(FUNCTIONS))?;
    worker("aarch64", &folder.join(WORKER_ARM))?;
    worker("x86_64", &folder.join(WORKER_X86))
}

/// A program that was built, and where it goes in the bucket. That changes
/// when the program does.
fn program(folder: &Path, name: &str, key: fn(String) -> String) -> Result<(PathBuf, String)> {
    let file = folder.join(name);
    let bytes = fs::read(&file).map_err(failed(&file))?;
    Ok((file, key(hash(&bytes))))
}

/// Builds the functions' program and packs it the way Lambda wants.
fn package(file: &Path) -> Result<()> {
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

    let options = zip::write::SimpleFileOptions::default()
        .unix_permissions(0o755)
        // The same program always makes the same file.
        .last_modified_time(zip::DateTime::default());
    let mut archive = zip::ZipWriter::new(File::create(file).map_err(failed(file))?);
    let zipped = archive.start_file("bootstrap", options);
    zipped.map_err(|e| e.to_string())?;
    archive.write_all(&program).map_err(failed(file))?;
    archive.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// Builds the program that runs jobs, for one processor. It holds all that it
/// needs, so it runs whatever is on the image. A machine checks what it gets
/// against the hash in the name.
fn worker(arch: &str, file: &Path) -> Result<()> {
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
    let program = target()?.join(build).join("release/pipe-worker");
    fs::copy(&program, file).map_err(failed(&program))?;
    Ok(())
}

fn hash(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}
