//! Jobs: a machine, some files, and commands to run.

use std::collections::BTreeMap;
use std::panic::Location;
use std::rc::Rc;
use std::time::Duration;

use pipeline_ir as ir;
use pipeline_ir::{EnvName, Id, RelPath};

use crate::condition::{Condition, Param};
use crate::pipeline::{At, Secret, Shared, Source, State};

const GIB: u64 = 1 << 30;

/// The least a machine must have: 2 CPUs, 4 GiB of memory and 12 GiB of disk
/// unless changed.
#[derive(Clone, Debug)]
pub struct Machine(ir::Requires);

impl Machine {
    pub fn linux(arch: ir::Arch) -> Self {
        Self::new(ir::Os::Linux, arch)
    }

    pub fn macos(arch: ir::Arch) -> Self {
        Self::new(ir::Os::Macos, arch)
    }

    /// Whatever is cheapest or nearest.
    pub fn any() -> Self {
        Self::new(ir::Os::Any, ir::Arch::Any)
    }

    fn new(os: ir::Os, arch: ir::Arch) -> Self {
        Self(ir::Requires {
            os,
            arch,
            cpus: 2,
            memory_bytes: 4 * GIB,
            disk_bytes: 12 * GIB,
        })
    }

    pub fn cpus(mut self, n: u64) -> Self {
        self.0.cpus = n;
        self
    }

    pub fn memory_gib(mut self, n: u64) -> Self {
        self.0.memory_bytes = n.saturating_mul(GIB);
        self
    }

    pub fn disk_gib(mut self, n: u64) -> Self {
        self.0.disk_bytes = n.saturating_mul(GIB);
        self
    }
}

/// A job as described so far. What's `None` depends on the rest of the job,
/// so it is settled at the end.
#[derive(Clone)]
pub(crate) struct Draft {
    job: ir::Job,
    /// What each of the job's actions was made from.
    commands: Vec<Command>,
    capacity: Option<ir::Capacity>,
    infrastructure_loss: Option<u64>,
    backoff_seconds: Option<u64>,
    working_directory: Option<RelPath>,
    /// The folder that paths start in, if not the workspace.
    checkout: Option<RelPath>,
    /// Whether any path has been given, so that a checkout is too late.
    has_paths: bool,
}

impl Draft {
    pub fn new(machine: Machine) -> Self {
        Self {
            job: ir::Job {
                description: String::new(),
                requires: machine.0,
                capacity: ir::Capacity::SpotPreferred,
                environment: ir::Environment::Machine {
                    toolchain_files: Vec::new(),
                },
                inputs: Vec::new(),
                needs: Vec::new(),
                run_on: ir::RunOn::Success,
                when: None,
                actions: Vec::new(),
                outputs: BTreeMap::new(),
                timeout_seconds: 60 * 60,
                cancel_grace_seconds: 10,
                retry: ir::Retry {
                    infrastructure_loss: 0,
                    command_failure: 0,
                    backoff_seconds: 0,
                },
                external_effects: false,
                allow_failure: false,
                checkpoint: None,
                result_cache: false,
                dependency_caches: BTreeMap::new(),
                extensions: BTreeMap::new(),
            },
            commands: Vec::new(),
            capacity: None,
            infrastructure_loss: None,
            backoff_seconds: None,
            working_directory: None,
            checkout: None,
            has_paths: false,
        }
    }

    /// A path in the workspace. It starts in the checkout, if there is one,
    /// and `../` is then the workspace itself.
    fn path(&mut self, state: &mut State, at: &str, text: &str, place: At) -> RelPath {
        self.has_paths = true;
        match &self.checkout {
            // Left as it is, to be refused as it was written.
            Some(_) if text.starts_with('/') => state.path(at, text, place),
            Some(folder) => match text.strip_prefix("../") {
                Some(beside) => state.path(at, beside, place),
                None => state.path(at, &format!("{folder}/{text}"), place),
            },
            None => state.path(at, text, place),
        }
    }

