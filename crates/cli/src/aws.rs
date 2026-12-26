//! `pipe run --aws` sends a run to the platform, and follows it. `pipe cancel`
//! stops one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use executor_local::archive;
use executor_local::sources::{Checkout, take};
use links::{Refused, again, agent, check};
use pipeline_ir::{Origin, Pipeline, Source};
use serde_json::{Value, json};

use crate::run::{CANCELLED, Options};

const EVERY: Duration = Duration::from_secs(2);

/// CloudWatch can take seconds to show what it was sent, and doesn't say if
/// there is more to come. So a job's log is over once the job is, and nothing
/// has been added for this long.
const QUIET: Duration = Duration::from_secs(10);

pub fn run(
    url: &str,
    root: &Path,
    pipeline: &Pipeline,
    options: &Options,
) -> Result<ExitCode, String> {
    follow(url, root, pipeline, options).map_err(|e| format!("error: {e}"))
}

/// Stops a run, and waits until it has: jobs get time to tidy up.
pub fn cancel(url: &str, run: &str) -> Result<ExitCode, String> {
    stop(url, run).map_err(|e| format!("error: {e}"))
}

fn stop(url: &str, run: &str) -> Result<ExitCode, String> {
    // It goes in an address.
    if run.len() != 32 || !run.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("'{run}' isn't a run: those have 32 digits"));
    }
    let api = Api::new(url)?;
    api.call("POST", &format!("/runs/{run}/cancel"), None)?;
    // If nobody is reading, the run still stops.
    let say = |line: String| drop(writeln!(io::stdout(), "{line}"));
    say(format!("asked run {run} to stop"));
    let ended = loop {
        let found = api.call("GET", &format!("/runs/{run}"), None)?;
        if found["status"] != "active" {
            break found;
        }
        thread::sleep(EVERY);
    };
    for (id, job) in ended["jobs"].as_object().into_iter().flatten() {
        say(format!("{id} | {}", describe(job)));
    }
    let text = |name: &str| ended[name].as_str().unwrap_or_default();
    say(format!("\n{} {}", text("pipeline"), text("status")));
    Ok(ExitCode::SUCCESS)
}

fn follow(
    url: &str,
    root: &Path,
    pipeline: &Pipeline,
    options: &Options,
) -> Result<ExitCode, String> {
    // The platform would refuse a run for one job that it can't do.
    let chosen = pipeline.choose(&options.jobs)?;
    let mut pipeline = pipeline.clone();
    pipeline.jobs.retain(|id, _| chosen.contains(id));
    let pipeline = &pipeline;

    let given: BTreeMap<String, String> = options.parameters.iter().cloned().collect();
    // Only to say what is wrong with them before anything is sent.
    pipeline.values(&given)?;
    let api = Api::new(url)?;
    let checkout = Checkout::open(&folder(root, pipeline, options)?)?;
    let state = executor_local::state_folder(root, &pipeline.name)?.join("aws");

    let source = match used(pipeline) {
        None => Value::Null,
        Some(keep_git) => {
            println!("sending {checkout}");
            json!(send(&api, &checkout, keep_git, &state)?)
        }
    };
    let mut key = [0; 16];
    getrandom::fill(&mut key).map_err(|e| e.to_string())?;
    let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let mut submission = json!({
        "idempotency_key": key,
        "pipeline": pipeline,
        "commit": checkout.commit,
        "branch": checkout.branch,
        "project": checkout.project,
        "uncommitted": checkout.changed,
        "use_caches": !options.no_cache,
        "source": source,
        "parameters": given,
    });
    // Left out otherwise, as an older platform refuses what it doesn't know.
    if let Some(priority) = options.priority {
        submission["priority"] = json!(priority.name());
    }
    let answer = api.call("POST", "/runs", Some(&submission))?;
    let run = answer["run"].as_str().ok_or("the platform gave no run")?;
    println!("run {run}\nIt goes on if this command stops. To stop it:");
    println!("  pipe cancel {run} --aws {url}\n");

    let width = pipeline.jobs.keys().map(|id| id.as_str().len()).max();
    let mut jobs = Jobs {
        api: &api,
        run,
        width: width.unwrap_or(0),
        seen: BTreeMap::new(),
    };
    let mut waited_for = None;
    let ended = loop {
        let found = api.call("GET", &format!("/runs/{run}"), None)?;
        let first = found["waiting_for"].as_str().map(String::from);
        if first != waited_for {
            if let Some(first) = &first {
                println!("waiting for run {first} to end");
            }
            waited_for = first;
        }
        let shown = jobs.show(&found)?;
        if found["status"] != "active" && shown {
            break found;
        }
        thread::sleep(EVERY);
    };

    println!();
    let empty = serde_json::Map::new();
    let results = ended["jobs"].as_object().unwrap_or(&empty);
    for (id, job) in results {
        jobs.say(id, &describe(job));
    }
    if let Some(folder) = &options.outputs {
        bring(&api, run, pipeline, results, folder, &state)?;
    }
    let status = ended["status"].as_str().unwrap_or("ended");
    println!("\n{} {status}", pipeline.name);
    Ok(match status {
        "succeeded" => ExitCode::SUCCESS,
        "cancelled" => ExitCode::from(CANCELLED),
        _ => ExitCode::FAILURE,
    })
}

