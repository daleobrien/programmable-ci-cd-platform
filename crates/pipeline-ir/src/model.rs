//! What a document holds.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use schemars::JsonSchema;
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::names::{EnvName, Id, RelPath};

/// One pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pipeline {
    #[schemars(extend("const" = crate::IR_VERSION))]
    pub ir_version: String,
    pub name: Id,
    #[serde(deserialize_with = "unique")]
    pub parameters: BTreeMap<Id, Parameter>,
    #[schemars(length(min = 1))]
    pub triggers: Vec<Trigger>,
    #[serde(deserialize_with = "unique")]
    pub sources: BTreeMap<Id, Source>,
    #[serde(deserialize_with = "unique")]
    pub secrets: BTreeMap<Id, Secret>,
    #[serde(deserialize_with = "present")]
    pub concurrency: Option<Concurrency>,
    #[serde(deserialize_with = "unique")]
    #[schemars(extend("minProperties" = 1))]
    pub jobs: BTreeMap<Id, Job>,
    #[serde(deserialize_with = "unique")]
    pub extensions: Extensions,
}

/// Settings only one backend understands, by backend. A backend reads its own
/// entry and must refuse keys in it that it doesn't know.
pub type Extensions = BTreeMap<Id, serde_json::Map<String, serde_json::Value>>;

/// A value given when a run is submitted. With a null default it must be.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Parameter {
    String {
        description: String,
        #[serde(deserialize_with = "present")]
        default: Option<String>,
        /// Null allows any text.
        #[serde(deserialize_with = "present")]
        choices: Option<Vec<String>>,
    },
    Integer {
        description: String,
        #[serde(deserialize_with = "present")]
        default: Option<i64>,
        #[serde(deserialize_with = "present")]
        minimum: Option<i64>,
        #[serde(deserialize_with = "present")]
        maximum: Option<i64>,
    },
    Boolean {
        description: String,
        #[serde(deserialize_with = "present")]
        default: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "on", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    /// To one of these branches, by its exact name.
    Push {
        branches: Vec<String>,
    },
    PullRequest {},
    Manual {},
    Schedule {
        cron: String,
    },
}

/// Files a pipeline starts from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    /// The revision that started the run. For a pull request, that's its
    /// changes merged into the branch it targets.
    Triggering {
        /// Whether jobs get the `.git` folder as well. It has the commit, but
        /// maybe none before it.
        keep_git: bool,
    },
    /// Another repository, at one commit.
    Git {
        url: String,
        commit: String,
        keep_git: bool,
    },
}

/// A secret jobs may ask for. Only its name is here, never its value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub description: String,
}

/// Runs that mustn't overlap. One that has to wait keeps its place, unless
/// `cancel_in_progress` lets a newer run replace it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Concurrency {
    pub group: String,
    /// Whether each branch has the group to itself.
    pub per_branch: bool,
    pub cancel_in_progress: bool,
}

/// The unit that is scheduled, retried and given a machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub description: String,
    pub requires: Requires,
    pub capacity: Capacity,
    pub environment: Environment,
    pub inputs: Vec<Input>,
    /// Jobs to wait for without taking their outputs. Inputs from jobs are
    /// dependencies already.
    pub needs: Vec<Id>,
    /// Which result of its dependencies lets the job run.
    pub run_on: RunOn,
    /// Skips the job, once it could run, if false.
    #[serde(deserialize_with = "present")]
    pub when: Option<Condition>,
    /// Run in order, in one workspace.
    #[schemars(length(min = 1))]
    pub actions: Vec<Action>,
    #[serde(deserialize_with = "unique")]
    pub outputs: BTreeMap<Id, Output>,
    #[schemars(range(min = 1))]
    pub timeout_seconds: u64,
    pub cancel_grace_seconds: u64,
    pub retry: Retry,
    /// Whether the job changes something outside the run, such as a website.
    /// Local runs leave these jobs out unless asked.
    pub external_effects: bool,
    /// Whether the run, and jobs that wait for this one, carry on as if it
    /// had succeeded when it fails.
    pub allow_failure: bool,
    #[serde(deserialize_with = "present")]
    pub checkpoint: Option<Checkpoint>,
    /// Whether an earlier result may be used again. True asserts that the
    /// job depends on nothing it doesn't declare.
    pub result_cache: bool,
    #[serde(deserialize_with = "unique")]
    pub dependency_caches: BTreeMap<Id, DependencyCache>,
    #[serde(deserialize_with = "unique")]
    pub extensions: Extensions,
}

