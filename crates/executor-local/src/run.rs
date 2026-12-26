//! Deciding which jobs run, and when.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, TryLockError};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pipeline_ir::{Ended, Id, Job, Next, Origin, Pipeline, RunOn, Source, Start, Value};
use sha2::{Digest, Sha256};

use crate::files;
use crate::host::Host;
use crate::job;
use crate::process::Stop;
use crate::sources::{self, Checkout};

/// What a run is asked to do.
pub struct Settings {
    /// Where the pipeline is kept, and so what "the triggering source" is.
    pub project: PathBuf,
    /// Where jobs run. See [`state_folder`].
    pub state: PathBuf,
    pub host: Host,
    /// Folders to use in place of sources, by name.
    pub sources: BTreeMap<String, PathBuf>,
    pub parameters: BTreeMap<String, String>,
    pub secrets: BTreeMap<String, String>,
    /// Run only these jobs and those they wait for. Empty is all of them.
    pub jobs: Vec<String>,
    /// Run jobs that change something outside the run.
    pub external_effects: bool,
    /// Whether jobs start with the caches earlier runs left.
    pub use_caches: bool,
}

/// Something that happened in a run.
pub enum Event<'a> {
    Source { name: &'a Id, from: String },
    Started { job: &'a Id },
    Line { job: &'a Id, line: &'a str },
    Finished { job: &'a Id, finished: &'a Finished },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(String),
    /// By the pipeline's own rules, such as a condition.
    Skipped(String),
    /// Because this is a local run, so something is still unchecked.
    LeftOut(String),
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Finished {
    pub outcome: Outcome,
    /// Zero for a job that never started.
    pub took: Duration,
    /// Whether the run carries on as if a failure hadn't been one.
    pub allowed_to_fail: bool,
    /// The job's folder, which has its log and outputs.
    pub folder: PathBuf,
}

impl Finished {
    fn ended(&self) -> Ended {
        match self.outcome {
            Outcome::Succeeded => Ended::Succeeded,
            Outcome::Failed(_) => Ended::Failed,
            _ => Ended::NotRun,
        }
    }

    fn failed(&self) -> bool {
        matches!(self.outcome, Outcome::Failed(_)) && !self.allowed_to_fail
    }
}

/// How each job ended. Jobs that weren't asked for aren't here.
pub struct Report {
    pub jobs: BTreeMap<Id, Finished>,
}

impl Report {
    pub fn cancelled(&self) -> bool {
        let mut jobs = self.jobs.values();
        jobs.any(|j| j.outcome == Outcome::Cancelled)
    }

    pub fn failed(&self) -> bool {
        self.jobs.values().any(Finished::failed)
    }

    /// Whether a job was left out, so that the run says nothing about it.
    pub fn partial(&self) -> bool {
        let mut jobs = self.jobs.values();
        jobs.any(|j| matches!(j.outcome, Outcome::LeftOut(_)))
    }
}

pub(crate) type Listener = Arc<dyn Fn(Event) + Send + Sync>;

/// Fetches a cache, given its name and key, into a folder that isn't there
/// yet. If it can't, it leaves nothing.
pub type Bring = Box<dyn Fn(&Id, &str, &Path) + Send + Sync>;

/// What every job of a run can see.
pub(crate) struct Shared {
    pub pipeline: Pipeline,
    state: PathBuf,
    pub use_caches: bool,
    pub bring: Option<Bring>,
    pub begun: Arc<AtomicBool>,
    pub listener: Listener,
    pub start: Start,
    pub secrets: Arc<BTreeMap<Id, String>>,
    pub run_id: String,
    pub commit: String,
}

impl Shared {
    pub fn source_folder(&self, id: &Id) -> PathBuf {
        self.state.join("sources").join(id.as_str())
    }

    pub fn job_folder(&self, id: &Id) -> PathBuf {
        self.state.join("jobs").join(id.as_str())
    }

    pub fn output_path(&self, job: &Id, output: &Id) -> PathBuf {
        output_path(&self.job_folder(job), &self.pipeline.jobs[job], output)
    }

    pub fn cache_folder(&self, job: &Id, cache: &Id) -> PathBuf {
        let caches = self.state.join("caches");
        caches.join(job.as_str()).join(cache.as_str())
    }
}

/// Where a job's output is, in the job's folder. It keeps its own name, since
/// a macOS app is only one if it ends in `.app`.
pub fn output_path(folder: &Path, job: &Job, output: &Id) -> PathBuf {
    let path = Path::new(job.outputs[output].path.as_str());
    let name = path.file_name().expect("a checked path ends in a name");
    folder.join("outputs").join(output.as_str()).join(name)
}

/// Where a pipeline's local runs are kept.
///
/// This isn't in the user's home folder, because Cargo, Git and others look
/// for settings in every folder above the one they are in.
pub fn state_folder(project: &Path, pipeline: &Id) -> Result<PathBuf, String> {
    let project = files::at(project, fs::canonicalize(project))?;
    let user = rustix::process::getuid().as_raw();
    let base = match std::env::var_os("PIPE_STATE") {
        Some(folder) => PathBuf::from(folder),
        None => PathBuf::from(format!("/var/tmp/pipe-{user}")),
    };
    let mut private = DirBuilder::new();
    files::at(&base, private.recursive(true).mode(0o700).create(&base))?;
    // Anyone can make a folder in /var/tmp, so check that nobody else did.
    let meta = files::at(&base, fs::symlink_metadata(&base))?;
    if !meta.is_dir() || meta.uid() != user {
        return Err(format!("{} belongs to someone else", base.display()));
    }
    let base = files::at(&base, fs::canonicalize(&base))?;
    let hash = Sha256::digest(project.as_os_str().as_encoded_bytes());
    let short: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    let name = project.file_name().unwrap_or_default().to_string_lossy();
    let folder = base.join(format!("{name}-{short}")).join(pipeline.as_str());
    files::at(&folder, fs::create_dir_all(&folder))?;
    Ok(folder)
}

/// Runs a pipeline to its end. An error means that it never started.
pub fn run(
    pipeline: Pipeline,
    settings: Settings,
    stop: &Stop,
    listener: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Report, String> {
    let state = &settings.state;
    let lock = state.join("lock");
    let lock = Lock(files::at(&lock, File::create(&lock))?);
    match lock.0.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(format!("'{}' is already running here", pipeline.name));
        }
        Err(TryLockError::Error(e)) => return files::at(state, Err(e)),
    }

    let parameters = pipeline.values(&settings.parameters)?;
    let chosen = pipeline.choose(&settings.jobs)?;
    let left_out = left_out(&pipeline, &chosen, &settings);
    let runs: Vec<&Job> = chosen
        .iter()
        .filter(|id| !left_out.contains_key(*id))
        .map(|id| &pipeline.jobs[id])
        .collect();
    let secrets = secrets(&runs, &settings.secrets)?;
    let checkouts = checkouts(&pipeline, &runs, &settings)?;
    let trigger = checkouts
        .iter()
        .find(|(id, _)| matches!(pipeline.sources[*id], Source::Triggering { .. }));
    // Without one, conditions can still ask for the branch, and commands for
    // the commit. A project needn't be in Git if it takes no files from there.
    let project = match trigger {
        Some(_) => None,
        None => Checkout::open(&settings.project).ok(),
    };
    let (commit, branch) = trigger
        .map(|(_, checkout)| checkout)
        .or(project.as_ref())
        .map(|c| (c.commit.clone(), c.branch.clone()))
        .unwrap_or_default();
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();

    // Nothing of the last run is used but its caches.
    files::remove(&state.join("sources"))?;
    files::remove(&state.join("jobs"))?;
    let shared = Arc::new(Shared {
        state: state.clone(),
        use_caches: settings.use_caches,
        bring: None,
        begun: Arc::default(),
        listener: Arc::new(listener),
        // A local run counts as someone asking.
        start: Start {
            event: "manual".into(),
            branch,
            parameters,
        },
        secrets: Arc::new(secrets),
        run_id: format!("local-{}-{}", started.as_secs(), std::process::id()),
        commit,
        pipeline: pipeline.clone(),
    });
    for id in used_sources(&runs) {
        let source = &pipeline.sources[id];
        let checkout = checkouts.get(id);
        let from = match (source, checkout) {
            (Source::Git { url, commit, .. }, None) => format!("{url} at {commit}"),
            (_, Some(checkout)) => checkout.to_string(),
            (Source::Triggering { .. }, None) => unreachable!("always has a checkout"),
        };
        (shared.listener)(Event::Source { name: id, from });
        sources::take(source, checkout, &shared.source_folder(id))
            .map_err(|e| format!("can't get source '{id}': {e}"))?;
    }
    Ok(Schedule::new(shared, settings.host, chosen, left_out).run(stop))
}

/// The name, in a job's folder, of what its next attempt starts from.
pub const CHECKPOINT: &str = "checkpoint";

/// One job of a run that something else schedules, such as the AWS platform.
/// What it takes from sources and other jobs must already be in `state`.
pub struct Single {
    pub pipeline: Pipeline,
    pub job: Id,
    pub state: PathBuf,
    pub start: Start,
    pub secrets: BTreeMap<Id, String>,
    pub run_id: String,
    pub commit: String,
    /// From 1.
    pub attempt: u64,
    /// Whether to start with caches, rather than only leave them.
    pub use_caches: bool,
    /// Where to find those that aren't in `state`.
    pub bring: Option<Bring>,
    /// Set once every file is in place, just before the job's first command.
    pub begun: Arc<AtomicBool>,
}

/// How one attempt went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attempt {
    Succeeded,
    /// It may go better another time, if the job allows one.
    Failed(String),
    /// It would only go the same way again.
    Broken(String),
    Cancelled,
}