/// Whether any job takes the triggering source, and if so whether one wants
/// Git's folder with it.
fn used(pipeline: &Pipeline) -> Option<bool> {
    let inputs = pipeline.jobs.values().flat_map(|job| &job.inputs);
    let kept = inputs.filter_map(|input| match &input.from {
        Origin::Source(id) => match &pipeline.sources[id] {
            Source::Triggering { keep_git } => Some(*keep_git),
            Source::Git { .. } => None,
        },
        Origin::JobOutput(_) => None,
    });
    kept.reduce(|a, b| a || b)
}

/// The project's own folder, unless another was given for its source.
fn folder(root: &Path, pipeline: &Pipeline, options: &Options) -> Result<PathBuf, String> {
    let mut folder = root.to_path_buf();
    for (name, given) in &options.sources {
        let source = pipeline.sources.iter().find(|(id, _)| id.as_str() == name);
        match source {
            Some((_, Source::Triggering { .. })) => folder = given.into(),
            Some((_, Source::Git { .. })) => {
                return Err(format!("source '{name}' comes from Git on AWS"));
            }
            None => return Err(format!("there is no source '{name}'")),
        }
    }
    Ok(folder)
}

/// Uploads a copy of the checkout. Gives its SHA-256, which is its name.
fn send(api: &Api, checkout: &Checkout, keep_git: bool, state: &Path) -> Result<String, String> {
    let clear = || match fs::remove_dir_all(state) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("{}: {e}", state.display())),
        _ => Ok(()),
    };
    clear()?;
    let files = state.join("source");
    take(&Source::Triggering { keep_git }, Some(checkout), &files)?;
    let file = state.join("source.tar.gz");
    archive::pack_contents(&files, &file)?;
    let hash = archive::hash(&file)?;
    let link = api.call("POST", "/sources", Some(&json!({ "sha256": hash })))?;
    links::upload(&link, &file)?;
    clear()?;
    Ok(hash)
}

fn bring(
    api: &Api,
    run: &str,
    pipeline: &Pipeline,
    results: &serde_json::Map<String, Value>,
    folder: &Path,
    state: &Path,
) -> Result<(), String> {
    let failed = |e: io::Error| e.to_string();
    fs::create_dir_all(state).map_err(failed)?;
    for (id, job) in &pipeline.jobs {
        if results
            .get(id.as_str())
            .is_none_or(|r| r["status"] != "succeeded")
        {
            continue;
        }
        for output in job.outputs.keys() {
            let path = format!("/runs/{run}/jobs/{id}/outputs/{output}");
            let file = state.join("output.tar.gz");
            links::download(&api.call("GET", &path, None)?, &file)?;
            let to = folder.join(id.as_str()).join(output.as_str());
            archive::unpack(&file, &to, false)?;
            fs::remove_file(&file).map_err(failed)?;
            println!("{id} {output}: {}", to.display());
        }
    }
    Ok(())
}

