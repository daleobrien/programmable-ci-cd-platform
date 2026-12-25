//! The AWS control plane.
//!
//! One program, deployed as four Lambda functions so that each has only the
//! permissions it needs:
//!
//! - **api** checks and stores runs, and says how they are going.
//! - **scheduler** starts the jobs that are ready, when a message says that a
//!   run has changed.
//! - **recorder** writes down that a job started or ended. A job's state
//!   machine calls it.
//! - **waker** sends that message again for every active run, each minute, so
//!   that a lost one delays a run rather than stopping it.
//!
//! DynamoDB holds the truth. Anything here may run twice, or stop half way
//! and be run again, so every change states what must be true beforehand.

mod api;
mod check;
mod recorder;
mod scheduler;
mod store;

use aws_config::SdkConfig;
use aws_sdk_dynamodb::error::DisplayErrorContext;
use serde_json::{Value, json};

pub use check::check;
pub use store::{Job, JobStatus, Run, RunStatus};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// What stops the platform from spending without end.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Jobs at once, for every run together.
    pub jobs: u64,
    pub jobs_per_run: u64,
    /// CPUs at once, for every run together.
    pub cpus: u64,
    /// The longest timeout a job may have.
    pub job_hours: u64,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub table: String,
    pub bucket: String,
    /// The queue's URL.
    pub queue: String,
    /// The ARN of the state machine for a job. Only the scheduler has it.
    pub state_machine: String,
    pub limits: Limits,
}

impl Settings {
    pub fn from_environment() -> Result<Self> {
        let text = |name: &str| std::env::var(name).map_err(|_| format!("{name} isn't set"));
        let number = |name: &str| -> Result<u64> {
            let text = text(name)?;
            Ok(text.parse().map_err(|_| format!("{name} is '{text}'"))?)
        };
        Ok(Self {
            table: text("PIPE_TABLE")?,
            bucket: text("PIPE_BUCKET")?,
            queue: text("PIPE_QUEUE")?,
            state_machine: text("PIPE_STATE_MACHINE").unwrap_or_default(),
            limits: Limits {
                jobs: number("PIPE_MAX_JOBS")?,
                jobs_per_run: number("PIPE_MAX_JOBS_PER_RUN")?,
                cpus: number("PIPE_MAX_CPUS")?,
                job_hours: number("PIPE_MAX_JOB_HOURS")?,
            },
        })
    }
}

pub struct Platform {
    settings: Settings,
    db: aws_sdk_dynamodb::Client,
    s3: aws_sdk_s3::Client,
    sfn: aws_sdk_sfn::Client,
    sqs: aws_sdk_sqs::Client,
}

impl Platform {
    pub fn new(config: &SdkConfig, settings: Settings) -> Self {
        // A stand-in for AWS, in tests, has no host name for each bucket.
        let s3 = aws_sdk_s3::config::Builder::from(config)
            .force_path_style(config.endpoint_url().is_some())
            .build();
        Self {
            settings,
            db: aws_sdk_dynamodb::Client::new(config),
            s3: aws_sdk_s3::Client::from_conf(s3),
            sfn: aws_sdk_sfn::Client::new(config),
            sqs: aws_sdk_sqs::Client::new(config),
        }
    }

    /// Handles an event sent to one of the functions.
    pub async fn handle(&self, function: &str, event: Value) -> Result<Value> {
        match function {
            "api" => api::handle(self, event).await,
            "scheduler" => scheduler::handle(self, event).await,
            "recorder" => recorder::handle(self, event).await,
            "waker" => self.wake().await,
            _ => Err(format!("no function '{function}'").into()),
        }
    }

    async fn wake(&self) -> Result<Value> {
        for run in self.active_runs().await? {
            self.run_changed(&run).await?;
        }
        Ok(Value::Null)
    }

    /// Has the scheduler look at a run.
    async fn run_changed(&self, run: &str) -> Result<()> {
        let message = self.sqs.send_message().queue_url(&self.settings.queue);
        let body = json!({ "run": run }).to_string();
        message.message_body(body).send().await.map_err(aws)?;
        Ok(())
    }
}

/// AWS's errors, on their own, say little more than "service error".
fn aws(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    DisplayErrorContext(error).to_string().into()
}

/// The SHA-256 of some parts, which can't run into each other.
fn hash(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
