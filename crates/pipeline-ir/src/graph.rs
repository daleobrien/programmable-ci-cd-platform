//! Which jobs wait for which.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Job, JobOutput, Origin, Pipeline};
use crate::names::Id;

impl Job {
    /// The jobs this one waits for; one may come up more than once.
    pub fn dependencies(&self) -> impl Iterator<Item = &Id> {
        let from_inputs = self.inputs.iter().filter_map(|input| match &input.from {
            Origin::JobOutput(JobOutput { job, .. }) => Some(job),
            Origin::Source(_) => None,
        });
        self.needs.iter().chain(from_inputs)
    }
}

impl Pipeline {
    /// The jobs asked for, and all they wait for. Asking for none is asking
    /// for every one.
    pub fn choose(&self, asked: &[String]) -> Result<BTreeSet<Id>, String> {
        if asked.is_empty() {
            return Ok(self.jobs.keys().cloned().collect());
        }
        let mut next = Vec::new();
        for name in asked {
            let found = self.jobs.keys().find(|id| id.as_str() == name);
            next.push(found.ok_or_else(|| {
                let names: Vec<&str> = self.jobs.keys().map(Id::as_str).collect();
                format!("no job '{name}'; there are: {}", names.join(", "))
            })?);
        }
        let mut chosen = BTreeSet::new();
        while let Some(id) = next.pop() {
            if chosen.insert(id.clone()) {
                next.extend(self.jobs[id].dependencies());
            }
        }
        Ok(chosen)
    }

    /// Every job, each after all it waits for, and otherwise by name. If
    /// that can't be done the error is a cycle, its first job repeated last.
    /// Dependencies on jobs that don't exist are passed over.
    pub fn order(&self) -> Result<Vec<&Id>, Vec<&Id>> {
        let mut waiting: BTreeMap<&Id, BTreeSet<&Id>> = self
            .jobs
            .iter()
            .map(|(id, job)| {
                let known = job.dependencies().filter(|d| self.jobs.contains_key(d));
                (id, known.collect())
            })
            .collect();
        let mut order = Vec::new();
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
            order.extend(ready);
        }
        // What's left waits on itself, or on something that does: walking
        // from any of it comes round.
        let Some(mut at) = waiting.keys().next().copied() else {
            return Ok(order);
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
        path.push(at);
        Err(path.split_off(start))
    }
}