    /// The action a command comes to, and the command without its mistakes, so
    /// that changing it doesn't report them again.
    fn action(
        &mut self,
        state: &mut State,
        at: &str,
        id: Id,
        mut command: Command,
    ) -> (ir::Action, Command) {
        let mut action = ir::Action {
            id,
            command: command.ir.clone(),
            working_directory: None,
            env: BTreeMap::new(),
            run_on: command.run_on,
        };
        if let Some((path, place)) = &command.working_directory {
            let mistakes = state.mistakes.len();
            action.working_directory = Some(self.path(state, at, path, place));
            if state.mistakes.len() > mistakes {
                command.working_directory = None;
            }
        }
        let mut given: Vec<(usize, (String, EnvValue, At))> = Vec::new();
        for (n, (name, value, place)) in command.env.into_iter().enumerate() {
            match EnvName::try_from(name.clone()) {
                Err(problem) => state.mistake(at, problem, place),
                Ok(key) => {
                    action.env.insert(key, value.ir.clone());
                    let earlier = given.iter().position(|(_, (other, ..))| *other == name);
                    if let Some(earlier) = earlier {
                        let (n, _) = given.remove(earlier);
                        // Changing a command may give a variable another value.
                        if n >= command.inherited {
                            let message = format!("action '{}' sets {name} twice", action.id);
                            state.mistake(at, message, place);
                        }
                    }
                    given.push((n, (name, value, place)));
                }
            }
        }
        command.env = given.into_iter().map(|(_, value)| value).collect();
        (action, command)
    }

    pub fn finish(&self) -> ir::Job {
        let mut job = self.job.clone();
        // Doing it twice might publish twice.
        let once = job.external_effects;
        job.capacity = self.capacity.unwrap_or(if once {
            ir::Capacity::OnDemand
        } else {
            ir::Capacity::SpotPreferred
        });
        let retry = &mut job.retry;
        retry.infrastructure_loss = self.infrastructure_loss.unwrap_or(if once { 0 } else { 2 });
        let retries = retry.infrastructure_loss > 0 || retry.command_failure > 0;
        retry.backoff_seconds = self.backoff_seconds.unwrap_or(if retries { 10 } else { 0 });
        for action in &mut job.actions {
            if action.working_directory.is_none() {
                action.working_directory = self.working_directory.clone();
            }
        }
        job
    }
}

/// The unit that is scheduled, retried and given a machine. Its commands run
/// in order, in one workspace.
///
/// Unless changed it may take an hour, has 10 seconds to stop when cancelled,
/// and starts again up to twice if its machine is lost.
///
/// Every method gives the job back, so a job can be written as one chain. It
/// is a handle: a clone is the same job, and [`copy`](Self::copy) makes another.
#[derive(Clone)]
pub struct Job {
    pub(crate) owner: Shared,
    pub(crate) id: Id,
}

impl Job {
    fn edit(&self, change: impl FnOnce(&mut Draft)) -> Self {
        self.with(|_, draft, _| change(draft))
    }

    /// Changes the job, with the pipeline there to report mistakes to.
    fn with(&self, change: impl FnOnce(&mut State, &mut Draft, &str)) -> Self {
        let mut state = self.owner.borrow_mut();
        let mut draft = state.jobs.remove(&self.id).expect("a handle's job exists");
        change(&mut state, &mut draft, &format!("jobs.{}", self.id));
        state.jobs.insert(self.id.clone(), draft);
        self.clone()
    }

    /// Whether something declared elsewhere can be used in this job.
    fn owns(&self, owner: &Shared, what: &str, place: At) -> bool {
        if Rc::ptr_eq(&self.owner, owner) {
            return true;
        }
        let other = owner.borrow().name.clone();
        let message = format!("uses {what} of another pipeline, '{other}'");
        let at = format!("jobs.{}", self.id);
        self.owner.borrow_mut().mistake(&at, message, place);
        false
    }

