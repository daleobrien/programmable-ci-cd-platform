//! The program on a job's machine. It takes the job, brings its inputs, runs
//! it as a local run would, and sends back its logs, outputs and result.
//!
//! It has no AWS credentials: the control plane gives it a link for each file.

mod api;
mod caches;
mod checkpoints;
mod logs;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use executor_local::{Attempt, Single, Stop, archive, sources};
use links::Refused;
use pipeline_ir::{Id, Origin, Scalar, Source, Start};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::Api;
use crate::checkpoints::Checkpoints;
use crate::logs::Logs;

pub struct Settings {
    pub url: String,
    pub state: PathBuf,
    /// `<run>.<job>.<secret>`
    pub pass: String,
    pub heartbeat: Duration,
    /// Where EC2 tells a machine about itself.
    pub metadata: String,
}

/// What AWS has said of the machine.
#[derive(Default)]
struct Notices {
    going: AtomicBool,
    at_risk: AtomicBool,
}

impl Notices {
    fn going(&self) -> bool {
        self.going.load(Ordering::Relaxed)
    }

    fn count(&self) -> u8 {
        u8::from(self.going()) + u8::from(self.at_risk.load(Ordering::Relaxed))
    }
}

/// How often to see whether AWS is taking the machine back. It gives two
/// minutes' notice.
const NOTICES: Duration = Duration::from_secs(5);

/// Past this the control plane has given the job up, so there's nobody to
/// finish it for.
const OUT_OF_TOUCH: Duration = Duration::from_secs(600);

/// The most that S3 takes in one go.
const MOST_BYTES: u64 = 5_000_000_000;

#[derive(Deserialize)]
struct Assignment {
    pipeline: Value,
    event: String,
    branch: String,
    commit: String,
    parameters: std::collections::BTreeMap<Id, Scalar>,
    attempt: u64,
    use_caches: bool,
    #[serde(default)]
    secrets: std::collections::BTreeMap<Id, String>,
    /// Why it can't be done at all, if so.
    #[serde(default)]
    refused: Option<String>,
    /// Why not, if so.
    keeps_no_caches: Option<String>,
}

/// A failure that trying again wouldn't mend.
const BROKEN: &str = "broken";

/// How it went, for the control plane.
struct Report {
    status: &'static str,
    reason: String,
}

fn lost(reason: String) -> Report {
    let status = "lost";
    Report { status, reason }
}

