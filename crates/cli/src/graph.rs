//! Drawing a pipeline.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use pipeline_ir::{Arch, Capacity, Id, Job, JobOutput, Origin, Os, Pipeline, RunOn, Trigger};

/// Each job after those it waits for, and what it takes from them.
pub fn text(pipeline: &Pipeline) -> String {
    let triggers: Vec<String> = pipeline.triggers.iter().map(trigger).collect();
    let mut out = format!("{}  ({})\n", pipeline.name, triggers.join(", "));
    let width = pipeline.jobs.keys().map(|id| id.as_str().len()).max();
    let width = width.unwrap_or(0);
    for (id, job) in ordered(pipeline) {
        let _ = writeln!(out, "  {:width$}  {}", id.as_str(), machine(job));
        let mut notes: Vec<String> = edges(job)
            .into_iter()
            .map(|(from, outputs)| match outputs.is_empty() {
                true => format!("after {from}"),
                false => format!("after {from}, taking {}", outputs.join(" and ")),
            })
            .collect();
        notes.extend(remarks(job).into_iter().map(String::from));
        for note in notes {
            let _ = writeln!(out, "  {:width$}    {note}", "");
        }
    }
    out
}

/// A Mermaid flowchart. Dotted lines only set an order; solid ones carry
/// files.
pub fn mermaid(pipeline: &Pipeline) -> String {
    let mut out = format!("---\ntitle: {}\n---\nflowchart LR\n", pipeline.name);
    let jobs = ordered(pipeline);
    // Numbers, because Mermaid keeps some words, such as `end`, for itself.
    let number: BTreeMap<&Id, usize> = jobs
        .iter()
        .enumerate()
        .map(|(n, (id, _))| (*id, n))
        .collect();
    for (id, job) in &jobs {
        let mut label = format!("<b>{id}</b><br/>{}", machine(job));
        for remark in remarks(job) {
            let _ = write!(label, "<br/>{remark}");
        }
        let _ = writeln!(out, "  j{}[\"{label}\"]", number[id]);
    }
    for (id, job) in &jobs {
        for (from, outputs) in edges(job) {
            let (from, to) = (number[from], number[id]);
            let _ = match outputs.is_empty() {
                true => writeln!(out, "  j{from} -.-> j{to}"),
                false => writeln!(out, "  j{from} -->|\"{}\"| j{to}", outputs.join(", ")),
            };
        }
    }
    out
}

fn ordered(pipeline: &Pipeline) -> Vec<(&Id, &Job)> {
    let order = pipeline.order().expect("a checked pipeline has no cycle");
    order
        .into_iter()
        .map(|id| (id, &pipeline.jobs[id]))
        .collect()
}

/// The jobs one waits for, with the outputs it takes from each.
fn edges(job: &Job) -> BTreeMap<&Id, Vec<&str>> {
    let mut edges: BTreeMap<&Id, Vec<&str>> =
        job.dependencies().map(|id| (id, Vec::new())).collect();
    for input in &job.inputs {
        if let Origin::JobOutput(JobOutput { job, output }) = &input.from {
            edges.entry(job).or_default().push(output.as_str());
        }
    }
    edges
}

fn machine(job: &Job) -> String {
    let r = &job.requires;
    let os = match r.os {
        Os::Linux => "Linux",
        Os::Macos => "macOS",
        Os::Any => "any system",
    };
    let arch = match r.arch {
        Arch::X86_64 => " x86_64",
        Arch::Aarch64 => " aarch64",
        Arch::Any => "",
    };
    // Rounded up: a machine must have at least this.
    let gib = |bytes: u64| bytes.div_ceil(1 << 30);
    format!(
        "{os}{arch}, {} CPU{}, {} GiB",
        r.cpus,
        if r.cpus == 1 { "" } else { "s" },
        gib(r.memory_bytes)
    )
}

/// What sets a job apart from one that simply runs.
fn remarks(job: &Job) -> Vec<&'static str> {
    [
        (job.run_on == RunOn::Failure, "only after a failure"),
        (job.run_on == RunOn::Always, "even after a failure"),
        (job.when.is_some(), "has a condition"),
        (job.allow_failure, "may fail"),
        (job.external_effects, "has external effects"),
        (job.capacity == Capacity::OnDemand, "On-Demand"),
    ]
    .into_iter()
    .filter_map(|(yes, remark)| yes.then_some(remark))
    .collect()
}

fn trigger(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Push { branches } => format!("push to {}", branches.join(", ")),
        Trigger::PullRequest {} => "pull request".into(),
        Trigger::Manual {} => "on request".into(),
        Trigger::Schedule { cron } => format!("schedule {cron}"),
    }
}
