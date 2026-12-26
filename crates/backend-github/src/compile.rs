//! From a pipeline to a workflow.

use std::collections::{BTreeMap, BTreeSet};

use pipeline_ir::{
    Action, CacheBase, Command, DependencyCache, Environment, Id, Input, Job, JobOutput, Origin,
    Output, OutputKind, Parameter, Pipeline, Problem, RelPath, RunOn, Source, Trigger, Value,
    digest,
};

use crate::expression::{context, ignores_case, job_condition, literal, parameter, wrap};
use crate::runner;
use crate::yaml::{Yaml, map};

/// How every file made here starts.
const MARK: &str = "# Made by pipe from the pipeline ";

// Pinned, since a tag can be moved to other code.
const CHECKOUT: Yaml = Yaml::Noted(
    "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
    "v7.0.1",
);
const UPLOAD: Yaml = Yaml::Noted(
    "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
    "v7.0.2",
);
const DOWNLOAD: Yaml = Yaml::Noted(
    "actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333",
    "v8.0.2",
);
const CACHE: Yaml = Yaml::Noted(
    "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9",
    "v6.1.0",
);

/// Unlike GitHub's default, this stops at an unset variable.
const SHELL: &str = "bash --noprofile --norc -euo pipefail {0}";

/// Lets a job prove to others, such as AWS, which repository and branch it is
/// from. It then needs no stored key.
const ID_TOKEN: &str = "id_token";

/// A job's setting for starting from its last caches when their key files have
/// changed, rather than from nothing. What is no longer used stays in them.
const OLDER_CACHES: &str = "older_caches";

const LONGEST_MINUTES: u64 = 6 * 60;
const LONGEST_KEPT_DAYS: u64 = 90;
const MOST_INPUTS: usize = 25;
const LARGEST_FILE: usize = 500 * 1024;
/// For fetching and packing files, which the IR's limit doesn't cover.
const SETUP_MINUTES: u64 = 30;
/// From being asked to stop until being killed.
const GRACE_SECONDS: u64 = 10;

#[derive(Debug)]
pub struct Workflow {
    pub yaml: String,
    /// Differences that don't change a result.
    pub warnings: Vec<String>,
}

/// Whether the pipeline says it is for GitHub, by having settings for it.
pub fn wants(pipeline: &Pipeline) -> bool {
    pipeline.extensions.keys().any(|id| id.as_str() == "github")
}

/// Whether a file was made here, rather than written by someone.
pub fn is_generated(text: &str) -> bool {
    text.starts_with(MARK)
}

/// The workflow for a checked pipeline, or everything GitHub can't do.
pub fn compile(pipeline: &Pipeline) -> Result<Workflow, Vec<Problem>> {
    let mut compiler = Compiler {
        pipeline,
        public: false,
        problems: Vec::new(),
        warnings: BTreeMap::new(),
    };
    compiler.settings();
    let workflow = compiler.workflow();
    let yaml = format!(
        "{MARK}'{}'.\n# To change it, change .pipe and run: pipe compile --target github\n# {}\n\n{}",
        pipeline.name,
        digest(pipeline),
        workflow.document()
    );
    let yaml = yaml.trim_end().to_string() + "\n";
    if yaml.len() > LARGEST_FILE {
        compiler.refuse("jobs", "the workflow is over GitHub's limit of 500 KB");
    }
    if !compiler.problems.is_empty() {
        return Err(compiler.problems);
    }
    let warnings = compiler.warnings.into_iter().map(|(what, jobs)| {
        let jobs: Vec<String> = jobs.into_iter().collect();
        match jobs.is_empty() {
            true => what,
            false => format!("{}: {what}", jobs.join(", ")),
        }
    });
    Ok(Workflow {
        yaml,
        warnings: warnings.collect(),
    })
}

struct Compiler<'a> {
    pipeline: &'a Pipeline,
    public: bool,
    problems: Vec<Problem>,
    /// With the jobs each is about.
    warnings: BTreeMap<String, BTreeSet<String>>,
}