impl Single {
    /// Where the files of one of the job's inputs have to be.
    pub fn input_path(&self, from: &Origin) -> PathBuf {
        match from {
            Origin::Source(id) => self.state.join("sources").join(id.as_str()),
            Origin::JobOutput(from) => {
                let folder = self.state.join("jobs").join(from.job.as_str());
                output_path(&folder, &self.pipeline.jobs[&from.job], &from.output)
            }
        }
    }

    /// Where an output is, once the job has succeeded.
    pub fn output_path(&self, output: &Id) -> PathBuf {
        let folder = self.state.join("jobs").join(self.job.as_str());
        output_path(&folder, &self.pipeline.jobs[&self.job], output)
    }

    /// Where a cache is, once the job has succeeded or failed. If it has no
    /// `key` in it, the job never got as far as using it.
    pub fn cache_path(&self, cache: &Id) -> PathBuf {
        let caches = self.state.join("caches");
        caches.join(self.job.as_str()).join(cache.as_str())
    }

    /// Where the job keeps its checkpoint, if it has one.
    pub fn checkpoint_path(&self) -> Option<PathBuf> {
        let checkpoint = self.pipeline.jobs[&self.job].checkpoint.as_ref()?;
        let workspace = self.job_folder().join("workspace");
        Some(workspace.join(checkpoint.path.as_str()))
    }

