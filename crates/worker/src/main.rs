use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use worker::{Settings, work};

/// Runs the one job that this machine was started for. The secret that shows
/// which comes on standard input, so that it's in no list of processes.
#[derive(Parser)]
struct Cli {
    /// The platform's API
    #[arg(long)]
    url: String,
    /// Where to keep the job's files
    #[arg(long)]
    state: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut pass = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut pass) {
        eprintln!("can't read the secret: {e}");
        return ExitCode::FAILURE;
    }
    let settings = Settings {
        url: cli.url,
        state: cli.state,
        pass: pass.trim().into(),
        heartbeat: Duration::from_secs(30),
        metadata: "http://169.254.169.254".into(),
    };
    match work(&settings) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}
