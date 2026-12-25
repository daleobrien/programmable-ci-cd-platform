//! What this platform can't do, found before a run is taken.

use pipeline_ir::{Os, Pipeline, Problem};

use crate::Limits;
use crate::store::MOST_JOBS;

/// Everything that stops a checked pipeline from running here.
pub fn check(pipeline: &Pipeline, limits: &Limits) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut refuse = |at: String, message: String| problems.push(Problem { at, message });
    if pipeline.jobs.len() > MOST_JOBS {
        refuse("jobs".into(), format!("AWS takes at most {MOST_JOBS}"));
    }
    if pipeline.concurrency.is_some() {
        refuse("concurrency".into(), "not supported on AWS yet".into());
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
        if job.requires.cpus > limits.cpus {
            let (needs, most) = (job.requires.cpus, limits.cpus);
            refuse(at(), format!("needs {needs} CPUs; the limit is {most}"));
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
            for key in settings.keys() {
                refuse(at(), format!("aws has no setting '{key}' for a job"));
            }
        }
    }
    problems
}