    /// The job's own folder. What an earlier attempt saved goes in here, as
    /// [`CHECKPOINT`].
    pub fn job_folder(&self) -> PathBuf {
        self.state.join("jobs").join(self.job.as_str())
    }

    /// Runs one attempt. Each line that the job prints goes to `listener`,
    /// without any secret in it.
    pub fn run(self, stop: &Stop, listener: impl Fn(&str) + Send + Sync + 'static) -> Attempt {
        let shared = Shared {
            pipeline: self.pipeline,
            state: self.state,
            use_caches: self.use_caches,
            bring: self.bring,
            begun: self.begun,
            listener: Arc::new(move |event| {
                if let Event::Line { line, .. } = event {
                    listener(line);
                }
            }),
            start: self.start,
            secrets: Arc::new(self.secrets),
            run_id: self.run_id,
            commit: self.commit,
        };
        job::run_once(&shared, &self.job, stop, self.attempt)
    }
}

/// Closing the file isn't enough: a command being started on another thread
/// has it open too for a moment.
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Jobs this run won't do, with why. Those that need one to succeed can't be
/// done either.
fn left_out(
    pipeline: &Pipeline,
    chosen: &BTreeSet<Id>,
    settings: &Settings,
) -> BTreeMap<Id, String> {
    let mut out: BTreeMap<Id, String> = BTreeMap::new();
    let order = pipeline.order().expect("a checked pipeline has no cycle");
    for id in order.into_iter().filter(|id| chosen.contains(*id)) {
        let job = &pipeline.jobs[id];
        let why = if job.external_effects && !settings.external_effects {
            Some("has external effects".into())
        } else {
            settings.host.lacks(job).or_else(|| {
                let mut before = job.dependencies();
                let missing = before.find(|d| out.contains_key(*d))?;
                (job.run_on == RunOn::Success).then(|| format!("waits for {missing}"))
            })
        };
        if let Some(why) = why {
            out.insert(id.clone(), why);
        }
    }
    out
}

fn secrets(
    jobs: &[&Job],
    given: &BTreeMap<String, String>,
) -> Result<BTreeMap<Id, String>, String> {
    let mut found = BTreeMap::new();
    let mut missing = BTreeSet::new();
    let actions = jobs.iter().flat_map(|job| &job.actions);
    for value in actions.flat_map(|action| action.env.values()) {
        if let Value::Secret(id) = value {
            match given.get(id.as_str()) {
                Some(secret) => {
                    found.insert(id.clone(), secret.clone());
                }
                None => {
                    missing.insert(format!("secret '{id}' is needed, and wasn't given"));
                }
            }
        }
    }
    if missing.is_empty() {
        Ok(found)
    } else {
        Err(missing.into_iter().collect::<Vec<_>>().join("\n"))
    }
}

fn used_sources<'a>(jobs: &[&'a Job]) -> BTreeSet<&'a Id> {
    let inputs = jobs.iter().flat_map(|job| &job.inputs);
    inputs
        .filter_map(|input| match &input.from {
            Origin::Source(id) => Some(id),
            Origin::JobOutput(_) => None,
        })
        .collect()
}

