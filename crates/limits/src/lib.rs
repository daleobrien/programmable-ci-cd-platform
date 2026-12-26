//! What the AWS control plane and the command that deploys it must agree on.
//!
//! It is apart from the control plane so that the command builds without the
//! AWS SDKs, which take most of ten minutes to compile.

use serde::{Deserialize, Serialize};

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

/// How often a job may be retried, for each kind of failure. Every retry can
/// cost as much as the first try.
pub const MOST_RETRIES: u64 = 5;

/// How long outputs can be kept. The bucket has a rule for each.
pub const KEPT_DAYS: [u64; 5] = [7, 14, 30, 90, 365];

/// A run can be run again for this long after it was first started.
pub const DAYS_SOURCES_ARE_KEPT: u64 = 30;

/// What the name of every secret for a job starts with, in Secrets Manager.
/// The platform's own have no `/`.
pub const SECRETS: &str = "pipe/";

/// Where one is, by its repository's number and what jobs call it.
pub fn secret_key(repository: u64, name: &str) -> String {
    format!("{SECRETS}{repository}/{name}")
}

/// What a repository may do here. Anyone who can push to it can use all of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repository {
    /// Whether pushes and pull requests start anything.
    pub enabled: bool,
    /// Jobs at once.
    pub jobs: u64,
    /// CPUs at once, so also the most that one job can have.
    pub cpus: u64,
    /// The longest timeout that a job may have.
    pub job_hours: u64,
    /// Jobs that aren't to run here, each as `pipeline.job`.
    pub leave_out: Vec<String>,
}

impl Default for Repository {
    fn default() -> Self {
        Self {
            enabled: true,
            jobs: 4,
            cpus: 16,
            job_hours: 2,
            leave_out: Vec::new(),
        }
    }
}

/// Where a repository's items are.
pub fn repository_key(id: u64) -> String {
    format!("REPO#{id}")
}
