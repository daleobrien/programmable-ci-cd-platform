# Writing pipelines

[Back to the README](../README.md)

## A first pipeline

A project's pipelines are a small Rust program in its `.pipe/` folder. Add
`.pipe/Cargo.toml`:

```toml
[package]
name = "pipelines"
version = "0.0.0"
edition = "2024"
publish = false

# Not part of any workspace around it.
[workspace]

[dependencies]
pipeline-api = { path = "../../programmable-ci-cd-platform/crates/pipeline-api" }
```

The path is to a clone of this repository. Then `.pipe/src/main.rs`:

```rust
use std::process::ExitCode;

use pipeline_api::*;

fn main() -> ExitCode {
    Pipelines::new().add("site", site).write()
}

fn site(p: &Pipeline) {
    p.on_push(["main"]).on_request();
    p.extension("github", json!({})); // have `pipe compile` make a workflow
    let code = p.source("code");

    let build = p.job("build", Machine::any());
    build.input(&code, "code").working_directory("code");
    build.run("build", "mkdir site && tr a-z A-Z < page.txt > site/index.html");
    let page = build.directory("page", "code/site");

    let token = p.secret("deploy-token", "Lets the job publish");
    let publish = p.job("publish", Machine::any());
    publish.input(&page, "site").external_effects();
    publish.when(branch().equals("main"));
    publish.run("publish", "ls site").env("TOKEN", &token);
}
```

Add `/target` to `.pipe/.gitignore`, and commit `.pipe/Cargo.lock`. Now
`pipe graph` shows:

```text
site  (push to main, on request)
  build    any system, 2 CPUs, 4 GiB
  publish  any system, 2 CPUs, 4 GiB
             after build, taking page
             has a condition
             has external effects
             On-Demand
```

A mistake is reported with the line it is on, along with any others:

```text
error: site: jobs.publish: "../site" is not a relative path without '.' or '..' segments
  --> .pipe/src/main.rs:21:13
```

## Now and later

Rust's own `if`, `for` and functions run while the pipeline is being
described. What is only known in a run, such as the branch or a parameter,
goes through `when` or a command's environment.

The program must describe the same pipelines every time, so it mustn't use the
clock, the network or environment variables. `pipe check` runs it twice and
compares.

## Starting a run

| Method | Starts a run |
| ------ | ------------ |
| `on_push(["main"])` | On a push to one of these branches |
| `on_pull_request()` | On a pull request |
| `on_request()` | When someone asks |
| `on_schedule("0 3 * * *")` | By the clock, in UTC |

`concurrency(Concurrency::group("name"))` keeps runs from overlapping. Add
`.per_branch()` to let different branches overlap, and
`.cancel_in_progress()` for a newer run to stop the one before it.

## Jobs

`p.job(name, machine)` gives a job. The machine is the least it needs:
`Machine::linux(arch)`, `Machine::macos(arch)` or `Machine::any()`, with
`.cpus(n)`, `.memory_gib(n)` and `.disk_gib(n)`. Unless changed that is 2 CPUs,
4 GiB of memory and 12 GiB of disk.

Its commands run in order in one workspace, and the first to fail fails the
job. `run` takes a bash script, which stops at the first error, unset variable
or failed pipe. `exec` runs a program with no shell.

Jobs run at the same time unless one takes another's output or `needs` it. The
order they are written in means nothing.

| Method | What it does | Unless called |
| ------ | ------------ | ------------- |
| `needs(&job)` | Waits for a job without taking anything from it | Waits only for inputs |
| `when(condition)` | Skips the job unless this holds | Always runs |
| `on_failure()`, `always()` | Runs if a job before it failed, or whatever happened | Runs if they all succeeded |
| `allow_failure()` | Lets the run carry on if it fails | The run fails |
| `external_effects()` | Says it changes something outside the run | It doesn't |
| `timeout(minutes(15))` | How long it may take | An hour |
| `cancel_grace(seconds(30))` | How long it has to stop when cancelled | 10 seconds |
| `retry_lost_machine(n)` | Starts again if its machine is lost | Twice, or never with external effects |
| `retry_failure(n)` | Starts again if a command fails | Never |
| `on_demand()`, `spot()` | Which AWS capacity to use | Spot, or On-Demand with external effects |
| `container(image)` | Runs in an image, pinned as `name@sha256:...` | On the machine itself |
| `toolchain_file(path)` | Installs the Rust that a `rust-toolchain.toml` names | None |

## Files

| Method | What it does |
| ------ | ------------ |
| `p.source("code")` | The revision that started the run |
| `p.git_source(name, url, commit)` | Another repository, at one commit |
| `.keep_git()` | Gives jobs a source's `.git` folder too |
| `job.input(&from, "path")` | Puts a source, or another job's output, in the workspace |
| `job.file(name, path)`, `job.directory(name, path)` | Leaves an output for other jobs, kept for 14 days or `.keep_days(n)` |
| `job.cache(name, cache)` | Keeps folders between runs to save time |
| `job.checkpoint(path, every)` | Saves a folder as the job runs, for its next attempt |

A cache says what to keep, and which files start it afresh when they change:

```rust
job.cache(
    "cargo",
    DependencyCache::new()
        .home_path(".cargo/registry")
        .workspace_path("code/target")
        .key_file("code/Cargo.lock"),
);
```

A job's result must be the same without its caches.

On GitHub, a job with `extension("github", json!({ "older_caches": true }))`
starts from its newest cache when its key files have changed, not from nothing.
That suits a slow build that a changed `Cargo.lock` leaves mostly as it was.
Nothing removes what is no longer used, so the cache grows with each change.

Files that a job is given normally count as new, so Cargo and Make build all
that depends on them. With a cache, a file that is the same as when the cache
was kept gets back the time it had then, so only what changed is built again.
That needs every cache of the job to be from the same earlier run. A file that
the job itself changed counts as new the next time.

## Values

Data reaches a command only through its environment, never by building the
script from it:

```rust
let count = p.integer_parameter("count", "How many to make").range(1..=10).default(3);
let token = p.secret("deploy-token", "Lets the job publish");
job.run("make", r#"./make "$COUNT""#)
    .env("COUNT", &count)
    .env("TOKEN", &token)
    .env("COMMIT", Context::Commit);
```

There are also `text_parameter`, which can have `.choices([...])`, and
`boolean_parameter`. Only a secret's name is ever written down.

Conditions compare a parameter, `branch()` or `event()` with `.equals(...)`,
and combine with `.and`, `.or` and `!`. The branch is empty for a pull
request, so a fork's branch called `main` isn't taken for yours.

## Settings for one provider

`extension` holds what only one provider understands, on a pipeline or a job:

```rust
p.extension("github", json!({ "public": true })); // public repositories get larger runners
job.extension("aws", json!({ "instance_types": ["c8g.24xlarge"] }));
```

The [capability matrix](capability-matrix.md) lists what each provider can and
can't do.