    pub fn description(&self, text: &str) -> Self {
        self.edit(|d| d.job.description = text.into())
    }

    /// Puts a source in a folder with its name, and starts there: commands run
    /// in it, and every path given to the job is from it. A path that starts
    /// with `../` is beside it. This comes before the job's other paths.
    #[track_caller]
    pub fn checkout(&self, source: &Source) -> Self {
        let place = Location::caller();
        if !self.owns(&source.owner, &format!("source '{}'", source.id), place) {
            return self.clone();
        }
        self.with(|state, draft, at| {
            if draft.checkout.is_some() {
                let message = "a job has one checkout; put other sources beside it with `input`";
                return state.mistake(at, message, place);
            }
            if draft.has_paths {
                let message =
                    "the checkout must come before the job's other paths, which start there";
                return state.mistake(at, message, place);
            }
            let folder = state.path(at, source.id.as_str(), place);
            draft.job.inputs.push(ir::Input {
                from: ir::Origin::Source(source.id.clone()),
                path: folder.clone(),
            });
            draft.working_directory = Some(folder.clone());
            draft.checkout = Some(folder);
        })
    }

    /// Puts a [`Source`], or another job's [`Output`], at `path` in the
    /// workspace. Taking an output also waits for the job that makes it.
    #[track_caller]
    pub fn input(&self, from: impl Into<Input>, path: &str) -> Self {
        let (place, from) = (Location::caller(), from.into());
        if !self.owns(&from.owner, &from.what, place) {
            return self.clone();
        }
        self.with(|state, draft, at| {
            let path = draft.path(state, at, path, place);
            draft.job.inputs.push(ir::Input {
                from: from.origin,
                path,
            });
        })
    }

    /// Waits for a job without taking anything from it.
    #[track_caller]
    pub fn needs(&self, job: &Job) -> Self {
        if !self.owns(&job.owner, &format!("job '{}'", job.id), Location::caller()) {
            return self.clone();
        }
        self.edit(|d| {
            if !d.job.needs.contains(&job.id) {
                d.job.needs.push(job.id.clone());
            }
        })
    }

