//! Running one job.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pipeline_ir::{
    CacheBase, Command as Run, ContextValue, Environment, Id, Input, Job, JobOutput, Origin,
    OutputKind, RunOn, Value,
};
use sha2::{Digest, Sha256};

use crate::files;
use crate::process::{self, Ended, Sink, Stop};
use crate::run::{Attempt, Event, Outcome, Shared};

/// Only what a command needs to find its tools and speak the user's language.
/// Everything else a job uses it must declare.
const INHERITED: [&str; 7] = [
    "PATH", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE",
];

/// Installing two toolchains at once confuses rustup.
static RUSTUP: Mutex<()> = Mutex::new(());

struct Running<'a> {
    shared: &'a Shared,
    id: &'a Id,
    job: &'a Job,
    stop: &'a Stop,
    folder: PathBuf,
    say: Sink,
}

/// Why an attempt didn't succeed.
enum Trouble {
    /// A command failed, which may be tried again.
    Failed(String),
    /// Trying again would be no use.
    Broken(String),
    Stopped,
}

impl From<String> for Trouble {
    fn from(why: String) -> Self {
        Trouble::Broken(why)
    }
}

/// Runs a job, trying again as often as it allows.
pub fn run(shared: &Shared, id: &Id, stop: &Stop) -> Outcome {
    match Running::new(shared, id, stop) {
        Ok(running) => running.attempts(),
        Err(why) => Outcome::Failed(why),
    }
}

/// Runs one attempt at a job. Whether to try again is someone else's affair.
pub fn run_once(shared: &Shared, id: &Id, stop: &Stop, attempt: u64) -> Attempt {
    let running = match Running::new(shared, id, stop) {
        Ok(running) => running,
        Err(why) => return Attempt::Broken(why),
    };
    match running.attempt(attempt) {
        Ok(()) => Attempt::Succeeded,
        Err(Trouble::Stopped) => Attempt::Cancelled,
        Err(Trouble::Failed(why)) => Attempt::Failed(why),
        Err(Trouble::Broken(why)) => Attempt::Broken(why),
    }
}

impl<'a> Running<'a> {
    fn new(shared: &'a Shared, id: &'a Id, stop: &'a Stop) -> Result<Self, String> {
        let folder = shared.job_folder(id);
        files::at(&folder, fs::create_dir_all(&folder))?;
        let log = Mutex::new(files::at(&folder, File::create(folder.join("log")))?);
        let (listener, secrets, name) =
            (shared.listener.clone(), shared.secrets.clone(), id.clone());
        let say: Sink = Arc::new(move |line: &str| {
            let mut line = line.to_string();
            for secret in secrets.values() {
                for part in secret.lines().filter(|part| !part.trim().is_empty()) {
                    line = line.replace(part, "***");
                }
            }
            // Held while telling the listener too, so both have the same order.
            let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(log, "{line}");
            listener(Event::Line {
                job: &name,
                line: &line,
            });
        });
        let job = &shared.pipeline.jobs[id];
        Ok(Self {
            shared,
            id,
            job,
            stop,
            folder,
            say,
        })
    }

    fn attempts(&self) -> Outcome {
        let last = self.job.retry.command_failure + 1;
        for attempt in 1.. {
            let result = self.attempt(attempt);
            // Even after a failure: what was built is still worth having.
            if let Err(why) = self.put_caches_away() {
                (self.say)(&format!("couldn't keep a cache: {why}"));
            }
            match result {
                Ok(()) => {
                    self.tidy();
                    return Outcome::Succeeded;
                }
                Err(Trouble::Stopped) => return Outcome::Cancelled,
                Err(Trouble::Broken(why)) => return Outcome::Failed(why),
                Err(Trouble::Failed(why)) if attempt == last => return Outcome::Failed(why),
                Err(Trouble::Failed(why)) => {
                    let wait = Duration::from_secs(self.job.retry.backoff_seconds);
                    (self.say)(&format!("{why}; trying again in {wait:?}"));
                    self.stop.sleep(wait);
                    if self.stop.asked() {
                        return Outcome::Cancelled;
                    }
                }
            }
        }
        unreachable!("the last attempt returns")
    }

    /// Leaves only the log and outputs. A failed job's files stay, to look at.
    fn tidy(&self) {
        for name in ["workspace", "home", "tmp", "checkpoint"] {
            if let Err(why) = files::remove(&self.folder.join(name)) {
                (self.say)(&format!("couldn't tidy up: {why}"));
            }
        }
    }