impl Compiler<'_> {
    fn refuse(&mut self, at: &str, message: impl Into<String>) {
        self.problems.push(Problem {
            at: at.into(),
            message: message.into(),
        });
    }

    fn warn(&mut self, job: Option<&Id>, message: &str) {
        let jobs = self.warnings.entry(message.into()).or_default();
        jobs.extend(job.map(Id::to_string));
    }

    /// Reads our own settings, refusing any we don't know.
    fn settings(&mut self) {
        let pipeline = self.pipeline;
        for (backend, settings) in &pipeline.extensions {
            for (key, value) in settings.iter().filter(|_| backend.as_str() == "github") {
                match (key.as_str(), value.as_bool()) {
                    ("public", Some(public)) => self.public = public,
                    ("public", None) => {
                        self.refuse("extensions", "github's 'public' must be true or false");
                    }
                    _ => self.refuse("extensions", format!("github has no setting '{key}'")),
                }
            }
        }
        for (id, job) in &pipeline.jobs {
            for (backend, settings) in &job.extensions {
                for (key, value) in settings.iter().filter(|_| backend.as_str() == "github") {
                    let why = match (key.as_str(), value.is_boolean()) {
                        (ID_TOKEN | OLDER_CACHES, true) => continue,
                        (ID_TOKEN | OLDER_CACHES, false) => {
                            format!("github's '{key}' must be true or false")
                        }
                        _ => format!("github has no setting '{key}' for a job"),
                    };
                    self.refuse(&format!("jobs.{id}"), why);
                }
            }
        }
    }

    fn workflow(&mut self) -> Yaml {
        let p = self.pipeline;
        self.secret_names();
        let mut parts = vec![
            ("name".to_string(), p.name.as_str().into()),
            ("on".into(), self.triggers()),
            ("permissions".into(), map([("contents", "read".into())])),
        ];
        if let Some(c) = &p.concurrency {
            let mut group = literal(&c.group);
            if c.per_branch {
                group += "-";
                group += &wrap("github.ref");
            }
            // Without a queue, a third run would replace the second.
            let rest = match c.cancel_in_progress {
                true => ("cancel-in-progress", Yaml::Yes),
                false => ("queue", "max".into()),
            };
            parts.push(("concurrency".into(), map([("group", group.into()), rest])));
        }
        let shell = map([("shell", SHELL.into())]);
        parts.push(("defaults".into(), map([("run", shell)])));
        let order = p.order().expect("a checked pipeline has no cycle");
        let jobs = order
            .into_iter()
            .map(|id| (id.to_string(), self.job(id, &p.jobs[id])));
        parts.push(("jobs".into(), Yaml::Map(jobs.collect())));
        Yaml::Map(parts)
    }

    fn triggers(&mut self) -> Yaml {
        let p = self.pipeline;
        let mut branches = BTreeSet::new();
        let mut schedules = Vec::new();
        let (mut pull_request, mut manual) = (false, false);
        for trigger in &p.triggers {
            match trigger {
                // Not special in a branch's name, but they are in a pattern.
                Trigger::Push { branches: names } => branches.extend(
                    names
                        .iter()
                        .map(|name| name.replace('+', "\\+").replace('!', "\\!")),
                ),
                Trigger::PullRequest {} => pull_request = true,
                Trigger::Manual {} => manual = true,
                Trigger::Schedule { cron } => {
                    schedules.push(map([("cron", cron.as_str().into())]));
                }
            }
        }
        let mut on = Vec::new();
        if !branches.is_empty() {
            let names = branches.into_iter().map(Yaml::from).collect();
            on.push(("push".to_string(), map([("branches", Yaml::List(names))])));
        }
        if pull_request {
            on.push(("pull_request".into(), map([])));
        }
        if manual {
            on.push(("workflow_dispatch".into(), self.inputs()));
        }
        if on.len() > usize::from(manual) || !schedules.is_empty() {
            for (id, parameter) in &p.parameters {
                let missing = match parameter {
                    Parameter::String { default, .. } => default.is_none(),
                    Parameter::Integer { default, .. } => default.is_none(),
                    Parameter::Boolean { default, .. } => default.is_none(),
                };
                if missing {
                    self.refuse(
                        &format!("parameters.{id}"),
                        "needs a default, since not every run is started by hand",
                    );
                }
            }
        }
        if !schedules.is_empty() {
            self.warn(
                None,
                "GitHub may start scheduled runs late or drop them, and only runs them from the default branch",
            );
            on.push(("schedule".into(), Yaml::List(schedules)));
        }
        Yaml::Map(on)
    }

    fn inputs(&mut self) -> Yaml {
        let parameters = &self.pipeline.parameters;
        if parameters.is_empty() {
            return map([]);
        }
        if parameters.len() > MOST_INPUTS {
            let why = format!("GitHub takes at most {MOST_INPUTS}");
            self.refuse("parameters", why);
        }
        let inputs = parameters.iter().map(|(id, parameter)| {
            let (kind, description, default) = match parameter {
                Parameter::String {
                    description,
                    default,
                    choices,
                } => {
                    let kind = if choices.is_some() {
                        "choice"
                    } else {
                        "string"
                    };
                    (kind, description, default.clone())
                }
                Parameter::Integer {
                    description,
                    default,
                    ..
                } => ("number", description, default.map(|n| n.to_string())),
                Parameter::Boolean {
                    description,
                    default,
                } => ("boolean", description, default.map(|b| b.to_string())),
            };
            let mut input = vec![("type".to_string(), kind.into())];
            if !description.is_empty() {
                input.push(("description".into(), description.as_str().into()));
            }
            if let Parameter::String {
                choices: Some(choices),
                ..
            } = parameter
            {
                let options = choices.iter().map(|c| c.as_str().into()).collect();
                input.push(("options".into(), Yaml::List(options)));
            }
            input.push(match default {
                Some(default) => ("default".into(), default.into()),
                None => ("required".into(), Yaml::Yes),
            });
            (id.to_string(), Yaml::Map(input))
        });
        map([("inputs", Yaml::Map(inputs.collect()))])
    }

    fn secret_names(&mut self) {
        let mut taken: BTreeMap<String, &Id> = BTreeMap::new();
        for id in self.pipeline.secrets.keys() {
            let (at, name) = (format!("secrets.{id}"), secret_name(id));
            if name.starts_with("GITHUB_") {
                self.refuse(&at, "GitHub keeps names that start with GITHUB for itself");
            }
            if let Some(other) = taken.insert(name.clone(), id) {
                self.refuse(&at, format!("would be {name} on GitHub, as '{other}' is"));
            }
        }
    }

    fn job(&mut self, id: &Id, job: &Job) -> Yaml {
        let at = format!("jobs.{id}");
        let mut parts = Vec::new();
        let mut linux = true;
        match runner::choose(&job.requires, self.public) {
            Ok(runner) => {
                linux = runner.is_linux();
                parts.push(("runs-on".to_string(), runner.label.into()));
            }
            Err(lacks) => {
                for why in lacks {
                    self.refuse(&at, why);
                }
            }
        }
        if let Environment::Container { image } = &job.environment {
            if !linux {
                self.refuse(&at, "GitHub runs containers only on Linux");
            }
            self.warn(Some(id), "the image must have bash, git and tar in it");
            parts.push(("container".into(), image.as_str().into()));
        }
        if is_set(job, ID_TOKEN) {
            // These replace the workflow's, so what it has is said again.
            let permissions = [("contents", "read".into()), ("id-token", "write".into())];
            parts.push(("permissions".into(), map(permissions)));
        }
        let (needs, condition) = job_condition(self.pipeline, id);
        if !needs.is_empty() {
            let needs = needs.iter().map(|n| n.as_str().into()).collect();
            parts.push(("needs".into(), Yaml::List(needs)));
        }
        if let Some(condition) = condition {
            parts.push(("if".into(), condition.into()));
        }
        if job.allow_failure {
            parts.push(("continue-on-error".into(), Yaml::Yes));
        }
        let minutes = job.timeout_seconds.div_ceil(60);
        if minutes > LONGEST_MINUTES {
            self.refuse(
                &at,
                format!("may take {minutes} minutes; GitHub stops a job after {LONGEST_MINUTES}"),
            );
        }
        let whole = (minutes.saturating_add(SETUP_MINUTES)).min(LONGEST_MINUTES);
        parts.push(("timeout-minutes".into(), Yaml::Number(whole)));
        self.differences(&at, id, job);

        let mut steps = Vec::new();
        steps.extend(self.checks(job));
        let is_source = |input: &&Input| matches!(input.from, Origin::Source(_));
        let (sources, outputs): (Vec<_>, Vec<_>) = job.inputs.iter().partition(is_source);
        for input in sources.into_iter().chain(outputs) {
            self.input(input, &mut steps);
        }
        if let Environment::Machine { toolchain_files } = &job.environment {
            for file in toolchain_files {
                let mut step = named("Install the toolchain");
                if let Some((folder, _)) = file.as_str().rsplit_once('/') {
                    step.push(("working-directory".into(), folder.into()));
                }
                step.push((
                    "run".into(),
                    "rustup toolchain install --no-self-update".into(),
                ));
                steps.push(Yaml::Map(step));
            }
        }
        for (name, cache) in &job.dependency_caches {
            steps.push(self.cache(&at, id, name, cache));
        }
        for action in &job.actions {
            steps.push(self.action(id, action, minutes));
        }
        for (name, output) in &job.outputs {
            self.output(id, name, output, &mut steps);
        }
        parts.push(("steps".into(), Yaml::List(steps)));
        Yaml::Map(parts)
    }

    /// What GitHub doesn't do, or does another way.
    fn differences(&mut self, at: &str, id: &Id, job: &Job) {
        let p = self.pipeline;
        if job.retry.command_failure > 0 {
            self.refuse(at, "GitHub can't run a failed job again by itself");
        }
        if job.retry.infrastructure_loss > 0 {
            self.warn(
                Some(id),
                "if GitHub loses the machine, someone has to run the job again",
            );
        }
        if job.checkpoint.is_some() {
            self.warn(
                Some(id),
                "GitHub keeps no checkpoint, so a job run again starts from nothing",
            );
        }
        if job.cancel_grace_seconds > GRACE_SECONDS {
            self.warn(
                Some(id),
                "GitHub gives a cancelled command 10 seconds to stop, which is less than asked for",
            );
        }
        if job.result_cache {
            self.warn(
                Some(id),
                "GitHub always runs the job, and never uses an earlier result",
            );
        }
        if job
            .outputs
            .values()
            .any(|o| o.retention_days > LONGEST_KEPT_DAYS)
        {
            self.warn(Some(id), "GitHub keeps outputs for at most 90 days");
        }
        if job.when.as_ref().is_some_and(|c| ignores_case(p, c)) {
            self.warn(
                Some(id),
                "GitHub ignores case when it compares text, so a branch 'MAIN' passes for 'main'",
            );
        }
        let pull_requests = p.triggers.contains(&Trigger::PullRequest {});
        if pull_requests && !secrets(job).is_empty() {
            self.warn(
                Some(id),
                "needs a secret, so it fails for pull requests from forks, which get none",
            );
        }
    }

    /// Fails at once if the run was given something the job can't use, as
    /// GitHub doesn't check these itself.
    fn checks(&self, job: &Job) -> Option<Yaml> {
        let p = self.pipeline;
        let mut env = BTreeMap::new();
        let mut script = String::new();
        for secret in secrets(job) {
            let name = secret_name(secret);
            script += &format!(
                "test -n \"${name}\" || {{ echo \"::error::The secret {name} isn't set\"; exit 1; }}\n"
            );
            env.insert(name.clone(), wrap(&format!("secrets.{name}")));
        }
        for (name, parameter) in parameters(job)
            .into_iter()
            .map(|id| (id, &p.parameters[id]))
        {
            let Parameter::Integer {
                minimum, maximum, ..
            } = parameter
            else {
                continue;
            };
            let variable = format!("PARAM_{}", variable(name));
            let mut test = format!("[[ ${variable} =~ ^(0|-?[1-9][0-9]{{0,15}})$ ]]");
            for (limit, compare) in [(minimum, "-ge"), (maximum, "-le")] {
                if let Some(limit) = limit {
                    test += &format!(" && [[ ${variable} {compare} {limit} ]]");
                }
            }
            script += &format!(
                "{{ {test}; }} || {{ echo \"::error::The parameter {name} can't be ${variable}\"; exit 1; }}\n"
            );
            env.insert(variable, wrap(&self::parameter(p, name)));
        }
        if script.is_empty() {
            return None;
        }
        let mut step = named("Check what the run was given");
        let env = env.into_iter().map(|(k, v)| (k, v.into())).collect();
        step.push(("env".into(), Yaml::Map(env)));
        step.push(("run".into(), script.into()));
        Some(Yaml::Map(step))
    }

    fn input(&self, input: &Input, steps: &mut Vec<Yaml>) {
        let path = input.path.as_str();
        match &input.from {
            Origin::Source(id) => match &self.pipeline.sources[id] {
                Source::Triggering { keep_git } => {
                    steps.push(uses(
                        &format!("Get {id}"),
                        CHECKOUT,
                        [
                            ("path", literal(path).into()),
                            // Commands mustn't find a token they didn't ask for.
                            ("persist-credentials", "false".into()),
                        ],
                    ));
                    if !keep_git {
                        steps.push(run(
                            &format!("Leave out {id}'s Git folder"),
                            [("TO", path)],
                            "rm -rf -- \"$TO/.git\"",
                        ));
                    }
                }
                Source::Git {
                    url,
                    commit,
                    keep_git,
                } => {
                    let mut script = String::from(
                        "git init --quiet -- \"$TO\"
cd -- \"$TO\"
git remote add origin \"$URL\"
git fetch --quiet --depth=1 origin \"$COMMIT\"
git checkout --quiet --detach FETCH_HEAD
",
                    );
                    if !keep_git {
                        script += "rm -rf .git\n";
                    }
                    let env = [("TO", path), ("URL", url), ("COMMIT", commit)];
                    steps.push(run(&format!("Get {id}"), env, &script));
                }
            },
            Origin::JobOutput(JobOutput { job, output }) => {
                let made = &self.pipeline.jobs[job].outputs[output];
                let file = packed(job, output);
                steps.push(uses(
                    &format!("Get {output} from {job}"),
                    DOWNLOAD,
                    [
                        ("name", file.as_str().into()),
                        ("path", wrap("runner.temp").into()),
                    ],
                ));
                let script = match made.kind {
                    OutputKind::Directory => {
                        "from=$(mktemp -d)
tar -C \"$from\" -xpzf \"$RUNNER_TEMP/$PACKED\"
mkdir -p -- \"$TO\"
cp -RPp -- \"$from/$NAME/.\" \"$TO/\"
"
                    }
                    OutputKind::File => {
                        "from=$(mktemp -d)
tar -C \"$from\" -xpzf \"$RUNNER_TEMP/$PACKED\"
mkdir -p -- \"$(dirname -- \"$TO\")\"
mv -f -- \"$from/$NAME\" \"$TO\"
"
                    }
                };
                let env = [
                    ("PACKED", file.as_str()),
                    ("NAME", last(&made.path)),
                    ("TO", path),
                ];
                steps.push(run(&format!("Unpack {output}"), env, script));
            }
        }
    }

    /// Packed first, because GitHub's own archives lose permissions and links.
    fn output(&self, job: &Id, name: &Id, output: &Output, steps: &mut Vec<Yaml>) {
        let (test, kind) = match output.kind {
            OutputKind::File => ("-f", "file"),
            OutputKind::Directory => ("-d", "folder"),
        };
        let script = format!(
            "if [ -L \"$FROM\" ] || [ ! {test} \"$FROM\" ]; then
  echo \"::error::The job left no {kind} $FROM\"
  exit 1
fi
COPYFILE_DISABLE=1 tar -C \"$(dirname -- \"$FROM\")\" -czf \"$RUNNER_TEMP/$PACKED\" -- \"$NAME\"
"
        );
        let file = packed(job, name);
        let env = [
            ("FROM", output.path.as_str()),
            ("NAME", last(&output.path)),
            ("PACKED", &file),
        ];
        steps.push(run(&format!("Pack {name}"), env, &script));
        let days = output.retention_days.min(LONGEST_KEPT_DAYS);
        steps.push(uses(
            &format!("Keep {name}"),
            UPLOAD,
            [
                ("path", format!("{}/{file}", wrap("runner.temp")).into()),
                ("archive", "false".into()),
                ("if-no-files-found", "error".into()),
                ("retention-days", Yaml::Number(days)),
                // For when someone runs the job again.
                ("overwrite", Yaml::Yes),
            ],
        ));
    }

    fn cache(&mut self, at: &str, job: &Id, name: &Id, cache: &DependencyCache) -> Yaml {
        let paths = cache.paths.iter().map(|c| &c.path);
        for path in paths.chain(&cache.key_files) {
            if path
                .as_str()
                .contains(['*', '?', '[', ']', '!', '#', '~', '\n'])
            {
                let why = format!("GitHub would take '{path}' in cache '{name}' for a pattern");
                self.refuse(at, why);
            }
        }
        self.warn(
            Some(job),
            "GitHub keeps 10 GB of caches for a repository, and saves one only when its job succeeds",
        );
        let paths: Vec<String> = cache
            .paths
            .iter()
            .map(|c| match c.base {
                CacheBase::Home => format!("~/{}", c.path),
                CacheBase::Workspace => c.path.to_string(),
            })
            .collect();
        let files: Vec<String> = cache
            .key_files
            .iter()
            .map(|f| format!("'{}'", f.as_str().replace('\'', "''")))
            .collect();
        let any = format!(
            "{}.{job}.{name}-{}-{}-",
            self.pipeline.name,
            wrap("runner.os"),
            wrap("runner.arch"),
        );
        let files = wrap(&format!("hashFiles({})", files.join(", ")));
        let mut with = vec![
            ("path", literal(&paths.join("\n")).into()),
            ("key", format!("{any}{files}").into()),
        ];
        if is_set(&self.pipeline.jobs[job], OLDER_CACHES) {
            // GitHub takes the newest whose key starts with this.
            with.push(("restore-keys", any.into()));
        }
        uses(&format!("Bring back {name}"), CACHE, with)
    }

    fn action(&self, job: &Id, action: &Action, minutes: u64) -> Yaml {
        let mut step = named(action.id.as_str());
        match action.run_on {
            RunOn::Success => {}
            RunOn::Failure => step.push(("if".into(), wrap("failure()").into())),
            RunOn::Always => step.push(("if".into(), wrap("!cancelled()").into())),
        }
        // The step's own limit makes running out of time a failure. The job's
        // counts as a cancellation.
        step.push(("timeout-minutes".into(), Yaml::Number(minutes)));
        if let Some(folder) = &action.working_directory {
            step.push(("working-directory".into(), literal(folder.as_str()).into()));
        }
        if !action.env.is_empty() {
            let env = action.env.iter().map(|(name, value)| {
                let value = match value {
                    Value::Literal(text) => literal(text),
                    Value::Param(id) => wrap(&parameter(self.pipeline, id)),
                    Value::Secret(id) => wrap(&format!("secrets.{}", secret_name(id))),
                    Value::Context(value) => context(*value, job),
                };
                (name.to_string(), value.into())
            });
            step.push(("env".into(), Yaml::Map(env.collect())));
        }
        let script = match &action.command {
            Command::Shell { script } => literal(script),
            Command::Exec { argv } => {
                let words: Vec<String> = argv
                    .iter()
                    .map(|word| format!("'{}'", word.replace('\'', r"'\''")))
                    .collect();
                literal(&format!("exec {}", words.join(" ")))
            }
        };
        step.push(("run".into(), script.into()));
        Yaml::Map(step)
    }
}