    /// Where commands run, unless they say otherwise. The workspace itself
    /// if this isn't called.
    #[track_caller]
    pub fn working_directory(&self, path: &str) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            draft.working_directory = Some(draft.path(state, at, path, place));
        })
    }

    /// Adds a command: a script for bash, or an [`sh`] or [`program`] with
    /// settings of its own.
    ///
    /// What follows in the chain is about the job, not the command. So
    /// `.run("tell", sh("./tell").on_failure())` runs one command after a
    /// failure, and `.run("tell", "./tell").on_failure()` the whole job.
    #[track_caller]
    pub fn run(&self, name: &str, command: impl Into<Command>) -> Self {
        let place = Location::caller();
        let command = self.given(command.into());
        self.with(|state, draft, at| {
            let id = state.id(at, name, place);
            let (action, command) = draft.action(state, at, id, command);
            draft.job.actions.push(action);
            draft.commands.push(command);
        })
    }

    /// The command without the values it can't be given, which are mistakes.
    fn given(&self, mut command: Command) -> Command {
        command.env.retain(|(_, value, place)| {
            let owner = value.owner.as_ref();
            owner.is_none_or(|owner| self.owns(owner, &value.what, place))
        });
        command
    }

    /// Alters a command that the job already has, which keeps its name and its
    /// place among the others:
    ///
    /// ```no_run
    /// # use pipeline_api::*;
    /// # fn f(job: &Job) {
    /// job.change("test", |test| test.env("RUST_BACKTRACE", "1"));
    /// job.change("clippy", |_| sh("cargo clippy"));
    /// # }
    /// ```
    #[track_caller]
    pub fn change(&self, name: &str, how: impl FnOnce(Command) -> Command) -> Self {
        let Some(index) = self.find(name, Location::caller()) else {
            return self.clone();
        };
        let mut command = self.owner.borrow().jobs[&self.id].commands[index].clone();
        command.inherited = command.env.len();
        let command = self.given(how(command));
        self.with(|state, draft, at| {
            let id = draft.job.actions[index].id.clone();
            let (action, command) = draft.action(state, at, id, command);
            draft.job.actions[index] = action;
            draft.commands[index] = command;
        })
    }

    /// Leaves out a command that the job already has.
    #[track_caller]
    pub fn without(&self, name: &str) -> Self {
        match self.find(name, Location::caller()) {
            None => self.clone(),
            Some(index) => self.edit(|d| {
                d.job.actions.remove(index);
                let _ = d.commands.remove(index);
            }),
        }
    }

    /// Which command has this name. That none has is a mistake.
    fn find(&self, name: &str, place: At) -> Option<usize> {
        let mut found = None;
        self.with(|state, draft, at| {
            let actions = &draft.job.actions;
            found = actions.iter().position(|a| a.id.as_str() == name);
            if found.is_none() {
                let names: Vec<&str> = actions.iter().map(|a| a.id.as_str()).collect();
                let names = match names.is_empty() {
                    true => "none yet".into(),
                    false => names.join(", "),
                };
                state.mistake(
                    at,
                    format!("no command '{name}'; there are: {names}"),
                    place,
                );
            }
        });
        found
    }

    /// Another job, the same as this one is now but for its name. Changing
    /// either afterwards leaves the other as it is.
    #[track_caller]
    pub fn copy(&self, name: &str) -> Self {
        let mut state = self.owner.borrow_mut();
        let id = state.declare("jobs", name, Location::caller());
        let draft = state.jobs[&self.id].clone();
        state.jobs.insert(id.clone(), draft);
        state.copy_places(&format!("jobs.{}.", self.id), &format!("jobs.{id}."));
        Self {
            owner: self.owner.clone(),
            id,
        }
    }

    /// Uses another machine than the one the job was made with.
    pub fn machine(&self, machine: Machine) -> Self {
        self.edit(|d| d.job.requires = machine.0)
    }

    /// Hands the job to a function, so that what several jobs share can be
    /// part of a chain.
    pub fn apply(&self, shared: impl FnOnce(Self) -> Self) -> Self {
        shared(self.clone())
    }

    /// Leaves a file for other jobs, kept for 14 days.
    #[track_caller]
    pub fn file(&self, name: &str, path: &str) -> Output {
        self.leave(name, path, ir::OutputKind::File, Location::caller())
    }

    /// Leaves a folder for other jobs, kept for 14 days.
    #[track_caller]
    pub fn directory(&self, name: &str, path: &str) -> Output {
        self.leave(name, path, ir::OutputKind::Directory, Location::caller())
    }

    /// An output that the job already has, such as one it was copied with.
    #[track_caller]
    pub fn output(&self, name: &str) -> Output {
        let place = Location::caller();
        let mut id = None;
        self.with(|state, draft, at| {
            let outputs = &draft.job.outputs;
            id = outputs.keys().find(|id| id.as_str() == name).cloned();
            if id.is_none() {
                state.mistake(at, format!("no output '{name}'"), place);
                id = Some(state.stand_in());
            }
        });
        Output {
            job: self.clone(),
            id: id.expect("set above"),
        }
    }

    fn leave(&self, name: &str, path: &str, kind: ir::OutputKind, place: At) -> Output {
        let mut id = None;
        self.with(|state, draft, at| {
            let name = state.declare(&format!("{at}.outputs"), name, place);
            let output = ir::Output {
                path: draft.path(state, at, path, place),
                kind,
                retention_days: 14,
            };
            draft.job.outputs.insert(name.clone(), output);
            id = Some(name);
        });
        Output {
            job: self.clone(),
            id: id.expect("set above"),
        }
    }

    /// Installs the Rust toolchain a `rust-toolchain.toml` names.
    #[track_caller]
    pub fn toolchain_file(&self, path: &str) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            let path = draft.path(state, at, path, place);
            match &mut draft.job.environment {
                ir::Environment::Machine { toolchain_files } => toolchain_files.push(path),
                ir::Environment::Container { .. } => {
                    state.mistake(at, "a container brings its own toolchain", place);
                }
            }
        })
    }

    /// Sets the job up for the Cargo project it checked out: installs the
    /// toolchain that `rust-toolchain.toml` names, and keeps a
    /// [`DependencyCache::cargo`] called `cargo`.
    #[track_caller]
    pub fn rust_project(&self) -> Self {
        self.toolchain_file("rust-toolchain.toml")
            .cache("cargo", DependencyCache::cargo())
    }

    /// Runs in an image, which must be pinned: `name@sha256:...`.
    #[track_caller]
    pub fn container(&self, image: &str) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            if matches!(&draft.job.environment, ir::Environment::Machine { toolchain_files } if !toolchain_files.is_empty())
            {
                state.mistake(at, "a container brings its own toolchain", place);
            }
            draft.job.environment = ir::Environment::Container {
                image: image.into(),
            };
        })
    }

    /// Skips the job unless this holds. Called again, every condition must.
    #[track_caller]
    pub fn when(&self, condition: Condition) -> Self {
        let place = Location::caller();
        if !condition
            .owners
            .iter()
            .all(|owner| self.owns(owner, "a parameter", place))
        {
            return self.clone();
        }
        self.edit(|d| {
            d.job.when = Some(match d.job.when.take() {
                None => condition.ir,
                Some(earlier) => ir::Condition::All(vec![earlier, condition.ir]),
            });
        })
    }

    /// Runs only if a job before it failed.
    pub fn on_failure(&self) -> Self {
        self.edit(|d| d.job.run_on = ir::RunOn::Failure)
    }

    /// Runs whatever happened before it, unless the run was cancelled.
    pub fn always(&self) -> Self {
        self.edit(|d| d.job.run_on = ir::RunOn::Always)
    }

    /// The run carries on as if the job had succeeded when it fails.
    pub fn allow_failure(&self) -> Self {
        self.edit(|d| d.job.allow_failure = true)
    }

    /// Says the job changes something outside the run, such as a website.
    /// Local runs leave it out unless asked. It isn't started again if its
    /// machine is lost, and uses On-Demand capacity, unless you say otherwise.
    pub fn external_effects(&self) -> Self {
        self.edit(|d| d.job.external_effects = true)
    }

    /// Uses capacity that isn't taken away part way through.
    pub fn on_demand(&self) -> Self {
        self.edit(|d| d.capacity = Some(ir::Capacity::OnDemand))
    }

    /// Uses Spot capacity where there is some.
    pub fn spot(&self) -> Self {
        self.edit(|d| d.capacity = Some(ir::Capacity::SpotPreferred))
    }

    #[track_caller]
    pub fn timeout(&self, limit: Duration) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            draft.job.timeout_seconds = whole(state, at, limit, place);
        })
    }

    /// How long a cancelled command has to stop.
    #[track_caller]
    pub fn cancel_grace(&self, limit: Duration) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            draft.job.cancel_grace_seconds = whole(state, at, limit, place);
        })
    }

    /// How often to start again after losing the machine.
    pub fn retry_lost_machine(&self, times: u64) -> Self {
        self.edit(|d| d.infrastructure_loss = Some(times))
    }

    /// How often to start again after a command fails. Never, unless asked.
    pub fn retry_failure(&self, times: u64) -> Self {
        self.edit(|d| d.job.retry.command_failure = times)
    }

    /// How long to wait before starting again.
    #[track_caller]
    pub fn retry_after(&self, wait: Duration) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            draft.backoff_seconds = Some(whole(state, at, wait, place));
        })
    }

    /// Saves a folder while the job runs, and puts it back before the next
    /// attempt. The job must cope with a copy taken part way through a write.
    #[track_caller]
    pub fn checkpoint(&self, path: &str, every: Duration) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            draft.job.checkpoint = Some(ir::Checkpoint {
                path: draft.path(state, at, path, place),
                interval_seconds: whole(state, at, every, place),
            });
        })
    }

    /// Keeps files between runs to save time. The result must be the same
    /// without them.
    #[track_caller]
    pub fn cache(&self, name: &str, cache: DependencyCache) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            let name = state.declare(&format!("{at}.caches"), name, place);
            let paths = cache.paths.iter().map(|(base, path)| ir::CachePath {
                base: *base,
                path: match base {
                    ir::CacheBase::Home => state.path(at, path, place),
                    ir::CacheBase::Workspace => draft.path(state, at, path, place),
                },
            });
            let paths = paths.collect();
            let key_files = cache
                .key_files
                .iter()
                .map(|path| draft.path(state, at, path, place))
                .collect();
            draft
                .job
                .dependency_caches
                .insert(name, ir::DependencyCache { paths, key_files });
        })
    }

    /// Lets an earlier result stand in for running the job. This asserts that
    /// the job depends on nothing it doesn't declare.
    pub fn result_cache(&self) -> Self {
        self.edit(|d| d.job.result_cache = true)
    }

    /// Settings only one backend understands.
    #[track_caller]
    pub fn extension(&self, backend: &str, settings: serde_json::Value) -> Self {
        let place = Location::caller();
        self.with(|state, draft, at| {
            if let Some((id, map)) = state.extension(at, backend, settings, place) {
                draft.job.extensions.insert(id, map);
            }
        })
    }
}

