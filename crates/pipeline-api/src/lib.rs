//! Write pipelines in Rust.
//!
//! A pipeline crate is a small program, by default in `.pipe/`, that the
//! `pipe` command builds and runs:
//!
//! ```no_run
//! use pipeline_api::*;
//!
//! fn main() -> std::process::ExitCode {
//!     Pipelines::new().add("site", site).write()
//! }
//!
//! fn site(p: &Pipeline) {
//!     p.on_push(["main"]);
//!     let code = p.source("code");
//!
//!     let build = p.job("build", Machine::linux(Arch::X86_64).cpus(4));
//!     build.input(&code, "code").working_directory("code");
//!     build.run("build", "make site");
//!     let page = build.directory("page", "code/site");
//!
//!     let token = p.secret("deploy-token", "Lets the job publish");
//!     let publish = p.job("publish", Machine::linux(Arch::Any));
//!     publish.input(&page, "site").external_effects();
//!     publish.when(branch().equals("main"));
//!     publish.run("publish", "./publish site").env("TOKEN", &token);
//! }
//! ```
//!
//! Rust's own `if` and `for` run now, while the pipeline is being described.
//! What can only be known in a run goes through [`Job::when`]. Jobs run at
//! the same time unless one takes another's output or [`Job::needs`] it; the
//! order they are written in means nothing.
//!
//! The program must describe the same pipelines every time, so it mustn't use
//! the clock, the network or environment variables. `pipe` runs it with an
//! empty environment.
//!
//! Mistakes don't panic. They are collected, and `pipe` reports them all with
//! the line each is on.

mod condition;
mod evaluate;
mod job;
mod pipeline;

pub use condition::{Condition, Event, Operand, Param, branch, event};
pub use evaluate::{
    Evaluated, Evaluation, FORMAT, Mistake, OUTPUT_VARIABLE, Pipelines, Place, read,
};
pub use job::{Action, DependencyCache, EnvValue, Input, Job, Machine, Output};
pub use pipeline::{Concurrency, Pipeline, Secret, Source};

pub use pipeline_ir::{Arch, ContextValue as Context};
pub use serde_json::json;

use std::time::Duration;

pub const fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

pub const fn minutes(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

pub const fn hours(n: u64) -> Duration {
    Duration::from_secs(n * 60 * 60)
}
