# How it works

[Back to the README](../README.md)

```mermaid
flowchart LR
  A[".pipe crate<br/>in Rust"] -->|"pipe builds and runs it"| B["IR<br/>one document per pipeline"]
  B --> C["This machine"]
  B --> D["GitHub Actions<br/>workflow"]
  B --> E["AWS<br/>a machine for each job"]
```

## From Rust to the IR

`pipe` builds the crate in `.pipe/` with Cargo and runs it with an empty
environment. The program calls [`pipeline-api`](../crates/pipeline-api), which
collects mistakes rather than stopping at the first, and writes what it
described to a file.

The result is the IR (intermediate representation), one JSON document for each
pipeline:

- Every field is required, so a new default can't change what an old document
  means.
- Unknown fields are errors, so an older reader never ignores something it
  doesn't understand.
- Nothing is substituted into scripts. Parameters and secrets reach a command
  only through its environment.
- Its digest is the SHA-256 of its canonical form
  ([RFC 8785](https://www.rfc-editor.org/rfc/rfc8785)), so the same pipeline
  always has the same digest.

`pipe` checks the document again when it reads it, and so does the AWS API. No
server ever runs a project's pipeline crate: servers accept only the IR.

## From the IR to a run

**On this machine**, [`executor-local`](../crates/executor-local) copies the
sources, then runs each job in its own workspace as soon as the jobs before it
are done.

**On GitHub**, [`backend-github`](../crates/backend-github) writes a workflow.
Steps are generated for what GitHub doesn't do itself, such as packing outputs
so that file permissions survive.

**On AWS**, a [control plane](../crates/control-plane) of Lambda functions keeps
runs in DynamoDB and gives each job a Step Functions state machine. That starts
an EC2 machine, on Spot if it can, where the [worker](../crates/worker) runs the
job with the same code as a local run. The machine is terminated whatever
happens. [The AWS platform](aws.md) has the details.

## What a pipeline means

These hold wherever it runs. A provider that can't keep to one must refuse, or
warn if only speed, cost or how long something is kept will differ. The
[capability matrix](capability-matrix.md) lists where they do.

| | |
| - | - |
| Files | Jobs share nothing but the inputs and outputs they declare |
| Failure | The first command to fail fails its job, and jobs that need it are skipped |
| Leftovers | Whatever a command leaves running is stopped when it ends |
| Lost machines | The job starts again, up to a limit, unless it has external effects |
| Failed commands | Not tried again unless the job asks |
| Pull requests | The branch name is empty, so a fork's `main` never passes for the real one |
| Guarantee | A job runs at least once, not exactly once |

[The plan](../programmable-ci-cd-platform-plan.md#55-core-execution-semantics)
has the full list.

## The crates

| Crate | What it does |
| ----- | ------------ |
| `pipeline-api` | What a pipeline is written with. Every pipeline crate compiles it, so it stays light |
| `pipeline-ir` | The IR: its types, checks and digest, and the rules for which job runs next |
| `cli` | The `pipe` command |
| `executor-local` | Runs jobs on this machine |
| `backend-github` | Writes GitHub Actions workflows |
| `control-plane` | The AWS functions: takes runs, starts jobs and records how they end |
| `worker` | Runs one job on its AWS machine. It has no AWS credentials |
| `limits` | What the control plane and `infrastructure` must agree on, without the AWS SDKs |
| `links` | Moves files over the links that the control plane gives |
| `infrastructure` | Makes the CloudFormation templates, and deploys them |