fn describe(job: &Value) -> String {
    let text = |name: &str| job[name].as_str().unwrap_or_default();
    let mut line = text("status").to_string();
    if !text("reason").is_empty() {
        line += &format!(": {}", text("reason"));
    }
    if !text("machine").is_empty() {
        line += &format!(" ({}, {}", text("machine"), text("market"));
        if job["attempt"].as_u64() > Some(1) {
            line += &format!(", attempt {}", job["attempt"]);
        }
        line += ")";
    }
    line
}

/// What has been shown of each job.
struct Jobs<'a> {
    api: &'a Api,
    run: &'a str,
    width: usize,
    seen: BTreeMap<String, Seen>,
}

#[derive(Default)]
struct Seen {
    said: BTreeSet<String>,
    /// Where its log goes on from.
    after: Option<String>,
    /// When it was over, or its log was last added to after that.
    quiet: Option<Instant>,
    /// All of the log has been shown.
    done: bool,
}

impl Jobs<'_> {
    fn say(&self, job: &str, line: &str) {
        // If nobody is reading any more, that's no reason to stop.
        let _ = writeln!(io::stdout(), "{job:width$} | {line}", width = self.width);
    }

    /// Shows what's new. Gives whether that is all there is from the jobs that
    /// are over.
    fn show(&mut self, found: &Value) -> Result<bool, String> {
        let mut all = true;
        for (id, job) in found["jobs"].as_object().into_iter().flatten() {
            let mut seen = self.seen.remove(id).unwrap_or_default();
            let line = describe(job);
            let status = job["status"].as_str().unwrap_or_default();
            let ended = !matches!(status, "pending" | "dispatched" | "running");
            if !ended && status != "pending" && seen.said.insert(line.clone()) {
                self.say(id, &line);
            }
            if job["started"].is_string() && !seen.done {
                let more = self.log(id, &mut seen)?;
                if ended {
                    if more {
                        seen.quiet = None;
                    }
                    let quiet = seen.quiet.get_or_insert_with(Instant::now);
                    seen.done = quiet.elapsed() >= QUIET;
                }
            } else {
                seen.done = ended;
            }
            if seen.done && seen.said.insert(line.clone()) {
                self.say(id, &line);
            }
            all &= seen.done || !ended;
            self.seen.insert(id.clone(), seen);
        }
        Ok(all)
    }

    /// Shows what there is of a log that hasn't been shown. Gives whether
    /// there was any.
    fn log(&self, id: &str, seen: &mut Seen) -> Result<bool, String> {
        let mut more = false;
        let mut place = seen.after.clone();
        loop {
            let mut path = format!("/runs/{}/jobs/{id}/logs", self.run);
            if let Some(after) = &place {
                path += &format!("?after={}", after.replace('/', "%2F"));
            }
            let answer = self.api.call("GET", &path, None)?;
            let lines = answer["lines"].as_array().map_or(&[][..], Vec::as_slice);
            for line in lines {
                self.say(id, line["text"].as_str().unwrap_or_default());
            }
            // The same place again is the end, for now.
            let next = answer["next"].as_str().map(String::from);
            // Only a place after something shown is kept: one from an empty
            // answer could be past lines that are still on their way.
            if !lines.is_empty() {
                more = true;
                seen.after.clone_from(&next);
            }
            if next.is_none() || next == place {
                return Ok(more);
            }
            place = next;
        }
    }
}

struct Api {
    url: String,
    region: String,
    agent: ureq::Agent,
}