/// The sources that come from a folder here. The triggering one is opened
/// even if no job takes its files, for its commit and branch.
fn checkouts(
    pipeline: &Pipeline,
    jobs: &[&Job],
    settings: &Settings,
) -> Result<BTreeMap<Id, Checkout>, String> {
    for name in settings.sources.keys() {
        if !pipeline.sources.keys().any(|id| id.as_str() == name) {
            return Err(format!("no source '{name}'"));
        }
    }
    let used = used_sources(jobs);
    let mut checkouts = BTreeMap::new();
    for (id, source) in &pipeline.sources {
        let triggering = matches!(source, Source::Triggering { .. });
        let folder = match settings.sources.get(id.as_str()) {
            Some(folder) => folder,
            None if triggering => &settings.project,
            None => continue,
        };
        if triggering || used.contains(id) {
            let checkout =
                Checkout::open(folder).map_err(|e| format!("can't use source '{id}': {e}"))?;
            checkouts.insert(id.clone(), checkout);
        }
    }
    Ok(checkouts)
}

struct Schedule {
    shared: Arc<Shared>,
    host: Host,
    waiting: BTreeSet<Id>,
    running: BTreeSet<Id>,
    finished: BTreeMap<Id, Finished>,
}

impl Schedule {
    fn new(
        shared: Arc<Shared>,
        host: Host,
        chosen: BTreeSet<Id>,
        left_out: BTreeMap<Id, String>,
    ) -> Self {
        let mut schedule = Self {
            shared,
            host,
            waiting: chosen,
            running: BTreeSet::new(),
            finished: BTreeMap::new(),
        };
        for (id, why) in left_out {
            schedule.finish(&id, Outcome::LeftOut(why), Duration::ZERO);
        }
        schedule
    }

    fn finish(&mut self, id: &Id, outcome: Outcome, took: Duration) {
        self.waiting.remove(id);
        self.running.remove(id);
        let finished = Finished {
            outcome,
            took,
            allowed_to_fail: self.shared.pipeline.jobs[id].allow_failure,
            folder: self.shared.job_folder(id),
        };
        (self.shared.listener)(Event::Finished {
            job: id,
            finished: &finished,
        });
        self.finished.insert(id.clone(), finished);
    }

    fn run(mut self, stop: &Stop) -> Report {
        let (done, results) = mpsc::channel();
        loop {
            if stop.asked() {
                for id in self.waiting.clone() {
                    self.finish(&id, Outcome::Cancelled, Duration::ZERO);
                }
            }
            // Again after a skip, since that may settle others.
            while self.settle() {}
            for id in self.waiting.clone() {
                if matches!(self.next(&id), Next::Run) && self.fits(&id) {
                    self.waiting.remove(&id);
                    self.running.insert(id.clone());
                    (self.shared.listener)(Event::Started { job: &id });
                    let (shared, stop, done) = (self.shared.clone(), stop.clone(), done.clone());
                    thread::spawn(move || {
                        let start = Instant::now();
                        let run = AssertUnwindSafe(|| job::run(&shared, &id, &stop));
                        let outcome = catch_unwind(run)
                            .unwrap_or_else(|_| Outcome::Failed("pipe itself failed".into()));
                        let _ = done.send((id, outcome, start.elapsed()));
                    });
                }
            }
            if self.running.is_empty() {
                break;
            }
            // Not for ever, so as to notice being asked to stop.
            if let Ok((id, outcome, took)) = results.recv_timeout(Duration::from_millis(100)) {
                self.finish(&id, outcome, took);
            }
        }
        debug_assert!(self.waiting.is_empty(), "stuck: {:?}", self.waiting);
        Report {
            jobs: self.finished,
        }
    }

    /// Finishes jobs that turn out not to run. True if there were any.
    fn settle(&mut self) -> bool {
        let mut any = false;
        for id in self.waiting.clone() {
            if let Next::Skip(why) = self.next(&id) {
                self.finish(&id, Outcome::Skipped(why), Duration::ZERO);
                any = true;
            }
        }
        any
    }

    fn next(&self, id: &Id) -> Next {
        let ended = self.finished.iter().map(|(id, f)| (id.clone(), f.ended()));
        let ended = ended.collect();
        self.shared.pipeline.next(id, &ended, &self.shared.start)
    }

    /// Whether there is room beside the jobs already running.
    fn fits(&self, id: &Id) -> bool {
        let running = self.running.iter().chain([id]);
        let needs = running.map(|id| &self.shared.pipeline.jobs[id].requires);
        let (cpus, memory, disk) = needs.fold((0u64, 0u64, 0u64), |(c, m, d), r| {
            (
                c.saturating_add(r.cpus),
                m.saturating_add(r.memory_bytes),
                d.saturating_add(r.disk_bytes),
            )
        });
        cpus <= self.host.cpus && memory <= self.host.memory_bytes && disk <= self.host.disk_bytes
    }
}
