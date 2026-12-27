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
use pipeline_api::*;

fn main() -> ExitCode {
    Pipelines::new().add("site", site).write()
}

fn site(p: &Pipeline) {
    p.on_push(["main"]).on_request();
    p.extension("github", json!({})); // have `pipe compile` make a workflow
    let code = p.source("code");

    let page = p
        .job("build", Machine::any())
        .checkout(&code)
        .run("build", "mkdir site && tr a-z A-Z < page.txt > site/index.html")
        .directory("page", "site");

    let token = p.secret("deploy-token", "Lets the job publish");
    p.job("publish", Machine::any())
        .external_effects()
        .when(branch().equals("main"))
        .input(&page, "site")
        .run("publish", sh("ls site").env("TOKEN", &token));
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

A job is written as one chain. Its commands run in order in one workspace, and
the first to fail fails the job. `run(name, script)` takes a bash script, which
stops at the first error, unset variable or failed pipe.

A command with settings of its own is an `sh`, or a `program` to run with no
shell:

```rust
job.run("build", "make site")
    .run("sign", sh("./sign site").env("KEY", &key))
    .run("list", program(["ls", "site"]).working_directory("out"))
    .run("tell", sh("./tell-someone").on_failure());
```

What follows `run` in the chain is about the job. So
`.run("tell", "./tell-someone").on_failure()` would run the whole job only after
another had failed.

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
| `rust_project()` | Uses the checkout's `rust-toolchain.toml`, and caches what Cargo makes | Neither |

## Reusing jobs

What several jobs share can be a function, and `apply` makes it part of a chain:

```rust
fn careful(job: Job) -> Job {
    job.timeout(minutes(20)).retry_failure(1)
}

p.job("test", Machine::any()).apply(careful).run("test", "make test");
```

A function that takes the pipeline can give back a whole job, for several
pipelines to use. For several repositories, put such functions in a crate of
their own, and have each `.pipe/Cargo.toml` depend on it.

`copy` makes another job that starts out the same. It can then be altered:

```rust
let x86 = p
    .job("test-x86", Machine::linux(Arch::X86_64))
    .checkout(&code)
    .run("lint", "make lint")
    .run("test", sh("make test").env("LEVEL", "1"));

x86.copy("test-arm")
    .machine(Machine::linux(Arch::Aarch64))
    .without("lint")
    .change("test", |test| test.env("LEVEL", "2"));
```

| Method | What it does |
| ------ | ------------ |
| `job.copy("name")` | Another job, the same as this one is now. Changing either afterwards leaves the other alone |
| `job.machine(machine)` | Uses another machine |
| `job.change("step", \|step\| ...)` | Alters a command, which keeps its place. `.env` can replace a value, and `.script("...")` runs another script with the same settings |
| `job.without("step")` | Leaves a command out |
| `job.output("name")` | An output the job already has, such as one it was copied with |

Other settings, such as `timeout`, replace what was copied. `when`, `needs` and
`input` add to it. A copy can't add a command between two others, or drop a
condition or an input: leave those out of the job that is copied, or use a
function. Copies stay in one pipeline.

## Files

| Method | What it does |
| ------ | ------------ |
| `p.source("code")` | The revision that started the run |
| `p.git_source(name, url, commit)` | Another repository, at one commit |
| `.keep_git()` | Gives jobs a source's `.git` folder too |
| `job.checkout(&source)` | Puts a source in a folder with its name, and starts there |
| `job.input(&from, "path")` | Puts a source, or another job's output, in the workspace |
| `job.file(name, path)`, `job.directory(name, path)` | Leaves an output for other jobs, kept for 14 days or `.keep_days(n)` |
| `job.cache(name, cache)` | Keeps folders between runs to save time |
| `job.checkpoint(path, every)` | Saves a folder as the job runs, for its next attempt |

A job's commands run in its checkout, and every path given to the job starts
there. `../` is beside it, for a second source: `job.input(&corpus, "../corpus")`.
The checkout comes before the job's other paths. Without one, paths start in
the workspace.

A cache says what to keep, and which files start it afresh when they change.
This one is `DependencyCache::cargo()`, which `rust_project()` uses:

```rust
job.cache(
    "cargo",
    DependencyCache::new()
        .home_path(".cargo/registry")
        .path("target")
        .key_file("Cargo.lock")
        .key_file("rust-toolchain.toml"),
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
job.run(
    "make",
    sh(r#"./make "$COUNT""#)
        .env("COUNT", &count)
        .env("TOKEN", &token)
        .env("COMMIT", Context::Commit),
);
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
