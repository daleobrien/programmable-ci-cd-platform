//! The canonical pipeline IR (draft 0.1).
//!
//! One document describes one pipeline. Every field is required, so a default
//! can never change what an existing document means, and unknown fields are
//! errors, so an older reader never silently ignores new semantics.
//!
//! Nothing is substituted into scripts: run-time data reaches a command only
//! through [`Value`]s in its environment.

mod digest;
mod graph;
mod model;
mod names;
mod run;
mod validate;

pub use digest::{canonical, digest};
pub use model::*;
pub use names::{EnvName, Id, RelPath};
pub use run::{Ended, Next, Start};
pub use validate::{Problem, validate};

/// The version this crate reads and writes.
pub const IR_VERSION: &str = "0.1";

/// Why a document was refused.
#[derive(Debug)]
pub enum Error {
    /// Not JSON, or not the shape of an IR document.
    Parse(serde_json::Error),
    /// Another version of the IR.
    Version(String),
    /// The right shape, but it doesn't make sense.
    Invalid(Vec<Problem>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Parse(e) => write!(f, "not a valid IR document: {e}"),
            Error::Version(v) => write!(
                f,
                "IR version {v} is not supported; this reads {IR_VERSION}"
            ),
            Error::Invalid(problems) => {
                for (n, p) in problems.iter().enumerate() {
                    write!(f, "{}{p}", if n == 0 { "" } else { "\n" })?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {}

/// Reads and validates a document.
pub fn parse(json: &str) -> Result<Pipeline, Error> {
    // The version first: a newer document may differ in ways that would
    // otherwise be reported as unknown fields.
    #[derive(serde::Deserialize)]
    struct Version {
        ir_version: String,
    }
    let version: Version = serde_json::from_str(json).map_err(Error::Parse)?;
    if version.ir_version != IR_VERSION {
        return Err(Error::Version(version.ir_version));
    }
    let pipeline: Pipeline = serde_json::from_str(json).map_err(Error::Parse)?;
    let problems = validate(&pipeline);
    if problems.is_empty() {
        Ok(pipeline)
    } else {
        Err(Error::Invalid(problems))
    }
}

/// The JSON Schema for a document, generated from the types.
///
/// It covers a document's shape. References, cycles and other rules that span
/// fields are only in [`validate`].
pub fn schema() -> serde_json::Value {
    let settings = schemars::generate::SchemaSettings::draft2020_12().for_serialize();
    settings
        .into_generator()
        .into_root_schema_for::<Pipeline>()
        .into()
}
