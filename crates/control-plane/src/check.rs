//! What this platform can't do, found before a run is taken.

use pipeline_ir::{Environment, Os, Pipeline, Problem, Value};

use crate::files::{KEPT_DAYS, kept_days};
use crate::store::MOST_JOBS;
use crate::{Limits, machines};

/// Of each kind. Every one can cost as much as the first try.
pub const MOST_RETRIES: u64 = 5;

/// Everything that stops a checked pipeline from running here.
pub fn check(pipeline: &Pipeline, limits: &Limits) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut refuse = |at: String, message: String| problems.push(Problem { at, message });
    if pipeline.jobs.len() > MOST_JOBS {
        refuse("jobs".into(), format!("AWS takes at most {MOST_JOBS}"));
    }
    let ours = |id: &pipeline_ir::Id| id.as_str() == "aws";
    for (_, settings) in pipeline.extensions.iter().filter(|(id, _)| ours(id)) {
        for key in settings.keys() {
            refuse("extensions".into(), format!("aws has no setting '{key}'"));
        }
    }
    for (id, job) in &pipeline.jobs {
        let at = || format!("jobs.{id}");
        if job.requires.os == Os::Macos {
            let why = "AWS runs only Linux jobs; run this one on a Mac or on GitHub";
            refuse(at(), why.into());
        }
        match machines::cpus(job) {
            None => refuse(at(), "needs more than any machine it could have".into()),
            Some(cpus) if cpus > limits.cpus => {
                let most = limits.cpus;
                refuse(
                    at(),
                    format!("needs a machine with {cpus} CPUs; the limit is {most}"),
                );
            }
            Some(_) => {}
        }
        if matches!(job.environment, Environment::Container { .. }) {
            refuse(at(), "containers are not supported on AWS yet".into());
        }
        if job.retry.infrastructure_loss.max(job.retry.command_failure) > MOST_RETRIES {
            let why = format!("may be retried at most {MOST_RETRIES} times for each reason");
            refuse(at(), why);
        }
        let mut values = job.actions.iter().flat_map(|a| a.env.values());
        if values.any(|v| matches!(v, Value::Secret(_))) {
            refuse(at(), "secrets are not supported on AWS yet".into());
        }
        if job
            .outputs
            .values()
            .any(|o| kept_days(o.retention_days).is_none())
        {
            let most = KEPT_DAYS[KEPT_DAYS.len() - 1];
            refuse(at(), format!("AWS keeps outputs for at most {most} days"));
        }
        if job.timeout_seconds > limits.job_hours * 3600 {
            let minutes = job.timeout_seconds.div_ceil(60);
            let most = limits.job_hours;
            refuse(
                at(),
                format!("may take {minutes} minutes; the limit is {most} hours"),
            );
        }
        for (_, settings) in job.extensions.iter().filter(|(id, _)| ours(id)) {
            for key in settings.keys().filter(|key| *key != machines::ONLY) {
                refuse(at(), format!("aws has no setting '{key}' for a job"));
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Those that a deployment has unless told otherwise.
    const LIMITS: Limits = Limits {
        jobs: 8,
        jobs_per_run: 4,
        cpus: 128,
        job_hours: 30,
    };

    #[test]
    fn all_of_ecads_checks_but_the_macs_can_run() {
        let text = include_str!("../../pipeline-ir/tests/valid/ecad-ci.json");
        let mut pipeline = pipeline_ir::parse(text).unwrap();
        let wrong = check(&pipeline, &LIMITS);
        assert!(!wrong.is_empty() && wrong.iter().all(|p| p.at == "jobs.mac-app"));
        pipeline.jobs.retain(|id, _| id.as_str() != "mac-app");
        assert_eq!(check(&pipeline, &LIMITS), []);
    }

    #[test]
    fn ecads_routing_evals_can_run() {
        let large = include_str!("../../pipeline-ir/tests/valid/ecad-routing-eval.json");
        let small = include_str!("../../pipeline-ir/tests/valid/ecad-routing-eval-small.json");
        for (text, kind) in [(large, "c8g.24xlarge"), (small, "c8g.12xlarge")] {
            let pipeline = pipeline_ir::parse(text).unwrap();
            assert_eq!(check(&pipeline, &LIMITS), [], "{kind}");
            for job in pipeline.jobs.values() {
                let kinds: Vec<_> = machines::choose(job).into_iter().map(|m| m.kind).collect();
                assert_eq!(kinds, [kind]);
            }
        }
    }
}