/// The IR counts in seconds.
fn whole(state: &mut State, at: &str, time: Duration, place: At) -> u64 {
    if time.subsec_nanos() != 0 {
        state.mistake(
            at,
            format!("{time:?} is not a whole number of seconds"),
            place,
        );
    }
    time.as_secs()
}

/// What a job can start with.
pub struct Input {
    owner: Shared,
    origin: ir::Origin,
    what: String,
}

impl From<&Source> for Input {
    fn from(source: &Source) -> Self {
        Self {
            owner: source.owner.clone(),
            origin: ir::Origin::Source(source.id.clone()),
            what: format!("source '{}'", source.id),
        }
    }
}

impl From<&Output> for Input {
    fn from(output: &Output) -> Self {
        Self {
            owner: output.job.owner.clone(),
            origin: ir::Origin::JobOutput(ir::JobOutput {
                job: output.job.id.clone(),
                output: output.id.clone(),
            }),
            what: format!("output '{}'", output.id),
        }
    }
}

/// Files a job leaves for others.
#[derive(Clone)]
pub struct Output {
    job: Job,
    id: Id,
}

impl Output {
    pub fn keep_days(self, days: u64) -> Self {
        self.job.edit(|d| {
            if let Some(output) = d.job.outputs.get_mut(&self.id) {
                output.retention_days = days;
            }
        });
        self
    }

