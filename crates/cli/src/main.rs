//! `pipe`: checks a project's pipelines, and shows what they come to.

mod graph;
mod project;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use pipeline_ir::digest;

use project::{Project, choose, difference};

/// Pipelines written in Rust.
#[derive(Parser)]
#[command(version, name = "pipe")]
struct Args {
    /// The project to use [default: the nearest folder with a .pipe crate in it]
    #[arg(short = 'C', long, global = true, value_name = "FOLDER")]
    project: Option<PathBuf>,
    /// Fail if .pipe/Cargo.lock is missing or out of date
    #[arg(long, global = true)]
    locked: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check every pipeline, and that describing them twice gives the same
    Check,
    /// Show which jobs wait for which
    Graph {
        /// One pipeline, rather than all of them
        pipeline: Option<String>,
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
    },
    /// Print a pipeline's IR
    Ir {
        /// Which pipeline, if there are several
        pipeline: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Mermaid,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// What to print, or what went wrong.
fn run(args: Args) -> Result<String, String> {
    let project = Project::find(args.project.as_deref())?;
    let program = project.build(args.locked)?;
    let pipelines = project.evaluate(&program)?;
    match args.command {
        Command::Check => {
            if let Some(path) = difference(&pipelines, &project.evaluate(&program)?) {
                return Err(format!(
                    "error: describing the pipelines twice gave two answers\n  first difference: {path}\n  \
                     A pipeline crate mustn't depend on the time, or the order of a HashMap."
                ));
            }
            let width = pipelines.iter().map(|p| p.name.as_str().len()).max();
            let lines = pipelines.iter().map(|p| {
                let (width, jobs) = (width.unwrap_or(0), p.jobs.len());
                let s = if jobs == 1 { ' ' } else { 's' };
                format!("{:width$}  {jobs} job{s}  {}\n", p.name.as_str(), digest(p))
            });
            Ok(lines.collect())
        }
        Command::Graph { pipeline, format } => {
            let chosen = match &pipeline {
                Some(name) => vec![choose(&pipelines, Some(name))?],
                None => pipelines.iter().collect(),
            };
            let graphs: Vec<String> = chosen
                .into_iter()
                .map(|p| match format {
                    Format::Text => graph::text(p),
                    Format::Mermaid => graph::mermaid(p),
                })
                .collect();
            Ok(graphs.join("\n"))
        }
        Command::Ir { pipeline } => {
            let pipeline = choose(&pipelines, pipeline.as_deref())?;
            let json = serde_json::to_string_pretty(pipeline).expect("the IR is JSON");
            Ok(json + "\n")
        }
    }
}
