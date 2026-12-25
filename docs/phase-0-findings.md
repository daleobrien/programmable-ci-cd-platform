# Phase 0 findings

Measured on 25 December 2026. eCad was tested at commit `5820627`, from a separate clone.

## Baselines

### CI

The last 20 successful runs of eCad's `Build` workflow, on `macos-latest`. Each had one job.

| | Time |
|---|---|
| Median | 4 min 36 s |
| Range | 3 min 54 s to 7 min 5 s |
| Median for "Bundle the app" | 2 min 28 s |

- The app bundle is over half of a typical run, because it is a separate release build with one codegen unit. Splitting it from the tests would give test results in about half the time.
- The `web` job has no baseline. It is in eCad's workflow but had not run on GitHub.

### Routing eval

Five `core` runs saved in eCad's `evals/` folder, all on `c8g.24xlarge` (96 vCPUs) with 64 boards at once. No new AWS runs were made. Times exclude launch, setup and build.

| Run | Routings | Killed at the limit | Time | 90% done after |
|---|---|---|---|---|
| `core` | 208 | 13 | 26 min 17 s | 10 min 19 s |
| `core2` | 208 | 5 | 25 min 0 s | 2 min 40 s |
| `core3` | 208 | 5 | 25 min 0 s | 3 min 0 s |
| `core4` | 260 | 11 | 26 min 16 s | 5 min 44 s |
| `breaks-core` | 260 | 11 | 26 min 16 s | 5 min 44 s |

- **A few stuck boards set the length.** Each run lasts as long as its 25-minute kill limit.
- **Most of the machine is idle.** In `core4`, finished routings used 5.3 CPU-hours. Counting every killed one as busy for its full 25 minutes adds at most 4.6. That is under a quarter of the 42 vCPU-hours available.
- **A smaller machine might cost much less for about the same time.** About 10 CPU-hours would fit a 32-vCPU machine in 25 minutes only if packed perfectly, so expect it to be somewhat slower. This needs a trial run.
- Cost was not recorded in the saved runs. At the $0.55 an hour in eCad's docs, 26 minutes is about $0.24, before setup.

## Linux tests

`ecad-core`, `ecad-api`, `ecad-server` and `ecad-eval`, in `rust:1-trixie` containers with 4 CPUs on an Apple silicon Mac. `ecad-app` was not included.

| | ARM64 | x86-64, translated by Rosetta |
|---|---|---|
| Format | Pass | Pass |
| Clippy, warnings as errors | Pass | Pass |
| Tests | 1,132 passed, 3 ignored | 1,122 passed, **10 failed**, 3 ignored |

**The x86-64 failures are probably Rosetta, not eCad.** All are in `ecad-server`'s `http` tests, with "Interrupted system call". The helper `read_response` in `tests/http.rs` treats an interrupted read as a failure instead of trying again. Repeats support this:

| `http` tests | ARM64 | x86-64 under Rosetta |
|---|---|---|
| In parallel, 5 runs | All passed | 8 to 10 of 15 failed each time |
| One at a time, 3 runs | All passed | All passed |

Rosetta is not real x86-64 hardware, so x86-64 is not confirmed until the tests run on an actual machine.

## Changes eCad needs

1. **`ecad-eval --resume` should drop an incomplete last line.** Confirmed: with the last line of `results.jsonl` cut short, it stops with "EOF while parsing a string". A checkpoint taken during a write can cause this. Resuming with no earlier results works, so a job can always pass `--resume`.
2. **`read_response` should retry when a read is interrupted.** A small fix to the test helper.

## The IR draft

The IR is the Rust crate [`pipeline-ir`](../crates/pipeline-ir): types, parsing, validation, digest and a generated [JSON Schema](../crates/pipeline-ir/pipeline-ir-0.1.schema.json). [Three eCad pipelines](../crates/pipeline-ir/tests/valid) are written in it by hand. They have been validated, not run.

Writing them changed the design:

- **Three pipelines, not one.** GitHub cannot run a 96-vCPU job and AWS cannot run macOS, so one document could not compile for either.
- **Sources can keep `.git`.** The eval reads its corpus's commit from Git.
- **No substitution into scripts.** Values arrive through the environment only.

Known gap: a job cannot say it needs Node or Python. The publish job needs both.

## Still to do in Phase 0

- Run the x86-64 tests on real hardware.
- Get a baseline for the web build.
- Write the GitHub and AWS capability matrix.
- Finish the design reviews listed in the plan.

## Commands

```bash
cargo test
```

```bash
cargo run -p pipeline-ir --example schema
```
