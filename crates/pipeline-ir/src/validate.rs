//! Rules a document's shape can't express.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::model::*;
use crate::names::{Id, RelPath};

/// The largest integer every JSON reader keeps exactly.
const MAX_INTEGER: u64 = (1 << 53) - 1;

/// One thing wrong with a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Such as `jobs.web`.
    pub at: String,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.at, self.message)
    }
}

/// Everything wrong with a document; empty if it can be used.
pub fn validate(pipeline: &Pipeline) -> Vec<Problem> {
    let mut check = Check {
        pipeline,
        problems: Vec::new(),
    };
    check.pipeline();
    for (id, job) in &pipeline.jobs {
        check.job(&format!("jobs.{id}"), job);
    }
    check.cycles();
    check.problems
}

struct Check<'a> {
    pipeline: &'a Pipeline,
    problems: Vec<Problem>,
}

impl Check<'_> {
    fn say(&mut self, at: &str, message: impl Into<String>) {
        self.problems.push(Problem {
            at: at.into(),
            message: message.into(),
        });
    }

    fn pipeline(&mut self) {
        let p = self.pipeline;
        if p.triggers.is_empty() {
            self.say("triggers", "at least one is needed");
        }
        for trigger in &p.triggers {
            if matches!(trigger, Trigger::Push { branches } if branches.is_empty()) {
                self.say("triggers", "a push trigger needs a branch");
            }
        }
        if p.jobs.is_empty() {
            self.say("jobs", "at least one is needed");
        }
        for (id, parameter) in &p.parameters {
            self.parameter(&format!("parameters.{id}"), parameter);
        }
        for (id, source) in &p.sources {
            if let Source::Git { url, commit, .. } = source {
                let at = format!("sources.{id}");
                if !url.starts_with("https://") {
                    self.say(&at, "the url must be https");
                }
                if !(matches!(commit.len(), 40 | 64) && is_lower_hex(commit)) {
                    self.say(&at, format!("'{commit}' is not a full commit hash"));
                }
            }
        }
        self.extensions("extensions", &p.extensions);
    }

    fn parameter(&mut self, at: &str, parameter: &Parameter) {
        match parameter {
            Parameter::String {
                default,
                choices: Some(choices),
                ..
            } => {
                if choices.is_empty() {
                    self.say(at, "choices is empty; use null to allow any text");
                } else if default.as_ref().is_some_and(|d| !choices.contains(d)) {
                    self.say(at, "the default is not one of its choices");
                }
            }
            Parameter::Integer {
                default,
                minimum,
                maximum,
                ..
            } => {
                let given = [default, minimum, maximum];
                if given
                    .into_iter()
                    .flatten()
                    .any(|n| n.unsigned_abs() > MAX_INTEGER)
                {
                    self.say(at, "a number is too large");
                }
                let low = minimum.unwrap_or(i64::MIN);
                let high = maximum.unwrap_or(i64::MAX);
                if low > high {
                    self.say(at, "the minimum is above the maximum");
                } else if default.is_some_and(|d| d < low || d > high) {
                    self.say(at, "the default is out of range");
                }
            }
            Parameter::String { .. } | Parameter::Boolean { .. } => {}
        }
    }

    fn job(&mut self, at: &str, job: &Job) {
        let p = self.pipeline;
        for (name, n) in [
            ("cpus", job.requires.cpus),
            ("memory_bytes", job.requires.memory_bytes),
            ("disk_bytes", job.requires.disk_bytes),
            ("timeout_seconds", job.timeout_seconds),
        ] {
            if n == 0 {
                self.say(at, format!("{name} must be above 0"));
            }
        }
        let retry = &job.retry;
        for (name, n) in [
            ("cpus", job.requires.cpus),
            ("memory_bytes", job.requires.memory_bytes),
            ("disk_bytes", job.requires.disk_bytes),
            ("timeout_seconds", job.timeout_seconds),
            ("cancel_grace_seconds", job.cancel_grace_seconds),
            ("retry.infrastructure_loss", retry.infrastructure_loss),
            ("retry.command_failure", retry.command_failure),
            ("retry.backoff_seconds", retry.backoff_seconds),
        ] {
            if n > MAX_INTEGER {
                self.say(at, format!("{name} is too large"));
            }
        }
        if let Environment::Container { image } = &job.environment {
            let hash = image.split_once("@sha256:").map(|(_, hash)| hash);
            if !hash.is_some_and(|h| h.len() == 64 && is_lower_hex(h)) {
                self.say(at, format!("image '{image}' is not pinned by digest"));
            }
        }
        for need in &job.needs {
            if !p.jobs.contains_key(need) {
                self.say(at, format!("unknown job '{need}'"));
            }
        }
        self.inputs(at, job);
        if let Some(condition) = &job.when {
            self.condition(at, condition);
        }
        self.actions(at, job);
        for (id, output) in &job.outputs {
            if output.retention_days == 0 || output.retention_days > MAX_INTEGER {
                self.say(at, format!("output '{id}' must be kept for at least a day"));
            }
        }
        if let Some(checkpoint) = &job.checkpoint {
            if checkpoint.interval_seconds == 0 || checkpoint.interval_seconds > MAX_INTEGER {
                self.say(at, "the checkpoint interval must be above 0");
            }
            if retry.infrastructure_loss == 0 {
                self.say(
                    at,
                    "a checkpoint is no use with no retry after infrastructure loss",
                );
            }
        }
        for (id, cache) in &job.dependency_caches {
            if cache.paths.is_empty() || cache.key_files.is_empty() {
                self.say(at, format!("cache '{id}' needs a path and a key file"));
            }
        }
        if job.external_effects && job.result_cache {
            self.say(at, "has external effects, so its result can't be cached");
        }
        if job.run_on == RunOn::Failure && job.dependencies().next().is_none() {
            self.say(at, "runs on failure, but depends on no job that could fail");
        }
        self.extensions(at, &job.extensions);
    }

    fn inputs(&mut self, at: &str, job: &Job) {
        let (mut sources, mut made): (Vec<&RelPath>, Vec<&RelPath>) = Default::default();
        for input in &job.inputs {
            match &input.from {
                Origin::Source(id) => {
                    sources.push(&input.path);
                    if !self.pipeline.sources.contains_key(id) {
                        self.say(at, format!("unknown source '{id}'"));
                    }
                }
                Origin::JobOutput(JobOutput { job: from, output }) => {
                    made.push(&input.path);
                    match self.pipeline.jobs.get(from) {
                        None => self.say(at, format!("unknown job '{from}'")),
                        Some(j) if !j.outputs.contains_key(output) => {
                            self.say(at, format!("job '{from}' has no output '{output}'"));
                        }
                        Some(j) if j.allow_failure => {
                            self.say(
                                at,
                                format!("job '{from}' may fail, and leave no '{output}' to take"),
                            );
                        }
                        Some(_) => {}
                    }
                    if job.run_on != RunOn::Success {
                        self.say(
                            at,
                            format!("takes an output of '{from}', so run_on must be 'success'"),
                        );
                    }
                }
            }
        }
        // An output may be put inside a source, but no two of a kind may meet.
        for paths in [sources, made] {
            for (n, a) in paths.iter().enumerate() {
                for b in paths[n + 1..].iter().filter(|b| a.overlaps(b)) {
                    self.say(at, format!("inputs overlap: '{a}' and '{b}'"));
                }
            }
        }
    }

    fn actions(&mut self, at: &str, job: &Job) {
        if job.actions.is_empty() {
            self.say(at, "at least one action is needed");
        }
        let mut seen = BTreeSet::new();
        for action in &job.actions {
            if !seen.insert(&action.id) {
                self.say(at, format!("duplicate action id '{}'", action.id));
            }
            let empty = match &action.command {
                Command::Shell { script } => script.trim().is_empty(),
                Command::Exec { argv } => argv.first().is_none_or(|a| a.is_empty()),
            };
            if empty {
                self.say(at, format!("action '{}' has no command", action.id));
            }
            for value in action.env.values() {
                match value {
                    Value::Param(id) => self.param(at, id),
                    Value::Secret(id) => {
                        if !self.pipeline.secrets.contains_key(id) {
                            self.say(at, format!("undeclared secret '{id}'"));
                        }
                        if job.result_cache {
                            self.say(
                                at,
                                format!("uses secret '{id}', so its result can't be cached"),
                            );
                        }
                    }
                    Value::Literal(_) | Value::Context(_) => {}
                }
            }
        }
    }

    fn param(&mut self, at: &str, id: &Id) {
        if !self.pipeline.parameters.contains_key(id) {
            self.say(at, format!("undeclared parameter '{id}'"));
        }
    }

    fn condition(&mut self, at: &str, condition: &Condition) {
        match condition {
            Condition::Equal(sides) => {
                for side in sides {
                    match side {
                        Operand::Param(id) => self.param(at, id),
                        Operand::Literal(Scalar::Integer(n)) if n.unsigned_abs() > MAX_INTEGER => {
                            self.say(at, "a number is too large");
                        }
                        Operand::Literal(_) | Operand::Context(_) => {}
                    }
                }
                if let [Some(a), Some(b)] = sides.each_ref().map(|s| self.kind(s))
                    && a != b
                {
                    self.say(at, format!("compares {a} with {b}, which are never equal"));
                }
            }
            Condition::Not(inner) => self.condition(at, inner),
            Condition::All(inner) | Condition::Any(inner) => {
                if inner.is_empty() {
                    self.say(at, "an empty 'all' or 'any'");
                }
                for one in inner {
                    self.condition(at, one);
                }
            }
        }
    }

    /// An operand's type, unless its parameter isn't declared.
    fn kind(&self, operand: &Operand) -> Option<&'static str> {
        Some(match operand {
            Operand::Literal(Scalar::Boolean(_)) => "a boolean",
            Operand::Literal(Scalar::Integer(_)) => "an integer",
            Operand::Literal(Scalar::String(_)) | Operand::Context(_) => "a string",
            Operand::Param(id) => match self.pipeline.parameters.get(id)? {
                Parameter::Boolean { .. } => "a boolean",
                Parameter::Integer { .. } => "an integer",
                Parameter::String { .. } => "a string",
            },
        })
    }

    /// Fractions print differently in different languages, and would make
    /// the digest depend on who wrote it.
    fn extensions(&mut self, at: &str, extensions: &Extensions) {
        fn exact(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::Number(n) => {
                    n.as_u64().is_some_and(|n| n <= MAX_INTEGER)
                        || n.as_i64().is_some_and(|n| n.unsigned_abs() <= MAX_INTEGER)
                }
                serde_json::Value::Array(items) => items.iter().all(exact),
                serde_json::Value::Object(map) => map.values().all(exact),
                _ => true,
            }
        }
        for (backend, settings) in extensions {
            if !settings.values().all(exact) {
                self.say(
                    at,
                    format!("extension '{backend}' has a number that isn't a safe integer"),
                );
            }
        }
    }

    fn cycles(&mut self) {
        let mut waiting: BTreeMap<&Id, BTreeSet<&Id>> = self
            .pipeline
            .jobs
            .iter()
            .map(|(id, job)| {
                (
                    id,
                    job.dependencies()
                        .filter(|d| self.pipeline.jobs.contains_key(d))
                        .collect(),
                )
            })
            .collect();
        loop {
            let ready: BTreeSet<&Id> = waiting
                .iter()
                .filter(|(_, d)| d.is_empty())
                .map(|(id, _)| *id)
                .collect();
            if ready.is_empty() {
                break;
            }
            waiting.retain(|id, _| !ready.contains(id));
            for dependencies in waiting.values_mut() {
                dependencies.retain(|d| !ready.contains(d));
            }
        }
        // What's left waits on itself, or on something that does: walking
        // from any of it comes round.
        let Some(mut at) = waiting.keys().next().copied() else {
            return;
        };
        let mut path = Vec::new();
        while !path.contains(&at) {
            path.push(at);
            at = waiting[at].first().expect("only jobs that wait are left");
        }
        let start = path
            .iter()
            .position(|id| *id == at)
            .expect("just found in the path");
        let names: Vec<&str> = path[start..]
            .iter()
            .chain([&at])
            .map(|id| id.as_str())
            .collect();
        self.say("jobs", format!("dependency cycle: {}", names.join(" -> ")));
    }
}

impl Job {
    /// The jobs this one waits for; one may come up more than once.
    pub fn dependencies(&self) -> impl Iterator<Item = &Id> {
        let from_inputs = self.inputs.iter().filter_map(|input| match &input.from {
            Origin::JobOutput(from) => Some(&from.job),
            Origin::Source(_) => None,
        });
        self.needs.iter().chain(from_inputs)
    }
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
