//! GitHub's expressions.

use std::collections::BTreeSet;

use pipeline_ir::{
    Condition, ConditionContext, ContextValue, Id, Operand, Parameter, Pipeline, RunOn, Scalar,
    Trigger,
};

/// The run's branch, or nothing. A pull request's ref isn't a branch's.
const BRANCH: &str = "startsWith(github.ref, 'refs/heads/') && github.ref_name || ''";

/// The IR's names for events are GitHub's, but for this one.
const MANUAL: (&str, &str) = ("manual", "workflow_dispatch");

pub fn wrap(expression: &str) -> String {
    format!("${{{{ {expression} }}}}")
}

/// Text that GitHub must leave alone.
pub fn literal(text: &str) -> String {
    text.replace("${{", &wrap("'${{'"))
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A parameter's value. Only a manual run has inputs; others get the default.
pub fn parameter(pipeline: &Pipeline, id: &Id) -> String {
    let manual_only = pipeline
        .triggers
        .iter()
        .all(|t| matches!(t, Trigger::Manual {}));
    let default = match &pipeline.parameters[id] {
        Parameter::String { default, .. } => default.clone().map(serde_json::Value::from),
        Parameter::Integer { default, .. } => default.map(serde_json::Value::from),
        Parameter::Boolean { default, .. } => default.map(serde_json::Value::from),
    };
    match default {
        Some(default) if !manual_only => format!(
            // Through JSON, because an empty or false input would otherwise
            // give way to the default.
            "fromJSON(github.event_name == '{}' && toJSON(inputs.{id}) || {})",
            MANUAL.1,
            quote(&default.to_string())
        ),
        _ => format!("inputs.{id}"),
    }
}

pub fn context(value: ContextValue, job: &Id) -> String {
    match value {
        ContextValue::JobId => job.to_string(),
        ContextValue::RunId => wrap("github.run_id"),
        ContextValue::Attempt => wrap("github.run_attempt"),
        ContextValue::Commit => wrap("github.sha"),
        ContextValue::Branch => wrap(BRANCH),
    }
}

fn condition(pipeline: &Pipeline, condition: &Condition) -> String {
    let join = |all: &[Condition], with: &str| {
        let parts: Vec<String> = all.iter().map(|c| self::condition(pipeline, c)).collect();
        format!("({})", parts.join(with))
    };
    match condition {
        Condition::Equal([a, b]) => {
            // The usual case, written the way a person would.
            for (one, other) in [(a, b), (b, a)] {
                if let (Operand::Context(which), Operand::Literal(Scalar::String(text))) =
                    (one, other)
                {
                    return match which {
                        ConditionContext::Branch if !text.is_empty() => {
                            format!("github.ref == {}", quote(&format!("refs/heads/{text}")))
                        }
                        ConditionContext::Branch => "!startsWith(github.ref, 'refs/heads/')".into(),
                        ConditionContext::Event => {
                            let name = if text == MANUAL.0 { MANUAL.1 } else { text };
                            format!("github.event_name == {}", quote(name))
                        }
                    };
                }
            }
            format!("{} == {}", operand(pipeline, a), operand(pipeline, b))
        }
        Condition::Not(inner) => format!("!({})", self::condition(pipeline, inner)),
        Condition::All(all) => join(all, " && "),
        Condition::Any(any) => join(any, " || "),
    }
}

fn operand(pipeline: &Pipeline, operand: &Operand) -> String {
    match operand {
        Operand::Literal(Scalar::Boolean(b)) => b.to_string(),
        Operand::Literal(Scalar::Integer(n)) => n.to_string(),
        Operand::Literal(Scalar::String(s)) => quote(s),
        Operand::Param(id) => parameter(pipeline, id),
        Operand::Context(ConditionContext::Branch) => format!("({BRANCH})"),
        Operand::Context(ConditionContext::Event) => format!(
            "(github.event_name == '{}' && '{}' || github.event_name)",
            MANUAL.1, MANUAL.0
        ),
    }
}

/// Whether a comparison could come out differently because GitHub ignores
/// case: one of text that isn't from a fixed list.
pub fn ignores_case(pipeline: &Pipeline, condition: &Condition) -> bool {
    let free = |operand: &Operand| match operand {
        Operand::Context(ConditionContext::Branch) => true,
        Operand::Param(id) => matches!(
            pipeline.parameters[id],
            Parameter::String { choices: None, .. }
        ),
        _ => false,
    };
    match condition {
        Condition::Equal(sides) => sides.iter().any(free),
        Condition::Not(inner) => ignores_case(pipeline, inner),
        Condition::All(all) | Condition::Any(all) => all.iter().any(|c| ignores_case(pipeline, c)),
    }
}

/// The jobs a job needs, as GitHub has to be told, and when it runs.
pub fn job_condition(pipeline: &Pipeline, id: &Id) -> (BTreeSet<Id>, Option<String>) {
    let job = &pipeline.jobs[id];
    let mut needs: BTreeSet<Id> = job.dependencies().cloned().collect();
    let before = ancestors(pipeline, id);
    let mut all = Vec::new();
    match job.run_on {
        // GitHub's own rule is the same, if nothing before is out of the
        // ordinary. Otherwise it also skips a job for what an indirect
        // dependency did, and its documentation doesn't settle what an
        // allowed failure counts as.
        RunOn::Success => {
            let ordinary = before.iter().all(|id| {
                let job = &pipeline.jobs[id];
                job.run_on == RunOn::Success && !job.allow_failure
            });
            if !ordinary {
                all.push("!cancelled()".to_string());
                all.extend(needs.iter().map(|need| {
                    let success = format!("needs.{need}.result == 'success'");
                    match pipeline.jobs[need].allow_failure {
                        true => format!("({success} || needs.{need}.result == 'failure')"),
                        false => success,
                    }
                }));
            }
        }
        // Results can only be read of jobs that are needed directly.
        RunOn::Failure => {
            needs = before;
            let failed: Vec<String> = needs
                .iter()
                .filter(|id| !pipeline.jobs[*id].allow_failure)
                .map(|id| format!("needs.{id}.result == 'failure'"))
                .collect();
            all.push("!cancelled()".to_string());
            all.push(match failed.is_empty() {
                true => "false".into(),
                false => format!("({})", failed.join(" || ")),
            });
        }
        RunOn::Always => all.push("!cancelled()".to_string()),
    }
    if let Some(when) = &job.when {
        all.push(condition(pipeline, when));
    }
    let condition = (!all.is_empty()).then(|| wrap(&all.join(" && ")));
    (needs, condition)
}

/// Every job this one waits for, directly or not.
fn ancestors(pipeline: &Pipeline, id: &Id) -> BTreeSet<Id> {
    let mut found = BTreeSet::new();
    let mut next: Vec<&Id> = pipeline.jobs[id].dependencies().collect();
    while let Some(id) = next.pop() {
        if found.insert(id.clone()) {
            next.extend(pipeline.jobs[id].dependencies());
        }
    }
    found
}
