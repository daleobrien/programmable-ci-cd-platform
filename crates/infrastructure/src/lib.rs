//! The AWS resources the platform needs, as CloudFormation templates.
//!
//! There are five stacks:
//!
//! - **deployer** lets this repository's pipeline deploy the rest, and keeps
//!   the settings to do it with. Only a person deploys this one.
//! - **budget** warns by email about spending. It is in `us-east-1`, because
//!   CloudFormation can't make budgets in every region.
//! - **storage** has what is kept: runs, pipelines, images and the program
//!   that the functions run.
//! - **machines** has what jobs' machines are made from: their network, a
//!   launch template and an image for each kind of processor.
//! - **control** has what acts: the API, functions, queue and state machine.
//!   It can be deleted and made again without losing anything.

mod control;
mod deployer;
mod machines;
mod storage;

pub use control::{FROM_MACHINES, control};
pub use deployer::deployer;
pub use limits::Limits;
pub use machines::machines;
pub use storage::{budget, storage};

/// Everything is named or tagged with this.
pub const NAME: &str = "pipe";
/// The secret that has the key of our GitHub App, in the storage stack.
pub const GITHUB_KEY: &str = "PipeGitHubKey";
/// The secret that GitHub signs its webhook with. It's apart from the key, so
/// that what the internet can call can't read that.
pub const GITHUB_HOOK: &str = "PipeGitHubHook";
/// The secret with who may look at the pages, and what it takes to have GitHub
/// say who someone is. The function that serves them reads no other.
pub const WEB_SIGN_IN: &str = "PipeWebSignIn";
pub const BUDGET_REGION: &str = "us-east-1";

const DAYS_LOGS_ARE_KEPT: u32 = 30;
const DAYS_PIPELINES_ARE_KEPT: u64 = 90;
/// A run needs its source only until its last job starts.
const DAYS_SOURCES_ARE_KEPT: u64 = 30;
const DAYS_CACHES_ARE_KEPT: u64 = 14;
/// Longer than a job can run. The next attempt reads it soon after that.
const DAYS_CHECKPOINTS_ARE_KEPT: u64 = 7;

fn arn(resource: &str) -> serde_json::Value {
    serde_json::json!({ "Fn::GetAtt": [resource, "Arn"] })
}

/// Something another stack exports.
fn import(what: &str) -> serde_json::Value {
    serde_json::json!({ "Fn::ImportValue": format!("{NAME}-{what}") })
}

fn export(what: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "Value": value, "Export": { "Name": format!("{NAME}-{what}") } })
}
