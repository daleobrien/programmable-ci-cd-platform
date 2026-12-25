//! The AWS resources the platform needs, as CloudFormation templates.
//!
//! There are four stacks:
//!
//! - **budget** warns by email about spending. It is in `us-east-1`, because
//!   CloudFormation can't make budgets in every region.
//! - **storage** has what is kept: runs, pipelines, images and the program
//!   that the functions run.
//! - **machines** has what jobs' machines are made from: their network, a
//!   launch template and an image for each kind of processor.
//! - **control** has what acts: the API, functions, queue and state machine.
//!   It can be deleted and made again without losing anything.

mod control;
mod machines;
mod storage;

pub use control::{FROM_MACHINES, control};
pub use control_plane::Limits;
pub use machines::machines;
pub use storage::{budget, storage};

/// Everything is named or tagged with this.
pub const NAME: &str = "pipe";
pub const BUDGET_REGION: &str = "us-east-1";

const DAYS_LOGS_ARE_KEPT: u32 = 30;
const DAYS_PIPELINES_ARE_KEPT: u64 = 90;
/// A run needs its source only until its last job starts.
const DAYS_SOURCES_ARE_KEPT: u64 = 30;

fn arn(resource: &str) -> serde_json::Value {
    serde_json::json!({ "Fn::GetAtt": [resource, "Arn"] })
}

/// Something the storage stack makes, in the control stack.
fn import(what: &str) -> serde_json::Value {
    serde_json::json!({ "Fn::ImportValue": format!("{NAME}-{what}") })
}

fn export(what: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "Value": value, "Export": { "Name": format!("{NAME}-{what}") } })
}