    /// The job that makes it.
    pub fn job(&self) -> &Job {
        &self.job
    }
}

/// A command for [`Job::run`]. Text alone is a script, as from [`sh`].
#[derive(Clone)]
#[must_use = "give it to `Job::run`"]
pub struct Command {
    ir: ir::Command,
    working_directory: Option<(String, At)>,
    env: Vec<(String, EnvValue, At)>,
    run_on: ir::RunOn,
    /// How many of `env` are from before a [`Job::change`], which may replace
    /// them.
    inherited: usize,
}

/// A script for bash, which stops at the first error, unset variable or failed
/// pipe. Give it data through [`Command::env`], never by building the script
/// from it.
pub fn sh(script: impl Into<String>) -> Command {
    Command::new(ir::Command::Shell {
        script: script.into(),
    })
}

/// A program and its arguments, run with no shell.
pub fn program<'a>(argv: impl IntoIterator<Item = &'a str>) -> Command {
    Command::new(ir::Command::Exec {
        argv: argv.into_iter().map(String::from).collect(),
    })
}

impl Command {
    fn new(ir: ir::Command) -> Self {
        Self {
            ir,
            working_directory: None,
            env: Vec::new(),
            run_on: ir::RunOn::Success,
            inherited: 0,
        }
    }

    /// Runs another script, with the settings this has.
    pub fn script(mut self, script: impl Into<String>) -> Self {
        self.ir = sh(script).ir;
        self
    }