    fn workspace(&self) -> PathBuf {
        self.folder.join("workspace")
    }

    fn attempt(&self, attempt: u64) -> Result<(), Trouble> {
        self.lay_out()?;
        if let Environment::Machine { toolchain_files } = &self.job.environment {
            for file in toolchain_files {
                self.toolchain(&self.workspace().join(file.as_str()))?;
            }
        }
        self.actions(attempt)?;
        self.collect()?;
        Ok(())
    }

    /// Makes the job's folders afresh, with its inputs and caches in place.
    fn lay_out(&self) -> Result<(), String> {
        let workspace = self.workspace();
        let checkpoint = self.job.checkpoint.as_ref().map(|c| {
            let saved = self.folder.join("checkpoint");
            (workspace.join(c.path.as_str()), saved)
        });
        if let Some((path, saved)) = &checkpoint
            && path.exists()
        {
            files::remove(saved)?;
            files::rename(path, saved)?;
        }
        for name in ["workspace", "home", "tmp", "outputs"] {
            let folder = self.folder.join(name);
            files::remove(&folder)?;
            files::at(&folder, fs::create_dir_all(&folder))?;
        }
        // Sources first: an output may go inside one.
        let from_source = |input: &&Input| matches!(input.from, Origin::Source(_));
        let (sources, outputs): (Vec<_>, Vec<_>) = self.job.inputs.iter().partition(from_source);
        for input in sources.into_iter().chain(outputs) {
            let from = match &input.from {
                Origin::Source(id) => self.shared.source_folder(id),
                Origin::JobOutput(JobOutput { job, output }) => {
                    self.shared.output_path(job, output)
                }
            };
            files::copy(&from, &workspace.join(input.path.as_str()))?;
        }
        if let Some((path, saved)) = &checkpoint
            && saved.exists()
        {
            files::remove(path)?;
            files::rename(saved, path)?;
        }
        self.bring_caches()
    }

    /// Each path of each cache: where the job has it, and where it's kept.
    fn cached(&self) -> impl Iterator<Item = (PathBuf, PathBuf)> {
        self.job
            .dependency_caches
            .iter()
            .flat_map(move |(id, cache)| {
                let kept = self.shared.cache_folder(self.id, id);
                cache.paths.iter().enumerate().map(move |(n, path)| {
                    let base = self.folder.join(match path.base {
                        CacheBase::Workspace => "workspace",
                        CacheBase::Home => "home",
                    });
                    (base.join(path.path.as_str()), kept.join(n.to_string()))
                })
            })
    }

    /// Moves caches in, dropping those kept for other key files.
    fn bring_caches(&self) -> Result<(), String> {
        for (id, cache) in &self.job.dependency_caches {
            let mut hash = Sha256::new();
            for file in &cache.key_files {
                let path = self.workspace().join(file.as_str());
                let bytes = files::at(&path, fs::read(&path))
                    .map_err(|e| format!("can't read a key file of cache '{id}': {e}"))?;
                hash.update(Sha256::digest(&bytes));
            }
            // The paths too: what's kept is only numbered.
            hash.update(format!("{:?}", cache.paths));
            let key: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
            let kept = self.shared.cache_folder(self.id, id);
            let same = fs::read_to_string(kept.join("key")).is_ok_and(|k| k == key);
            if !same || !self.shared.use_caches {
                files::remove(&kept)?;
                files::at(&kept, fs::create_dir_all(&kept))?;
                files::at(&kept, fs::write(kept.join("key"), key))?;
            }
        }
        for (path, kept) in self.cached() {
            if !kept.exists() {
                continue;
            }
            if path.exists() {
                (self.say)(&format!(
                    "not using a cache: {} came with the inputs",
                    path.display()
                ));
            } else {
                files::rename(&kept, &path)?;
            }
        }
        Ok(())
    }

