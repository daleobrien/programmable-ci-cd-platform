//! Running a pipeline crate, and what it hands back to `pipe`.

use std::fmt::{self, Write as _};
use std::panic::Location;
use std::process::ExitCode;

use pipeline_ir as ir;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pipeline::{At, Pipeline};

/// The layout of [`Evaluation`]. `pipe` refuses one it doesn't know, since a
/// project chooses its own version of this crate.
pub const FORMAT: u32 = 1;

/// Where `pipe` wants the evaluation written.
pub const OUTPUT_VARIABLE: &str = "PIPE_OUTPUT";

/// What a pipeline crate describes.
#[derive(Debug, Serialize, Deserialize)]
pub struct Evaluation {
    pub format: u32,
    pub pipelines: Vec<Evaluated>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Evaluated {
    pub name: String,
    /// The pipeline's IR, unless there are mistakes in it.
    pub document: Option<Value>,
    pub mistakes: Vec<Mistake>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mistake {
    /// Such as `jobs.web`.
    pub at: String,
    pub message: String,
    pub place: Option<Place>,
}

/// A line of the pipeline crate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

impl From<At> for Place {
    fn from(at: At) -> Self {
        Self {
            file: at.file().into(),
            line: at.line(),
            column: at.column(),
        }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.column)
    }
}

/// Every pipeline a crate describes.
#[derive(Default)]
#[must_use = "end with `.write()`"]
pub struct Pipelines(Vec<Pipeline>);

impl Pipelines {
    pub fn new() -> Self {
        Self::default()
    }

    /// Describes a pipeline by calling `define`.
    #[track_caller]
    pub fn add(mut self, name: &str, define: impl FnOnce(&Pipeline)) -> Self {
        let place = Location::caller();
        let pipeline = Pipeline::new(name, place);
        if self.0.iter().any(|p| p.state.borrow().name == name) {
            let message = format!("'{name}' is already declared");
            pipeline
                .state
                .borrow_mut()
                .mistake("pipelines", message, place);
        }
        define(&pipeline);
        self.0.push(pipeline);
        self
    }

    /// The result, for a pipeline crate's own tests. A `main` function wants
    /// [`write`](Self::write).
    pub fn evaluate(self) -> Evaluation {
        Evaluation {
            format: FORMAT,
            pipelines: self.0.iter().map(Pipeline::finish).collect(),
        }
    }

    /// Hands the pipelines to `pipe`.
    pub fn write(self) -> ExitCode {
        let Some(path) = std::env::var_os(OUTPUT_VARIABLE) else {
            eprintln!("This describes pipelines. Use it through the pipe command: pipe check");
            return ExitCode::from(2);
        };
        let json = serde_json::to_vec(&self.evaluate()).expect("an evaluation is JSON");
        match std::fs::write(&path, json) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("can't write {}: {e}", path.display());
                ExitCode::FAILURE
            }
        }
    }
}

/// Reads what a pipeline crate wrote, and checks it again: the crate may use
/// another version of this one, or none. `folder` is where to say it is.
pub fn read(written: &str, folder: &str) -> Result<Vec<ir::Pipeline>, String> {
    let unreadable = |e| format!("error: can't read what the pipeline crate wrote: {e}");
    let value: Value = serde_json::from_str(written).map_err(unreadable)?;
    if value["format"] != FORMAT {
        return Err(format!(
            "error: this pipe reads evaluation format {FORMAT}, but the project's pipeline-api writes {}",
            value["format"]
        ));
    }
    let evaluation: Evaluation = serde_json::from_value(value).map_err(unreadable)?;
    if evaluation.pipelines.is_empty() {
        return Err("error: the pipeline crate describes no pipelines".into());
    }
    let mut pipelines = Vec::new();
    let mut errors = String::new();
    for pipeline in evaluation.pipelines {
        for mistake in &pipeline.mistakes {
            let _ = writeln!(
                errors,
                "error: {}: {}: {}",
                pipeline.name, mistake.at, mistake.message
            );
            if let Some(place) = &mistake.place {
                let _ = writeln!(errors, "  --> {folder}/{place}");
            }
        }
        match pipeline.document.map(|d| ir::parse(&d.to_string())) {
            Some(Ok(parsed)) => pipelines.push(parsed),
            Some(Err(e)) => {
                let _ = writeln!(errors, "error: {}: {e}", pipeline.name);
            }
            None => {}
        }
    }
    match errors.is_empty() {
        true => Ok(pipelines),
        false => Err(errors.trim_end().into()),
    }
}