    /// Sets an environment variable to text, or to a [`Param`], [`Secret`] or
    /// [`Context`](crate::Context) value.
    #[track_caller]
    pub fn env(mut self, name: &str, value: impl Into<EnvValue>) -> Self {
        self.env
            .push((name.into(), value.into(), Location::caller()));
        self
    }

    /// Where this command runs, in place of the job's working directory.
    #[track_caller]
    pub fn working_directory(mut self, path: &str) -> Self {
        self.working_directory = Some((path.into(), Location::caller()));
        self
    }

    /// Runs only if a command before it failed.
    pub fn on_failure(mut self) -> Self {
        self.run_on = ir::RunOn::Failure;
        self
    }

    /// Runs whatever happened before it, unless the run was cancelled.
    pub fn always(mut self) -> Self {
        self.run_on = ir::RunOn::Always;
        self
    }
}

impl From<&str> for Command {
    fn from(script: &str) -> Self {
        sh(script)
    }
}

impl From<&String> for Command {
    fn from(script: &String) -> Self {
        sh(script)
    }
}

impl From<String> for Command {
    fn from(script: String) -> Self {
        sh(script)
    }
}

/// What an environment variable can be set to.
#[derive(Clone)]
pub struct EnvValue {
    ir: ir::Value,
    owner: Option<Shared>,
    what: String,
}

impl From<&str> for EnvValue {
    fn from(text: &str) -> Self {
        Self {
            ir: ir::Value::Literal(text.into()),
            owner: None,
            what: String::new(),
        }
    }
}

impl From<ir::ContextValue> for EnvValue {
    fn from(value: ir::ContextValue) -> Self {
        Self {
            ir: ir::Value::Context(value),
            owner: None,
            what: String::new(),
        }
    }
}

impl From<&Secret> for EnvValue {
    fn from(secret: &Secret) -> Self {
        Self {
            ir: ir::Value::Secret(secret.id.clone()),
            owner: Some(secret.owner.clone()),
            what: format!("secret '{}'", secret.id),
        }
    }
}

impl<T> From<&Param<T>> for EnvValue {
    fn from(param: &Param<T>) -> Self {
        Self {
            ir: ir::Value::Param(param.id.clone()),
            owner: Some(param.owner.clone()),
            what: format!("parameter '{}'", param.id),
        }
    }
}

/// Folders to keep between runs, for as long as the key files stay the same.
#[derive(Clone, Default)]
pub struct DependencyCache {
    paths: Vec<(ir::CacheBase, String)>,
    key_files: Vec<String>,
}

impl DependencyCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// What Cargo downloads and builds, afresh when `Cargo.lock` or
    /// `rust-toolchain.toml` changes. For a job that checked out a project
    /// with both at its top.
    pub fn cargo() -> Self {
        Self::new()
            .home_path(".cargo/registry")
            .path("target")
            .key_file("Cargo.lock")
            .key_file("rust-toolchain.toml")
    }

    /// Keeps a folder that is in the home folder.
    pub fn home_path(mut self, path: &str) -> Self {
        self.paths.push((ir::CacheBase::Home, path.into()));
        self
    }

    /// Keeps a folder of the job's.
    pub fn path(mut self, path: &str) -> Self {
        self.paths.push((ir::CacheBase::Workspace, path.into()));
        self
    }

    pub fn key_file(mut self, path: &str) -> Self {
        self.key_files.push(path.into());
        self
    }
}