/// The least a machine must have.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    pub os: Os,
    pub arch: Arch,
    #[schemars(range(min = 1))]
    pub cpus: u64,
    #[schemars(range(min = 1))]
    pub memory_bytes: u64,
    #[schemars(range(min = 1))]
    pub disk_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    Macos,
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
    #[serde(rename = "any")]
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Capacity {
    SpotPreferred,
    OnDemand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOn {
    /// Everything before it succeeded.
    Success,
    /// Something before it failed. For a job that's any job it depends on,
    /// directly or not.
    Failure,
    /// Whatever happened before it, unless the run was cancelled.
    Always,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Environment {
    /// The machine itself, with the toolchains these files name.
    Machine { toolchain_files: Vec<RelPath> },
    /// An image, by digest.
    Container { image: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub from: Origin,
    /// Where it goes in the workspace.
    pub path: RelPath,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Source(Id),
    JobOutput(JobOutput),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobOutput {
    pub job: Id,
    pub output: Id,
}

/// Files a job leaves for others. Permissions, symlinks and folders must
/// survive the transfer. The path itself can't be a symlink.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub path: RelPath,
    pub kind: OutputKind,
    #[schemars(range(min = 1))]
    pub retention_days: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    File,
    Directory,
}

/// One command. The first to fail fails its job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: Id,
    pub command: Command,
    /// Null is the workspace itself.
    #[serde(deserialize_with = "present")]
    pub working_directory: Option<RelPath>,
    #[serde(deserialize_with = "unique")]
    pub env: BTreeMap<EnvName, Value>,
    pub run_on: RunOn,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Run by bash with errexit, nounset and pipefail.
    Shell {
        script: String,
    },
    Exec {
        argv: Vec<String>,
    },
}

/// What an environment variable is set to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Value {
    Literal(String),
    Param(Id),
    Secret(Id),
    Context(ContextValue),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextValue {
    RunId,
    JobId,
    Attempt,
    Commit,
    /// Empty for pull requests, tags and anything else that isn't a branch.
    Branch,
}

/// A question answered when the job could run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Equal([Operand; 2]),
    Not(Box<Condition>),
    All(Vec<Condition>),
    Any(Vec<Condition>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Operand {
    Literal(Scalar),
    Param(Id),
    Context(ConditionContext),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Scalar {
    Boolean(bool),
    Integer(i64),
    String(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConditionContext {
    Event,
    /// As [`ContextValue::Branch`]: a pull request from a branch called
    /// `main` doesn't pass for `main`.
    Branch,
}

/// Further attempts allowed, by why the last one ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    /// The machine was lost. 0 is for jobs that aren't safe to repeat.
    pub infrastructure_loss: u64,
    /// A command failed.
    pub command_failure: u64,
    pub backoff_seconds: u64,
}

/// Files saved while a job runs, and put back before its next attempt. The
/// job must cope with a copy taken part way through a write.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub path: RelPath,
    #[schemars(range(min = 1))]
    pub interval_seconds: u64,
}

/// Files that make a job faster, and never change its result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DependencyCache {
    pub paths: Vec<CachePath>,
    pub key_files: Vec<RelPath>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePath {
    pub base: CacheBase,
    pub path: RelPath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheBase {
    Workspace,
    Home,
}

/// Reads an `Option` that must be there, if only as null. Without this serde
/// takes a missing one as `None`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(from: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(from)
}

/// Reads a map, refusing a key given twice. Serde would keep the last.
fn unique<'de, D, K, V>(from: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord + fmt::Display,
    V: Deserialize<'de>,
{
    struct Unique<K, V>(PhantomData<(K, V)>);
    impl<'de, K: Deserialize<'de> + Ord + fmt::Display, V: Deserialize<'de>> Visitor<'de>
        for Unique<K, V>
    {
        type Value = BTreeMap<K, V>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some(key) = map.next_key::<K>()? {
                if out.contains_key(&key) {
                    return Err(A::Error::custom(format!("duplicate key '{key}'")));
                }
                out.insert(key, map.next_value()?);
            }
            Ok(out)
        }
    }
    from.deserialize_map(Unique(PhantomData))
}
