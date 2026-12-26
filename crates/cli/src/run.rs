//! `pipe run`: shows a run as it happens, then how it went.

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, ValueEnum};
use executor_local::{Event, Finished, Host, Outcome, Report, Settings, Stop};
use pipeline_ir::Pipeline;

/// What a shell gives for a program stopped by Ctrl-C.
pub const CANCELLED: u8 = 130;

/// Which runs AWS gives room to first, when there isn't enough.
#[derive(Clone, Copy, ValueEnum)]
pub enum Priority {
    High,
    Normal,
    Low,
}

impl Priority {
    pub fn name(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }
}

#[derive(Args)]
pub struct Options {
    /// Which pipeline, if there are several
    pub pipeline: Option<String>,
    /// Run on this machine
    #[arg(long, required_unless_present = "aws")]
    local: bool,
    /// Run on the AWS platform at this address, with the credentials that the
    /// `aws` command uses
    #[arg(long, value_name = "URL", conflicts_with_all = ["local", "external_effects"])]
    pub aws: Option<String>,
    /// Bring the outputs of a run on AWS to this folder
    #[arg(long, value_name = "FOLDER", requires = "aws")]
    pub outputs: Option<PathBuf>,
    /// Whether a run on AWS starts jobs before others when the platform is
    /// full
    #[arg(long, requires = "aws")]
    pub priority: Option<Priority>,
    /// Only these jobs, and those they wait for
    #[arg(long, value_delimiter = ',', value_name = "JOB,...")]
    pub jobs: Vec<String>,
    /// Give a parameter a value
    #[arg(long = "param", value_name = "NAME=VALUE", value_parser = pair)]
    pub parameters: Vec<(String, String)>,
    /// Take a source from a folder on this machine
    #[arg(long = "source", value_name = "NAME=FOLDER", value_parser = pair)]
    pub sources: Vec<(String, String)>,
    /// Also run jobs that change something outside the run, such as a website
    #[arg(long)]
    external_effects: bool,
    /// Start with empty caches
    #[arg(long)]
    pub no_cache: bool,
}

fn pair(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err("expected NAME=...".into()),
    }
}

/// Secrets come from the environment, as arguments can be seen by others:
/// `deploy-token` is `PIPE_SECRET_DEPLOY_TOKEN`.
fn variable(secret: &str) -> String {
    let name = secret.to_uppercase().replace('-', "_");
    format!("PIPE_SECRET_{name}")
}

pub fn local(root: &Path, pipeline: &Pipeline, options: &Options) -> Result<ExitCode, String> {
    let error = |e: String| {
        let lines: Vec<String> = e.lines().map(|line| format!("error: {line}")).collect();
        lines.join("\n")
    };
    let state = executor_local::state_folder(root, &pipeline.name).map_err(error)?;
    let mut secrets = BTreeMap::new();
    for id in pipeline.secrets.keys() {
        if let Ok(value) = std::env::var(variable(id.as_str())) {
            secrets.insert(id.to_string(), value);
        }
    }
    let settings = Settings {
        project: root.into(),
        host: Host::here(&state).map_err(error)?,
        state,
        sources: options
            .sources
            .iter()
            .map(|(name, folder)| (name.clone(), PathBuf::from(folder)))
            .collect(),
        parameters: options.parameters.iter().cloned().collect(),
        secrets,
        jobs: options.jobs.clone(),
        external_effects: options.external_effects,
        use_caches: !options.no_cache,
    };

    let stop = Stop::default();
    let asked = stop.clone();
    ctrlc::set_handler(move || {
        let again = asked.asked();
        asked.ask();
        let _ = match again {
            false => writeln!(io::stderr(), "Stopping. Press Ctrl-C again to stop now."),
            true => writeln!(io::stderr(), "Stopping now."),
        };
    })
    .map_err(|e| format!("error: can't listen for Ctrl-C: {e}"))?;

    let width = pipeline.jobs.keys().map(|id| id.as_str().len()).max();
    let width = width.unwrap_or(0);
    let show = move |event: Event| {
        // If nobody is reading any more, the run still goes on.
        let mut out = io::stdout().lock();
        let _ = match event {
            Event::Source { name, from } => writeln!(out, "source {name}: {from}"),
            Event::Started { job } => writeln!(out, "{:width$} | started", job.as_str()),
            Event::Line { job, line } => writeln!(out, "{:width$} | {line}", job.as_str()),
            Event::Finished { job, finished } => {
                let how = outcome(finished);
                writeln!(out, "{:width$} | {how}", job.as_str())
            }
        };
    };
    let report =
        executor_local::run(pipeline.clone(), settings, &stop, show).map_err(|mut e| {
            for id in pipeline.secrets.keys() {
                let missing = format!("secret '{id}' is needed, and wasn't given");
                let hint = format!("{missing}; set {}", variable(id.as_str()));
                e = e.replace(&missing, &hint);
            }
            error(e)
        })?;
    let _ = write!(io::stdout(), "\n{}", summary(pipeline, &report, width));
    if nothing_ran(&report) {
        return Err("error: no job could run here".into());
    }
    Ok(if report.cancelled() {
        ExitCode::from(CANCELLED)
    } else if report.failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn nothing_ran(report: &Report) -> bool {
    let mut jobs = report.jobs.values();
    jobs.all(|j| matches!(j.outcome, Outcome::LeftOut(_)))
}

fn outcome(finished: &Finished) -> String {
    match &finished.outcome {
        Outcome::Succeeded => format!("succeeded in {}", time(finished.took)),
        Outcome::Failed(why) => {
            let allowed = if finished.allowed_to_fail {
                ", as it may"
            } else {
                ""
            };
            format!("failed{allowed} after {}: {why}", time(finished.took))
        }
        Outcome::Skipped(why) => format!("skipped: {why}"),
        Outcome::LeftOut(why) => format!("left out: {why}"),
        Outcome::Cancelled => "cancelled".into(),
    }
}

fn summary(pipeline: &Pipeline, report: &Report, width: usize) -> String {
    let mut out = String::new();
    for (id, finished) in &report.jobs {
        out += &format!("{:width$}  {}\n", id.as_str(), outcome(finished));
        let folder = finished.folder.display();
        match &finished.outcome {
            Outcome::Succeeded => {
                let job = &pipeline.jobs[id];
                for output in job.outputs.keys() {
                    let path = executor_local::output_path(&finished.folder, job, output);
                    out += &format!("{:width$}    {output}: {}\n", "", path.display());
                }
            }
            Outcome::Failed(_) => out += &format!("{:width$}    log: {folder}/log\n", ""),
            _ => {}
        }
    }
    if nothing_ran(report) {
        return out;
    }
    let how = if report.cancelled() {
        "was cancelled"
    } else if report.failed() {
        "failed"
    } else {
        "succeeded"
    };
    let partial = if report.partial() {
        ", with jobs left out"
    } else {
        ""
    };
    out + &format!("\n{} {how}{partial}\n", pipeline.name)
}

fn time(time: Duration) -> String {
    match time.as_secs() {
        0..60 => format!("{:.1}s", time.as_secs_f64()),
        s => format!("{}m {:02}s", s / 60, s % 60),
    }
}
