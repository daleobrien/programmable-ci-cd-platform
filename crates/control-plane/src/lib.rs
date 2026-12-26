//! The AWS control plane.
//!
//! One program, deployed as several Lambda functions so that each has only
//! the permissions it needs:
//!
//! - **api** checks and stores runs, and says how they are going.
//! - **scheduler** starts the jobs that are ready, when a message says that a
//!   run has changed.
//! - **launcher** starts a machine for a job, and terminates it afterwards.
//! - **worker** is what the program on that machine talks to.
//! - **recorder** writes down how a job ended. Its state machine calls it.
//! - **github** asks GitHub what has changed, every few minutes, and starts
//!   the pipelines that are for it. It fetches the source, and has a machine
//!   work out which pipelines that has. It shows there how the jobs go, and
//!   has them stopped or run again. Only this one can read the App's key.
//! - **hook** is what GitHub calls when something is new. It has **github**
//!   look at once, rather than a few minutes later.
//! - **web** is the pages that people look at. They sign in with GitHub, and
//!   it can only read.
//! - **waker** runs each minute. It sends the message again for every active
//!   run, so that a lost one delays a run rather than stopping it, and
//!   terminates machines whose jobs are over.
//!
//! DynamoDB holds the truth. Anything here may run twice, or stop half way
//! and be run again, so every change states what must be true beforehand.

mod api;
mod by_hand;
mod check;
mod evaluate;
mod files;
mod github;
mod hook;
mod launcher;
mod look;
mod machines;
mod presses;
mod recorder;
mod repositories;
mod scheduler;
mod secrets;
mod show;
mod store;
mod web;
mod worker;

use std::collections::BTreeMap;
use std::time::Duration;

use aws_config::SdkConfig;
use aws_sdk_dynamodb::error::DisplayErrorContext;
use aws_sdk_s3::config::RequestChecksumCalculation;
use pipeline_ir::{Id, Pipeline};
use serde_json::{Value, json};

pub use check::check;
pub use limits::{
    DAYS_SOURCES_ARE_KEPT, KEPT_DAYS, Limits, MOST_RETRIES, Repository, repository_key,
};
pub use store::{Job, JobStatus, Priority, Run, RunStatus};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Settings {
    pub table: String,
    pub bucket: String,
    /// The queue's URL.
    pub queue: String,
    /// The ARN of the state machine for a job. Only the scheduler has it.
    pub state_machine: String,
    /// The URL of the queue of repositories to look at. It's in order for each
    /// one, so nothing else is looking at a repository at the same time. Only
    /// those that use it have this.
    pub looks: String,
    pub limits: Limits,
    /// The log group for what jobs print.
    pub job_logs: String,
    /// Only the launcher and the worker API have these.
    pub machines: Option<Machines>,
    /// Only the function that talks to GitHub has this.
    pub github: Option<GitHub>,
    /// The secret that GitHub signs its webhook with. Only the function that
    /// takes that has this.
    pub hook_secret: String,
    /// Only the function that serves pages has this.
    pub web: Option<Web>,
}

#[derive(Clone, Debug)]
pub struct Web {
    /// The secret with who may sign in, and how.
    pub secret: String,
    /// Where the pages are.
    pub url: String,
    /// GitHub's API and its own pages, but in tests.
    pub api: String,
    pub github: String,
}

#[derive(Clone, Debug)]
pub struct GitHub {
    /// The secret with the App's key.
    pub key: String,
    /// Where to ask, which is GitHub itself but in tests.
    pub api: String,
    /// The AMI of ARM machines, which is part of what an answer depends on.
    pub image: String,
    /// Between questions about something that GitHub is still working out.
    pub wait: Duration,
}

/// What it takes to start a machine.
#[derive(Clone, Debug)]
pub struct Machines {
    pub launch_template: String,
    pub subnets: Vec<String>,
    /// The API's address, for the machine to call.
    pub url: String,
    pub aarch64: Image,
    pub x86_64: Image,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub ami: String,
    /// Where the worker program is in the bucket. The name ends with its
    /// SHA-256.
    pub worker: String,
}

