//! Compiles a pipeline to a GitHub Actions workflow for GitHub's standard
//! hosted runners.
//!
//! What GitHub can't do is a problem, and nothing is compiled. What it does
//! differently, without changing a result, is a warning. The two are listed
//! in `docs/capability-matrix.md`.

mod compile;
mod expression;
mod runner;
mod yaml;

pub use compile::{Workflow, compile, is_generated, wants};
