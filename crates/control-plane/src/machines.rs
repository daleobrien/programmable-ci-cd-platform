//! Which EC2 machines are enough for a job.

use pipeline_ir::{Arch, Job, Requires};

const GIB: u64 = 1 << 30;

/// Families by processor, with GiB of memory for each CPU and what a CPU
/// costs beside the others: only the order matters. All are in Melbourne.
const FAMILIES: [(Arch, &str, u64, u64); 8] = [
    (Arch::Aarch64, "c8g", 2, 100),
    (Arch::Aarch64, "m8g", 4, 115),
    (Arch::Aarch64, "r8g", 8, 150),
    (Arch::X86_64, "c7i", 2, 112),
    (Arch::X86_64, "m7i-flex", 4, 120),
    (Arch::X86_64, "m7i", 4, 126),
    (Arch::X86_64, "c5d", 2, 130),
    (Arch::X86_64, "r7i", 8, 166),
];

/// Sizes that every family has.
const SIZES: [(&str, u64); 7] = [
    ("large", 2),
    ("xlarge", 4),
    ("2xlarge", 8),
    ("4xlarge", 16),
    ("12xlarge", 48),
    ("16xlarge", 64),
    ("24xlarge", 96),
];

/// Those that not every family has.
const MISSING: [(&str, &str); 2] = [("m7i-flex", "24xlarge"), ("c5d", "16xlarge")];

/// The most disk that a machine can have, less what the system takes.
const MOST_DISK: u64 = 16_000 * GIB;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    /// As EC2 calls it.
    pub kind: String,
    pub arch: Arch,
    pub cpus: u64,
    price: u64,
}

/// The setting that says which machines a job may have.
pub const ONLY: &str = "instance_types";

/// Every machine that is enough and has as many CPUs as the cheapest, which
/// comes first. Having several to try makes it likelier that AWS has one.
pub fn choose(job: &Job) -> Vec<Machine> {
    let mut extensions = job.extensions.iter();
    let ours = extensions.find(|(id, _)| id.as_str() == "aws");
    let only = ours.and_then(|(_, settings)| settings.get(ONLY));
    let mut all = all(&job.requires);
    if let Some(only) = only {
        let only = only.as_array().map(Vec::as_slice).unwrap_or_default();
        all.retain(|m| only.iter().any(|kind| *kind == *m.kind));
    }
    all.sort_by_key(|m| m.price);
    if let Some(cpus) = all.first().map(|m| m.cpus) {
        all.retain(|m| m.cpus == cpus);
    }
    all
}

/// Every machine that is enough.
fn all(needs: &Requires) -> Vec<Machine> {
    let mut all = Vec::new();
    for (arch, family, gib, price) in FAMILIES {
        for (size, cpus) in SIZES {
            // Some memory is taken before anything runs.
            let memory = cpus * gib * GIB / 100 * 95;
            if (needs.arch == Arch::Any || needs.arch == arch)
                && cpus >= needs.cpus
                && memory >= needs.memory_bytes
                && needs.disk_bytes <= MOST_DISK
                && !MISSING.contains(&(family, size))
            {
                all.push(Machine {
                    kind: format!("{family}.{size}"),
                    arch,
                    cpus,
                    price: price * cpus,
                });
            }
        }
    }
    all
}

/// How many CPUs the job's machine will have, if there is one for it.
pub fn cpus(job: &Job) -> Option<u64> {
    choose(job).first().map(|m| m.cpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipeline_api::{Machine as Needs, Pipelines};
    use serde_json::{Value, json};

    #[track_caller]
    fn assert_chosen(arch: Arch, cpus: u64, gib: u64, only: Value, expect: &[&str]) {
        let pipelines = Pipelines::new().add("test", |p| {
            p.on_request();
            let needs = Needs::linux(arch).cpus(cpus).memory_gib(gib);
            let job = p.job("job", needs);
            job.run("a", "true");
            if !only.is_null() {
                job.extension("aws", json!({ "instance_types": only }));
            }
        });
        let document = pipelines.evaluate().pipelines.remove(0).document.unwrap();
        let mut pipeline = pipeline_ir::parse(&document.to_string()).unwrap();
        let (_, job) = pipeline.jobs.pop_first().unwrap();
        let kinds: Vec<String> = choose(&job).into_iter().map(|m| m.kind).collect();
        assert_eq!(kinds, expect);
    }

    #[test]
    fn the_cheapest_that_is_enough_comes_first() {
        let (arm, any) = (Arch::Aarch64, Value::Null);
        let small = ["c8g.large", "m8g.large", "r8g.large"];
        assert_chosen(arm, 1, 1, any.clone(), &small);
        // An "8 GB" machine doesn't have 8 GiB to give.
        assert_chosen(arm, 4, 8, any.clone(), &["m8g.xlarge", "r8g.xlarge"]);
        // More memory can cost less than more CPUs.
        assert_chosen(arm, 1, 30, any.clone(), &["r8g.xlarge"]);
        let big = ["m7i-flex.4xlarge", "m7i.4xlarge", "r7i.4xlarge"];
        assert_chosen(Arch::X86_64, 9, 32, any.clone(), &big);
        assert_chosen(Arch::Any, 97, 1, any, &[]);
    }

    #[test]
    fn a_job_can_say_which() {
        // eCad's routing eval.
        let one = json!(["c8g.24xlarge"]);
        assert_chosen(Arch::Aarch64, 96, 180, one, &["c8g.24xlarge"]);
        // Not if it isn't enough, or is nothing we know.
        for wrong in [
            json!(["c8g.large"]),
            json!(["t4g.nano"]),
            json!("c8g.24xlarge"),
        ] {
            assert_chosen(Arch::Aarch64, 96, 180, wrong, &[]);
        }
    }
}
