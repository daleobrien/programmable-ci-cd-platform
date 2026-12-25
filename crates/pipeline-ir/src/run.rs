//! What a pipeline means once it is running. Every backend that runs jobs
//! itself uses these rules, so they can't come to differ.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Condition, ConditionContext, Operand, Parameter, Pipeline, RunOn, Scalar};
use crate::names::Id;

/// What started a run, as far as conditions can see.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub event: String,
    /// Empty if there is none, as for a pull request.
    pub branch: String,
    pub parameters: BTreeMap<Id, Scalar>,
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Succeeded,
    Failed,
    /// Skipped, cancelled or left out.
    NotRun,
}

/// What to do with a job that hasn't started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    Wait,
    Run,
    Skip(String),
}

impl Pipeline {
    /// What to do with a waiting job, given all that have ended.
    pub fn next(&self, id: &Id, ended: &BTreeMap<Id, Ended>, start: &Start) -> Next {
        let job = &self.jobs[id];
        let before: BTreeSet<&Id> = job.dependencies().collect();
        if before.iter().any(|d| !ended.contains_key(*d)) {
            return Next::Wait;
        }
        match job.run_on {
            RunOn::Success => {
                let good = |id: &Id| match ended[id] {
                    Ended::Succeeded => true,
                    Ended::Failed => self.jobs[id].allow_failure,
                    Ended::NotRun => false,
                };
                if let Some(bad) = before.iter().find(|d| !good(d)) {
                    return Next::Skip(format!("{bad} didn't succeed"));
                }
            }
            RunOn::Failure if !self.any_failed(&before, ended) => {
                return Next::Skip("nothing before it failed".into());
            }
            RunOn::Failure | RunOn::Always => {}
        }
        match &job.when {
            Some(condition) if !condition.holds(start) => {
                Next::Skip("its condition doesn't hold".into())
            }
            _ => Next::Run,
        }
    }

    /// Whether a job's end makes the run a failure.
    pub fn counts_as_failure(&self, id: &Id, ended: Ended) -> bool {
        ended == Ended::Failed && !self.jobs[id].allow_failure
    }

    /// Whether any of these failed, or anything they waited for.
    fn any_failed(&self, jobs: &BTreeSet<&Id>, ended: &BTreeMap<Id, Ended>) -> bool {
        jobs.iter().any(|id| {
            let before = self.jobs[*id].dependencies().collect();
            self.counts_as_failure(id, ended[*id]) || self.any_failed(&before, ended)
        })
    }
}

impl Condition {
    pub fn holds(&self, start: &Start) -> bool {
        let resolve = |operand: &Operand| match operand {
            Operand::Literal(value) => value.clone(),
            Operand::Param(id) => start.parameters[id].clone(),
            Operand::Context(ConditionContext::Event) => Scalar::String(start.event.clone()),
            Operand::Context(ConditionContext::Branch) => Scalar::String(start.branch.clone()),
        };
        match self {
            Condition::Equal([a, b]) => resolve(a) == resolve(b),
            Condition::Not(inner) => !inner.holds(start),
            Condition::All(all) => all.iter().all(|c| c.holds(start)),
            Condition::Any(any) => any.iter().any(|c| c.holds(start)),
        }
    }
}

/// A value as an environment variable holds it.
impl std::fmt::Display for Scalar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scalar::Boolean(b) => write!(f, "{b}"),
            Scalar::Integer(n) => write!(f, "{n}"),
            Scalar::String(s) => f.write_str(s),
        }
    }
}

impl Pipeline {
    /// Each parameter's value, from what was given and the defaults.
    pub fn values(&self, given: &BTreeMap<String, String>) -> Result<BTreeMap<Id, Scalar>, String> {
        let mut wrong = Vec::new();
        for name in given.keys() {
            if !self.parameters.keys().any(|id| id.as_str() == name) {
                wrong.push(format!("no parameter '{name}'"));
            }
        }
        let mut values = BTreeMap::new();
        for (id, parameter) in &self.parameters {
            match value(parameter, given.get(id.as_str()).map(String::as_str)) {
                Ok(value) => {
                    values.insert(id.clone(), value);
                }
                Err(why) => wrong.push(format!("parameter '{id}' {why}")),
            }
        }
        if wrong.is_empty() {
            Ok(values)
        } else {
            Err(wrong.join("\n"))
        }
    }
}

fn value(parameter: &Parameter, given: Option<&str>) -> Result<Scalar, String> {
    let missing = || "has no default, so it must be given".to_string();
    match parameter {
        Parameter::String {
            default, choices, ..
        } => {
            let text = given.or(default.as_deref()).ok_or_else(missing)?;
            match choices {
                Some(choices) if !choices.iter().any(|c| c == text) => {
                    Err(format!("must be one of: {}", choices.join(", ")))
                }
                _ => Ok(Scalar::String(text.into())),
            }
        }
        Parameter::Integer {
            default,
            minimum,
            maximum,
            ..
        } => {
            let number = match given {
                Some(text) => text
                    .parse()
                    .map_err(|_| format!("must be a whole number, not '{text}'"))?,
                None => default.ok_or_else(missing)?,
            };
            if minimum.is_some_and(|m| number < m) {
                return Err(format!("must be at least {}", minimum.unwrap_or_default()));
            }
            if maximum.is_some_and(|m| number > m) {
                return Err(format!("must be at most {}", maximum.unwrap_or_default()));
            }
            Ok(Scalar::Integer(number))
        }
        Parameter::Boolean { default, .. } => match given {
            Some("true") => Ok(Scalar::Boolean(true)),
            Some("false") => Ok(Scalar::Boolean(false)),
            Some(text) => Err(format!("must be true or false, not '{text}'")),
            None => default.map(Scalar::Boolean).ok_or_else(missing),
        },
    }
}