impl Api {
    fn new(url: &str) -> Result<Self, String> {
        let url = url.trim_end_matches('/').to_string();
        // https://<id>.execute-api.<region>.amazonaws.com
        let region = url
            .split('.')
            .skip_while(|part| *part != "execute-api")
            .nth(1);
        let local = url.starts_with("http://127.0.0.1:");
        let region = match region {
            Some(region) if url.starts_with("https://") => region,
            None if local => "us-east-1",
            _ => {
                return Err(format!(
                    "{url} isn't the address that `pipe-aws deploy` gave"
                ));
            }
        };
        Ok(Self {
            region: region.into(),
            url,
            agent: agent(Some(Duration::from_secs(40))),
        })
    }

    /// Sends a signed request. Everything here is safe to send again.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let body = body.map(Value::to_string).unwrap_or_default();
        let url = format!("{}{path}", self.url);
        // Asked for each time, as they can run out before a long run does.
        let credentials = credentials()?;
        again(|| {
            let broken = |e: String| Refused::Final(e);
            let headers = self
                .sign(credentials.clone(), method, &url, &body)
                .map_err(broken)?;
            let mut request = ureq::http::Request::builder().method(method).uri(&url);
            // Without this, API Gateway takes it for something that isn't text.
            request = request.header("content-type", "application/json");
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let request = request
                .body(body.as_str())
                .map_err(|e| broken(e.to_string()))?;
            let mut answer = check(self.agent.run(request))?;
            let text = answer
                .body_mut()
                .with_config()
                .limit(64 << 20)
                .read_to_string();
            let text = text.map_err(|e| Refused::ForNow(e.to_string()))?;
            serde_json::from_str(&text).map_err(|e| broken(e.to_string()))
        })
        .map_err(|why| explain(&why))
    }

    fn sign(
        &self,
        credentials: Credentials,
        method: &str,
        url: &str,
        body: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let identity = credentials.into();
        let parameters = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("execute-api")
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build();
        let parameters = parameters.map_err(|e| e.to_string())?.into();
        let body = SignableBody::Bytes(body.as_bytes());
        let request = SignableRequest::new(method, url, std::iter::empty(), body);
        let signed = sign(request.map_err(|e| e.to_string())?, &parameters);
        let (instructions, _) = signed.map_err(|e| e.to_string())?.into_parts();
        let headers = instructions.headers();
        Ok(headers.map(|(n, v)| (n.into(), v.into())).collect())
    }
}

/// The platform's own reasons, if it gave some.
fn explain(why: &str) -> String {
    let body = why.split_once(": ").map(|(_, body)| body);
    let body: Option<Value> = body.and_then(|b| serde_json::from_str(b).ok());
    let errors = body.as_ref().and_then(|b| b["errors"].as_array());
    match errors {
        Some(errors) => {
            let errors = errors.iter().filter_map(Value::as_str);
            errors.collect::<Vec<_>>().join("\n  ")
        }
        None => format!("the platform answered {why}"),
    }
}

/// Those that the `aws` command uses, however it gets them.
fn credentials() -> Result<Credentials, String> {
    let mut command = Command::new("aws");
    command.args(["configure", "export-credentials", "--format", "process"]);
    let ran = command.stderr(Stdio::inherit()).output();
    let ran = ran.map_err(|e| format!("can't run the aws command: {e}"))?;
    let found: Value = match ran.status.success() {
        true => serde_json::from_slice(&ran.stdout).map_err(|e| e.to_string())?,
        false => return Err("the aws command has no credentials; try `aws login`".into()),
    };
    let text = |name: &str| found[name].as_str().map(String::from);
    let (Some(id), Some(secret)) = (text("AccessKeyId"), text("SecretAccessKey")) else {
        return Err("the aws command gave no credentials".into());
    };
    Ok(Credentials::new(
        id,
        secret,
        text("SessionToken"),
        None,
        "aws",
    ))
}