/// Does the job. An error is for the machine's own log: nobody else could be
/// told.
pub fn work(settings: &Settings) -> Result<(), String> {
    let mut parts = settings.pass.splitn(3, '.');
    let (Some(run), Some(job)) = (parts.next(), parts.next()) else {
        return Err("that isn't a secret for a job".into());
    };
    let id = Id::try_from(job.to_string()).map_err(|e| e.to_string())?;

    // Made here, so that whoever reads the machine's script later can't use
    // what is in it to be this worker.
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(|e| e.to_string())?;
    let token = hex(&token);
    let launch = Api::new(&settings.url, &settings.pass);
    let body = json!({ "worker": hex(&Sha256::digest(&token)) });
    let assignment = launch.post("register", &body)?;
    let assignment: Assignment = serde_json::from_value(assignment).map_err(|e| e.to_string())?;
    let pipeline = pipeline_ir::parse(&assignment.pipeline.to_string());
    let single = Single {
        pipeline: pipeline.map_err(|e| e.to_string())?,
        job: id,
        state: settings.state.clone(),
        start: Start {
            event: assignment.event,
            branch: assignment.branch,
            parameters: assignment.parameters,
        },
        secrets: assignment.secrets,
        run_id: run.into(),
        commit: assignment.commit,
        attempt: assignment.attempt,
        use_caches: assignment.use_caches,
        bring: None,
        begun: Arc::default(),
    };
    let (not_kept, refused) = (assignment.keeps_no_caches, assignment.refused);

    let api = Api::new(&settings.url, &format!("{run}.{job}.{token}"));
    let stop = Stop::default();
    let (over, notices) = (AtomicBool::new(false), Notices::default());
    thread::scope(|scope| {
        scope.spawn(|| stay_in_touch(&api, settings.heartbeat, &stop, &over));
        scope.spawn(|| watch_for_notice(&settings.metadata, &stop, &notices, &over));
        let logs = Logs::start(api.clone());
        let mut report = match refused {
            None => attempt(&api, single, not_kept, &stop, &notices, &logs),
            Some(reason) => {
                logs.say(&format!("== {reason}"));
                Report {
                    status: BROKEN,
                    reason,
                }
            }
        };
        if notices.going() && report.status != "succeeded" {
            report = lost("AWS took its machine back".into());
            logs.say(&report.reason);
        }
        // First, so that all of them are there when the job is seen to end.
        logs.finish();
        let body = json!({ "status": report.status, "reason": report.reason });
        let sent = api.post("finish", &body);
        over.store(true, Ordering::Relaxed);
        sent.map(drop)
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn attempt(
    api: &Api,
    mut single: Single,
    not_kept: Option<String>,
    stop: &Stop,
    notices: &Notices,
    logs: &Logs,
) -> Report {
    // What can go wrong here is mostly the network, so it may go better on
    // another machine.
    let began = Instant::now();
    if let Err(why) = bring_inputs(api, &single, stop) {
        return lost(format!("couldn't bring its inputs: {why}"));
    }
    logs.say(&format!("== inputs took {:.1?}", began.elapsed()));
    match checkpoints::bring(api, &single) {
        Ok(Some(said)) => logs.say(&format!("== checkpoint {said}")),
        Ok(None) => {}
        // Going on would do again what may have taken hours.
        Err(why) => return lost(format!("couldn't bring its checkpoint: {why}")),
    }
    let mut checkpoints = Checkpoints::of(api, &single, logs);
    let job = &single.pipeline.jobs[&single.job];
    let can_fail = job.retry.command_failure > 0;
    let outputs = job
        .outputs
        .keys()
        .map(|id| (id.clone(), single.output_path(id)));
    let outputs: Vec<_> = outputs.collect();
    let caches = job.dependency_caches.keys();
    let caches = caches.map(|id| (id.clone(), single.cache_path(id)));
    let caches: Vec<_> = caches.collect();
    let state = single.state.clone();
    let brought = caches::Brought::default();
    single.bring = Some(caches::bring(
        api.clone(),
        &state,
        brought.clone(),
        logs.listener(),
    ));
    let over = AtomicBool::new(false);
    let (result, sent) = thread::scope(|scope| {
        if let Some(checkpoints) = &mut checkpoints {
            scope.spawn(|| checkpoints.keep_saving(stop, notices, &over));
        }
        let result = single.run(stop, logs.listener());
        // First, so that a cache can't take the room they need.
        let sent = match result {
            Attempt::Succeeded => send_outputs(api, &outputs, &state),
            _ => Ok(()),
        };
        over.store(true, Ordering::Relaxed);
        (result, sent)
    });
    let another = match result {
        Attempt::Succeeded => sent.is_err(),
        Attempt::Failed(_) => can_fail || notices.going(),
        Attempt::Broken(_) => false,
        Attempt::Cancelled => notices.going(),
    };
    // All that the job wrote, now that it has stopped.
    if another && let Some(checkpoints) = &mut checkpoints {
        checkpoints.save();
    }
    if let Err(why) = sent {
        return why;
    }
    if !caches.is_empty() && !matches!(result, Attempt::Cancelled) {
        match not_kept {
            Some(why) => logs.say(&format!("== caches aren't kept: {why}")),
            None => caches::keep(api, &caches, &brought, &state, stop, logs),
        }
    }
    let (status, reason) = match result {
        Attempt::Succeeded => {
            return Report {
                status: "succeeded",
                reason: String::new(),
            };
        }
        Attempt::Failed(why) => ("failed", why),
        Attempt::Broken(why) => (BROKEN, why),
        Attempt::Cancelled => ("failed", "it was stopped".into()),
    };
    logs.say(&format!("== {reason}"));
    Report { status, reason }
}

fn bring_inputs(api: &Api, single: &Single, stop: &Stop) -> Result<(), String> {
    let mut brought = BTreeSet::new();
    for input in &single.pipeline.jobs[&single.job].inputs {
        let to = single.input_path(&input.from);
        if !brought.insert(to.clone()) || stop.asked() {
            continue;
        }
        let archive = single.state.join("input.tar.gz");
        let link = || api.post("link", &json!({ "read": input.from }));
        match &input.from {
            Origin::Source(id) => match &single.pipeline.sources[id] {
                source @ Source::Git { .. } => sources::take(source, None, &to)?,
                Source::Triggering { keep_git } => {
                    links::download(&link()?, &archive)?;
                    archive::unpack(&archive, &to, true)?;
                    // One archive serves every source, with Git's folder if
                    // any of them wants it.
                    let git = to.join(".git");
                    if !keep_git && git.exists() {
                        std::fs::remove_dir_all(&git).map_err(|e| e.to_string())?;
                    }
                }
            },
            Origin::JobOutput(_) => {
                links::download(&link()?, &archive)?;
                let folder = to.parent().expect("it's in the state folder");
                archive::unpack(&archive, folder, false)?;
            }
        }
        // It isn't there after Git, and otherwise only takes up room.
        let _ = std::fs::remove_file(&archive);
    }
    Ok(())
}

fn send_outputs(api: &Api, outputs: &[(Id, PathBuf)], state: &Path) -> Result<(), Report> {
    for (id, path) in outputs {
        let failed = |why| lost(format!("couldn't send output '{id}': {why}"));
        let archive = state.join("output.tar.gz");
        archive::pack(path, &archive).map_err(failed)?;
        let size = std::fs::metadata(&archive).map_err(|e| failed(e.to_string()))?;
        if size.len() > MOST_BYTES {
            // It would be as big the next time.
            return Err(Report {
                status: BROKEN,
                reason: format!("output '{id}' is over 5 GB"),
            });
        }
        let link = api.post("link", &json!({ "write": id }));
        link.and_then(|link| links::upload(&link, &archive))
            .map_err(failed)?;
        let _ = std::fs::remove_file(&archive);
    }
    Ok(())
}

/// Says that the job is still going, which is all that keeps it from being
/// taken for lost.
fn stay_in_touch(api: &Api, every: Duration, stop: &Stop, over: &AtomicBool) {
    let mut heard = Instant::now();
    while !over.load(Ordering::Relaxed) {
        match api.try_post("heartbeat", &json!({})) {
            Ok(answer) => {
                heard = Instant::now();
                if answer["stop"] == true {
                    return stop.ask();
                }
            }
            // The attempt is over, as far as anyone else knows.
            Err(Refused::Final(_)) => return stop.ask(),
            Err(Refused::ForNow(_)) if heard.elapsed() > OUT_OF_TOUCH => return stop.ask(),
            Err(Refused::ForNow(_)) => {}
        }
        wait(every, over);
    }
}

fn wait(time: Duration, over: &AtomicBool) {
    let end = Instant::now() + time;
    while Instant::now() < end && !over.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100).min(time));
    }
}

fn watch_for_notice(metadata: &str, stop: &Stop, notices: &Notices, over: &AtomicBool) {
    while !over.load(Ordering::Relaxed) {
        if api::has_notice(metadata, api::GOING) {
            notices.going.store(true, Ordering::Relaxed);
            return stop.ask();
        }
        if api::has_notice(metadata, api::AT_RISK) {
            notices.at_risk.store(true, Ordering::Relaxed);
        }
        wait(NOTICES, over);
    }
}
