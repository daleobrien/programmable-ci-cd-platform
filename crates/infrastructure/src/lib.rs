//! The AWS resources the platform needs, as CloudFormation templates.
//!
//! There are three stacks:
//!
//! - **budget** warns by email about spending. It is in `us-east-1`, because
//!   CloudFormation can't make budgets in every region.
//! - **storage** has what is kept: runs, pipelines, images and the program
//!   that the functions run.
//! - **control** has what acts: the API, functions, queue and state machine.
//!   It can be deleted and made again without losing anything.

mod control;
mod storage;

pub use control::control;
pub use control_plane::Limits;
pub use storage::{budget, storage};

/// Everything is named or tagged with this.
pub const NAME: &str = "pipe";
pub const BUDGET_REGION: &str = "us-east-1";

const DAYS_LOGS_ARE_KEPT: u32 = 30;
const DAYS_PIPELINES_ARE_KEPT: u32 = 90;

/// Something the storage stack makes, in the control stack.
fn import(what: &str) -> serde_json::Value {
    serde_json::json!({ "Fn::ImportValue": format!("{NAME}-{what}") })
}

fn export(what: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "Value": value, "Export": { "Name": format!("{NAME}-{what}") } })
}
