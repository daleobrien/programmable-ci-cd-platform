//! Finding, building and running a project's pipeline crate.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use pipeline_api::{Evaluation, FORMAT, OUTPUT_VARIABLE};
use pipeline_ir::Pipeline;
use serde_json::Value;

/// A folder with a pipeline crate in `.pipe/`.
pub struct Project {
    pub root: PathBuf,
}

impl Project {
    /// The folder given, or else the nearest above this one.
    pub fn find(given: Option<&Path>) -> Result<Self, String> {
        let is_project = |folder: &Path| folder.join(".pipe/Cargo.toml").is_file();
        if let Some(folder) = given {
            return match is_project(folder) {
                true => Ok(Self {
                    root: folder.into(),
                }),
                false => Err(format!(
                    "error: {} has no .pipe/Cargo.toml",
                    folder.display()
                )),
            };
        }
        let here = std::env::current_dir().map_err(|e| format!("error: no current folder: {e}"))?;
        here.ancestors()
            .find(|folder| is_project(folder))
            .map(|root| Self { root: root.into() })
            .ok_or_else(|| {
                format!(
                    "error: no .pipe/Cargo.toml in {} or any folder above it",
                    here.display()
                )
            })
    }

    fn crate_folder(&self) -> PathBuf {
        self.root.join(".pipe")
    }

    /// Builds the crate, and gives the path of its program.
    pub fn build(&self, locked: bool) -> Result<PathBuf, String> {
        // Run from inside the crate, so its own toolchain file counts.
        let mut cargo = Command::new("cargo");
        cargo
            .args([
                "build",
                "--quiet",
                "--message-format=json-render-diagnostics",
            ])
            .args(locked.then_some("--locked"))
            .current_dir(self.crate_folder())
            .stderr(Stdio::inherit());
        let built = cargo
            .output()
            .map_err(|e| format!("error: can't run cargo: {e}"))?;
        if !built.status.success() {
            return Err("error: the pipeline crate didn't build".into());
        }
        let programs: Vec<PathBuf> = String::from_utf8_lossy(&built.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|message| Some(PathBuf::from(message.get("executable")?.as_str()?)))
            .collect();
        match <[PathBuf; 1]>::try_from(programs) {
            Ok([program]) => Ok(program),
            Err(programs) => Err(format!(
                "error: the pipeline crate must have one program; it has {}",
                programs.len()
            )),
        }
    }

    /// Runs the program, and checks what it describes.
    pub fn evaluate(&self, program: &Path) -> Result<Vec<Pipeline>, String> {
        let name = format!("pipe-evaluation-{}.json", std::process::id());
        let output = program.with_file_name(name);
        // An empty environment: nothing undeclared can change the answer.
        // What it prints mustn't end up in our own output.
        let status = Command::new(program)
            .env_clear()
            .env(OUTPUT_VARIABLE, &output)
            .current_dir(self.crate_folder())
            .stdin(Stdio::null())
            .stdout(io::stderr())
            .status()
            .map_err(|e| format!("error: can't run {}: {e}", program.display()))?;
        let written = fs::read_to_string(&output);
        let _ = fs::remove_file(&output);
        if !status.success() {
            return Err(format!("error: the pipeline crate failed ({status})"));
        }
        let written = written.map_err(
            |_| "error: the pipeline crate wrote nothing; main must end with Pipelines::write",
        )?;
        self.read(&written)
    }

    fn read(&self, written: &str) -> Result<Vec<Pipeline>, String> {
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
                    let _ = writeln!(errors, "  --> {}/{place}", self.shown_folder());
                }
            }
            // Checked again: the crate may use another version of the IR.
            match pipeline
                .document
                .map(|d| pipeline_ir::parse(&d.to_string()))
            {
                Some(Ok(parsed)) => pipelines.push(parsed),
                Some(Err(e)) => {
                    let _ = writeln!(errors, "error: {}: {e}", pipeline.name);
                }
                None => {}
            }
        }
        if errors.is_empty() {
            Ok(pipelines)
        } else {
            Err(errors.trim_end().into())
        }
    }

    /// The crate's folder as seen from here, so a terminal can open it.
    fn shown_folder(&self) -> String {
        let folder = self.crate_folder();
        let here = std::env::current_dir().unwrap_or_default();
        folder
            .strip_prefix(&here)
            .unwrap_or(&folder)
            .display()
            .to_string()
    }
}

/// The pipeline called this, or the only one.
pub fn choose<'a>(pipelines: &'a [Pipeline], name: Option<&str>) -> Result<&'a Pipeline, String> {
    let names = || {
        let names: Vec<&str> = pipelines.iter().map(|p| p.name.as_str()).collect();
        names.join(", ")
    };
    match (name, pipelines) {
        (Some(name), _) => pipelines
            .iter()
            .find(|p| p.name.as_str() == name)
            .ok_or_else(|| format!("error: no pipeline '{name}'; there are: {}", names())),
        (None, [only]) => Ok(only),
        (None, _) => Err(format!("error: say which pipeline: {}", names())),
    }
}

/// Where two evaluations first differ.
pub fn difference(a: &[Pipeline], b: &[Pipeline]) -> Option<String> {
    fn walk(at: &str, a: &Value, b: &Value) -> Option<String> {
        match (a, b) {
            _ if a == b => None,
            (Value::Object(a), Value::Object(b)) if a.keys().eq(b.keys()) => a
                .iter()
                .find_map(|(key, value)| walk(&format!("{at}.{key}"), value, &b[key])),
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a
                .iter()
                .zip(b)
                .enumerate()
                .find_map(|(n, (a, b))| walk(&format!("{at}[{n}]"), a, b)),
            _ => Some(at.into()),
        }
    }
    let names = |all: &[Pipeline]| all.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    if names(a) != names(b) {
        return Some("the pipelines' names or order".into());
    }
    a.iter().zip(b).find_map(|(a, b)| {
        let value = |p| serde_json::to_value(p).expect("the IR is JSON");
        walk(a.name.as_str(), &value(a), &value(b))
    })
}
