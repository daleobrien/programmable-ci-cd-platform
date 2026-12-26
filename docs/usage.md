# The pipe command

[Back to the README](../README.md)

```bash
cargo install --path crates/cli   # put pipe on your PATH
```

`pipe` uses the nearest folder, here or above, with a `.pipe` crate in it.

| Command | What it does |
| ------- | ------------ |
| `pipe check` | Check every pipeline, and that describing them twice gives the same |
| `pipe graph [PIPELINE]` | Show which jobs wait for which, as text or with `--format mermaid` |
| `pipe compile --target github [PIPELINE]` | Write GitHub Actions workflows |
| `pipe run --local [PIPELINE]` | Run a pipeline's jobs on this machine |
| `pipe run --aws <URL> [PIPELINE]` | Run them on [the AWS platform](aws.md) |
| `pipe cancel <RUN> --aws <URL>` | Stop a run there |
| `pipe ir [PIPELINE]` | Print a pipeline's IR |

These go with any command:

| Option | What it does |
| ------ | ------------ |
| `-C`, `--project <FOLDER>` | Use the project in this folder |
| `--locked` | Fail if `.pipe/Cargo.lock` is missing or out of date |

## Running here

```bash
pipe run ecad-ci --local                       # the whole pipeline
pipe run ecad-ci --local --jobs web            # one job, and those it waits for
pipe run ecad-ci --local --source ecad=../eCad # take a source from another folder
```

| Option | What it does |
| ------ | ------------ |
| `--jobs <JOB,...>` | Only these jobs, and those they wait for |
| `--param <NAME=VALUE>` | Give a parameter a value |
| `--source <NAME=FOLDER>` | Take a source from a folder on this machine |
| `--external-effects` | Also run jobs that change something outside the run |
| `--no-cache` | Start with empty caches. Also works with `--aws` |

Each source is copied when the run starts, with any uncommitted changes
but without what Git ignores, so every job sees the same files whatever is
edited meanwhile. A source must be in a Git repository.

A job that this machine can't run, such as a Linux one on a Mac, is left out,
and so is one with external effects unless asked for:

```text
source code: /Users/me/hello at no commit, with uncommitted changes
publish | left out: has external effects
build   | started
build   | == build
build   | succeeded in 0.0s

build    succeeded in 0.0s
           page: /private/var/tmp/pipe-501/hello-f8a1c7e8/site/jobs/build/outputs/page/site
publish  left out: has external effects

site succeeded, with jobs left out
```

Ctrl-C asks the jobs to stop, and a second one stops them at once. The exit
code is 0 if the run succeeded, 1 if it failed, and 130 if it was cancelled.

### Secrets

These come from the environment, because other users can see a command's
arguments. `deploy-token` is `PIPE_SECRET_DEPLOY_TOKEN`.

### Where the files go

Each pipeline has a folder under `/var/tmp/pipe-<user id>`, or under
`PIPE_STATE` if that is set. It holds the last run's workspaces, logs and
outputs, and the caches for the next. It isn't in your home folder because
Cargo, Git and others look for settings in every folder above their own.

Each job gets a workspace and home folder of its own, so it finds only what it
declares. That is to catch mistakes. It is not a sandbox: a command can still
read the rest of the disk.

## Compiling for GitHub

`pipe compile --target github` writes `.github/workflows/<pipeline>.yml` for
each pipeline with GitHub settings, or for the one named. Commit the files,
because GitHub reads workflows from the repository. `--check` writes nothing,
and fails if they are out of date.

What GitHub can't do is an error, and then nothing is written. What it does
differently is a warning. A workflow that `pipe` didn't make is never replaced.

## Running on AWS

```bash
pipe run <pipeline> --aws <url> --outputs <folder>
```

This uses the credentials of the `aws` command. `--param`, `--source`
and `--jobs` work as they do here. `--priority <high|normal|low>` says which runs
start jobs first [when the platform is full](aws.md#when-the-platform-is-full). [The AWS platform](aws.md#using-it) has the rest.
