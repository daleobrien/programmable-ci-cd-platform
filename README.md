<h1 align="center">programmable-ci-cd-platform</h1>

<p align="center">CI pipelines written in Rust: checked before they run, then run on your Mac, on GitHub Actions, or on AWS machines made for each job.</p>

<p align="center">
  <a href="#quick-start"><b>Quick start</b></a> &nbsp;·&nbsp;
  <a href="#documents">Documents</a> &nbsp;·&nbsp;
  <a href="#how-far-it-has-got">How far it has got</a> &nbsp;·&nbsp;
  <a href="#how-it-works">How it works</a>
</p>

<p align="center">
  <img src="docs/cover.png" alt="A publish job written in Rust, beside the graph it makes: core-x86 and web both lead to publish" width="100%">
</p>

A pipeline is a small Rust program in a project's `.pipe/` folder. The `pipe`
command builds it, checks what it describes, and turns that into one document
that doesn't depend on any CI provider. The same document can be run on this
machine, written out as a GitHub Actions workflow, or sent to a platform on
AWS that starts an EC2 machine for each job and terminates it afterwards.
Where a provider can't do what a pipeline asks, `pipe` refuses and says why.

Its first user is [eCad](https://github.com/daleobrien/eCad), whose
pipelines are in [`examples/ecad`](examples/ecad/.pipe/src/main.rs).

## Quick start

Needs Git, and Rust from [rustup](https://rustup.rs).

```bash
cargo install --path crates/cli                 # put pipe on your PATH
cd examples/ecad
pipe check                                      # check every pipeline
pipe graph                                      # show which jobs wait for which
pipe compile --target github --check            # are the committed workflows up to date?
pipe run ecad-ci --local --source ecad=<folder> # run it here, on a clone of eCad
```

[Writing pipelines](docs/writing-pipelines.md) starts one for a project of
your own.

## Documents

| Document | What's in it |
| -------- | ------------ |
| [Writing pipelines](docs/writing-pipelines.md) | A first pipeline, then jobs, files, secrets, parameters, conditions and caches |
| [The pipe command](docs/usage.md) | Every command and option, local runs, and where their files go |
| [How it works](docs/how-it-works.md) | From Rust to the IR to a run, what a pipeline means everywhere, and the crates |
| [The AWS platform](docs/aws.md) | What it makes, how a job runs, limits on spending, deploying, and what the first runs showed |
| [Capability matrix](docs/capability-matrix.md) | What GitHub Actions and AWS can each do with a pipeline |
| [Development](docs/development.md) | Building, testing, the schema and the cover |
| [Design reviews](docs/design-reviews.md) | What was learned from similar tools |
| [Phase 0 findings](docs/phase-0-findings.md) | The measurements the design started from |
| [The plan](programmable-ci-cd-platform-plan.md) | The architecture in full, the phases, and what is still open |

## How far it has got

It is version 0.1, and still being built.

| Where | State |
| ----- | ----- |
| This machine | Works, on a Mac |
| GitHub Actions | Compiles eCad's CI and publish pipelines |
| AWS | Has run jobs on real ARM and x86 machines. `pipe run --aws` has run eCad's core tests on both |

On AWS, containers are [not there yet](docs/aws.md#not-there-yet).
[Secrets](docs/aws.md#secrets-for-jobs) have been tested only against a stand-in. [Caches](docs/aws.md#caches) work,
and save an unchanged eCad job about 71 seconds of 203. In the first trial there, a small
job reached its first command 24 to 26 seconds after it was dispatched.

## How it works

`pipe` builds the crate in `.pipe/` and runs it with an empty environment, so
the answer depends on nothing but the code. Out comes the IR: JSON in which
every field is written out and unknown ones are errors, with a digest that
changes only when the pipeline does. Jobs run at the same time unless one
takes another's output or says it needs it. The local runner and AWS share the
rules for which job runs next, and the GitHub compiler writes those rules into
the workflow. [How it works](docs/how-it-works.md) has the details.

## Licence

MIT: see [LICENSE](LICENSE).

---

<p align="center"><sub>Part of <a href="https://daleobrien.github.io/#servers">Servers &amp; Systems</a> &nbsp;·&nbsp; more at <a href="https://daleobrien.github.io">daleobrien.github.io</a></sub></p>