/// Whether a job has turned on one of our settings.
fn is_set(job: &Job, setting: &str) -> bool {
    let mut settings = job.extensions.iter();
    settings.any(|(backend, all)| {
        backend.as_str() == "github" && all.get(setting).is_some_and(|v| v.as_bool() == Some(true))
    })
}

fn named(name: &str) -> Vec<(String, Yaml)> {
    vec![("name".into(), name.into())]
}

fn uses<'a>(name: &str, action: Yaml, with: impl IntoIterator<Item = (&'a str, Yaml)>) -> Yaml {
    let mut step = named(name);
    step.push(("uses".into(), action));
    let with = with.into_iter().map(|(k, v)| (k.to_string(), v));
    step.push(("with".into(), Yaml::Map(with.collect())));
    Yaml::Map(step)
}

/// One of our own scripts, given what varies through its environment.
fn run<const N: usize>(name: &str, env: [(&str, &str); N], script: &str) -> Yaml {
    let mut step = named(name);
    let env = env.map(|(k, v)| (k.to_string(), literal(v).into()));
    step.push(("env".into(), Yaml::Map(env.into())));
    step.push(("run".into(), script.into()));
    Yaml::Map(step)
}

/// The name an output is kept under.
fn packed(job: &Id, output: &Id) -> String {
    format!("{job}.{output}.tar.gz")
}

fn last(path: &RelPath) -> &str {
    let path = path.as_str();
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn variable(id: &Id) -> String {
    id.as_str().to_uppercase().replace('-', "_")
}

/// `deploy-token` is DEPLOY_TOKEN in the repository's settings.
fn secret_name(id: &Id) -> String {
    variable(id)
}

fn values(job: &Job) -> impl Iterator<Item = &Value> {
    job.actions.iter().flat_map(|action| action.env.values())
}

fn secrets(job: &Job) -> BTreeSet<&Id> {
    values(job)
        .filter_map(|value| match value {
            Value::Secret(id) => Some(id),
            _ => None,
        })
        .collect()
}

fn parameters(job: &Job) -> BTreeSet<&Id> {
    values(job)
        .filter_map(|value| match value {
            Value::Param(id) => Some(id),
            _ => None,
        })
        .collect()
}
