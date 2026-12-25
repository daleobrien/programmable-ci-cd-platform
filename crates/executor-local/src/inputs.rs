//! What a run is given: parameters, and answers to conditions.

use std::collections::BTreeMap;

use pipeline_ir::{Condition, ConditionContext, Id, Operand, Parameter, Pipeline, Scalar};

/// Each parameter's value, from what was given and the defaults.
pub fn parameters(
    pipeline: &Pipeline,
    given: &BTreeMap<String, String>,
) -> Result<BTreeMap<Id, Scalar>, String> {
    let mut wrong = Vec::new();
    for name in given.keys() {
        if !pipeline.parameters.keys().any(|id| id.as_str() == name) {
            wrong.push(format!("no parameter '{name}'"));
        }
    }
    let mut values = BTreeMap::new();
    for (id, parameter) in &pipeline.parameters {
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

/// A value as an environment variable holds it.
pub fn text(value: &Scalar) -> String {
    match value {
        Scalar::Boolean(b) => b.to_string(),
        Scalar::Integer(n) => n.to_string(),
        Scalar::String(s) => s.clone(),
    }
}

/// Whether a condition holds. A local run counts as someone asking.
pub fn holds(condition: &Condition, parameters: &BTreeMap<Id, Scalar>, branch: &str) -> bool {
    let resolve = |operand: &Operand| match operand {
        Operand::Literal(value) => value.clone(),
        Operand::Param(id) => parameters[id].clone(),
        Operand::Context(ConditionContext::Event) => Scalar::String("manual".into()),
        Operand::Context(ConditionContext::Branch) => Scalar::String(branch.into()),
    };
    match condition {
        Condition::Equal([a, b]) => resolve(a) == resolve(b),
        Condition::Not(inner) => !holds(inner, parameters, branch),
        Condition::All(all) => all.iter().all(|c| holds(c, parameters, branch)),
        Condition::Any(any) => any.iter().any(|c| holds(c, parameters, branch)),
    }
}