impl Settings {
    /// Reads them from a function's environment.
    pub fn read(variable: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let text = |name: &str| variable(name).ok_or_else(|| format!("{name} isn't set"));
        let number = |name: &str| -> Result<u64> {
            let text = text(name)?;
            Ok(text.parse().map_err(|_| format!("{name} is '{text}'"))?)
        };
        let image = |arch: &str| -> Result<Image> {
            Ok(Image {
                ami: text(&format!("PIPE_IMAGE_{arch}"))?,
                worker: text(&format!("PIPE_WORKER_{arch}"))?,
            })
        };
        let machines = match text("PIPE_LAUNCH_TEMPLATE") {
            Err(_) => None,
            Ok(launch_template) => Some(Machines {
                launch_template,
                subnets: text("PIPE_SUBNETS")?.split(',').map(String::from).collect(),
                url: text("PIPE_URL")?,
                aarch64: image("AARCH64")?,
                x86_64: image("X86_64")?,
            }),
        };
        let github = text("PIPE_GITHUB_KEY").ok();
        let github = github.map(|key| -> Result<GitHub> {
            Ok(GitHub {
                key,
                api: ::github::API.into(),
                image: text("PIPE_IMAGE_AARCH64")?,
                wait: Duration::from_secs(2),
            })
        });
        let web = text("PIPE_WEB_SECRET").ok().map(|secret| -> Result<Web> {
            Ok(Web {
                secret,
                url: text("PIPE_URL")?,
                api: ::github::API.into(),
                github: ::github::WEB.into(),
            })
        });
        Ok(Self {
            machines,
            github: github.transpose()?,
            web: web.transpose()?,
            job_logs: text("PIPE_JOB_LOGS")?,
            table: text("PIPE_TABLE")?,
            bucket: text("PIPE_BUCKET")?,
            queue: text("PIPE_QUEUE")?,
            state_machine: text("PIPE_STATE_MACHINE").unwrap_or_default(),
            looks: text("PIPE_LOOKS").unwrap_or_default(),
            hook_secret: text("PIPE_HOOK_SECRET").unwrap_or_default(),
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
    ec2: aws_sdk_ec2::Client,
    logs: aws_sdk_cloudwatchlogs::Client,
    s3: aws_sdk_s3::Client,
    secrets: aws_sdk_secretsmanager::Client,
    sfn: aws_sdk_sfn::Client,
    sqs: aws_sdk_sqs::Client,
    remembered: secrets::Remembered,
}

impl Platform {
    pub fn new(config: &SdkConfig, settings: Settings) -> Self {
        // A stand-in for AWS, in tests, has no host name for each bucket.
        let s3 = aws_sdk_s3::config::Builder::from(config)
            .force_path_style(config.endpoint_url().is_some())
            // Otherwise a link to upload to would hold the checksum of
            // nothing, and S3 would refuse the file.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .build();
        Self {
            settings,
            db: aws_sdk_dynamodb::Client::new(config),
            ec2: aws_sdk_ec2::Client::new(config),
            logs: aws_sdk_cloudwatchlogs::Client::new(config),
            s3: aws_sdk_s3::Client::from_conf(s3),
            secrets: aws_sdk_secretsmanager::Client::new(config),
            sfn: aws_sdk_sfn::Client::new(config),
            sqs: aws_sdk_sqs::Client::new(config),
            remembered: secrets::Remembered::default(),
        }
    }

    /// Handles an event sent to one of the functions.
    pub async fn handle(&self, function: &str, event: Value) -> Result<Value> {
        match function {
            "api" => api::handle(self, event).await,
            "scheduler" => scheduler::handle(self, event).await,
            "launcher" => launcher::handle(self, event).await,
            "worker" => worker::handle(self, event).await,
            "github" => github::handle(self, event).await,
            "hook" => hook::handle(self, event).await,
            "web" => web::handle(self, event).await,
            "recorder" => recorder::handle(self, event).await,
            "waker" => self.wake().await,
            _ => Err(format!("no function '{function}'").into()),
        }
    }

    async fn wake(&self) -> Result<Value> {
        for run in self.active_runs().await? {
            self.run_changed(&run).await?;
        }
        launcher::reap(self).await?;
        Ok(Value::Null)
    }

    /// Makes a run, unless there is one with its ID, and has it start. Gives
    /// whether it was made, and what is there.
    async fn begin(
        &self,
        run: &Run,
        pipeline: &Pipeline,
    ) -> Result<(bool, Run, BTreeMap<Id, Job>)> {
        self.store_pipeline(&run.digest, pipeline).await?;
        let created = self.create_run(run, pipeline).await?;
        let Some((there, jobs)) = self.run(&run.id).await? else {
            return Err(format!("run {} was made, and isn't there", run.id).into());
        };
        // Also for a repeat, in case the first got no further than this.
        if there.status == RunStatus::Active {
            self.run_changed(&run.id).await?;
        }
        Ok((created, there, jobs))
    }

    /// Has the scheduler look at a run.
    async fn run_changed(&self, run: &str) -> Result<()> {
        self.tell_scheduler(json!({ "run": run })).await
    }

    /// Has the function for GitHub look at a repository, or at what became of
    /// one of its runs.
    async fn tell_github(&self, repository: u64, run: Option<&str>) -> Result<()> {
        let message = json!({ "repository": repository, "run": run });
        self.queue_look(repository, &message).await
    }

    async fn queue_look(&self, repository: u64, message: &Value) -> Result<()> {
        let send = self.sqs.send_message().queue_url(&self.settings.looks);
        let send = send
            .message_group_id(repository.to_string())
            // The same again is not a repeat: something else may be new.
            .message_deduplication_id(secret()?);
        let sent = send.message_body(message.to_string()).send().await;
        sent.map(drop).map_err(aws)
    }

    async fn tell_scheduler(&self, message: Value) -> Result<()> {
        let send = self.sqs.send_message().queue_url(&self.settings.queue);
        send.message_body(message.to_string())
            .send()
            .await
            .map_err(aws)?;
        Ok(())
    }
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(text);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new secret that nobody can guess.
fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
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