    fn put_caches_away(&self) -> Result<(), String> {
        for (path, kept) in self.cached() {
            // Without a key the job never got as far as using it.
            let keyed = kept.with_file_name("key").exists();
            if keyed && path.exists() {
                files::remove(&kept)?;
                files::rename(&path, &kept)?;
            }
        }
        Ok(())
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command.env_clear();
        for name in INHERITED {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("HOME", self.folder.join("home"))
            .env("TMPDIR", self.folder.join("tmp"));
        // The user's own toolchains, rather than downloading them each time.
        let rustup = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".rustup")));
        if let Some(folder) = rustup {
            command.env("RUSTUP_HOME", folder);
        }
        command
    }

    fn toolchain(&self, file: &Path) -> Result<(), Trouble> {
        if !file.is_file() {
            let why = format!("there is no toolchain file {}", file.display());
            return Err(Trouble::Broken(why));
        }
        let mut command = self.command("rustup");
        command
            .args(["toolchain", "install", "--no-self-update"])
            .current_dir(file.parent().expect("a file is in a folder"));
        let _one = RUSTUP.lock().unwrap_or_else(|e| e.into_inner());
        match process::run(command, self.stop, None, Duration::ZERO, &self.say)? {
            Ended::Exited(status) if status.success() => Ok(()),
            Ended::Exited(status) => Err(Trouble::Failed(format!(
                "installing the toolchain {}",
                process::failure(status)
            ))),
            Ended::TimedOut | Ended::Stopped => Err(Trouble::Stopped),
        }
    }

    fn actions(&self, attempt: u64) -> Result<(), Trouble> {
        let limit = Duration::from_secs(self.job.timeout_seconds);
        // None is further off than the clock goes.
        let deadline = Instant::now().checked_add(limit);
        let grace = Duration::from_secs(self.job.cancel_grace_seconds);
        let mut failed: Option<String> = None;
        for action in &self.job.actions {
            let wanted = match action.run_on {
                RunOn::Success => failed.is_none(),
                RunOn::Failure => failed.is_some(),
                RunOn::Always => true,
            };
            if !wanted {
                continue;
            }
            if self.stop.asked() {
                return Err(Trouble::Stopped);
            }
            let mut command = match &action.command {
                Run::Shell { script } => {
                    let mut bash = self.command("bash");
                    bash.args(["--noprofile", "--norc", "-euo", "pipefail", "-c", script]);
                    bash
                }
                Run::Exec { argv } => {
                    let mut command = self.command(&argv[0]);
                    command.args(&argv[1..]);
                    command
                }
            };
            let mut folder = self.workspace();
            if let Some(inside) = &action.working_directory {
                folder.push(inside.as_str());
            }
            for (name, value) in &action.env {
                command.env(name.as_str(), self.value(value, attempt));
            }
            command.current_dir(&folder);
            (self.say)(&format!("== {}", action.id));
            let ended = if folder.is_dir() {
                process::run(command, self.stop, deadline, grace, &self.say)
            } else {
                Err(format!("there is no folder {}", folder.display()))
            };
            let why = match ended {
                Ok(Ended::Exited(status)) if status.success() => continue,
                Ok(Ended::Exited(status)) => process::failure(status),
                Ok(Ended::Stopped) => return Err(Trouble::Stopped),
                // The limit is the whole job's, so nothing more runs.
                Ok(Ended::TimedOut) => {
                    return Err(Trouble::Failed(format!(
                        "ran out of time in '{}', after {limit:?}",
                        action.id
                    )));
                }
                Err(why) => why,
            };
            (self.say)(&format!("== {} {why}", action.id));
            // The first failure is the one to report.
            failed.get_or_insert(format!("'{}' {why}", action.id));
        }
        match failed {
            None => Ok(()),
            Some(why) => Err(Trouble::Failed(why)),
        }
    }

    fn value(&self, value: &Value, attempt: u64) -> String {
        match value {
            Value::Literal(text) => text.clone(),
            Value::Param(id) => self.shared.start.parameters[id].to_string(),
            Value::Secret(id) => self.shared.secrets[id].clone(),
            Value::Context(context) => match context {
                ContextValue::RunId => self.shared.run_id.clone(),
                ContextValue::JobId => self.id.to_string(),
                ContextValue::Attempt => attempt.to_string(),
                ContextValue::Commit => self.shared.commit.clone(),
                ContextValue::Branch => self.shared.start.branch.clone(),
            },
        }
    }

    /// Takes a copy of each output, checking that it is what was promised.
    fn collect(&self) -> Result<(), String> {
        for (id, output) in &self.job.outputs {
            let path = self.workspace().join(output.path.as_str());
            let (right, kind) = match output.kind {
                OutputKind::File => (path.is_file(), "file"),
                OutputKind::Directory => (path.is_dir(), "folder"),
            };
            if !right || path.is_symlink() {
                return Err(format!(
                    "left no {kind} '{}' for output '{id}'",
                    output.path
                ));
            }
            files::copy(&path, &self.shared.output_path(self.id, id))?;
        }
        Ok(())
    }
}
