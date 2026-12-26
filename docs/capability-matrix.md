# Capability matrix: GitHub Actions and AWS

What each backend can do with the [pipeline IR](../crates/pipeline-ir), checked against the providers' documentation on 25 December 2026. The GitHub column covers standard hosted runners, and is what `pipe compile --target github` does. The AWS column is this project's design. [The AWS guide](aws.md#not-there-yet) lists the parts that are not built yet.

| Level | Meaning | What the compiler does |
|---|---|---|
| **Full** | The backend does it natively | Nothing special |
| **Helper** | Generated steps make it work | Adds them |
| **Limited** | Works, with a difference described here | Prints a warning |
| **No** | Cannot be done | Refuses to compile, and names the job |

## Machines

| IR feature | GitHub | AWS |
|---|---|---|
| Linux `x86_64` | **Full.** `ubuntu-24.04` | **Full** |
| Linux `aarch64` | **Full.** `ubuntu-24.04-arm` | **Full.** Graviton |
| macOS `aarch64` | **Full.** `macos-15`: 3 CPUs, 7 GB memory | **No.** Out of scope |
| `os` or `arch` of `any` | **Full.** Linux `x86_64` | **Full.** Cheapest that fits |
| CPUs and memory | **Limited to** 4 CPUs and 16 GB on Linux for public repositories, 2 and 8 GB for private | **Full.** Up to 96 vCPUs planned, within the account's quota |
| Disk | **Limited to** 14 GB | **Full.** Set per job |
| `capacity` | **Full.** Always on demand, which meets either choice | **Full.** Spot, then On-Demand |
| `environment: container` | **Full** on Linux, **No** on macOS | **Full** on Linux |
| `toolchain_files` | **Helper.** `rustup toolchain install` | **Helper.** The same |

Asking for more than the limit is **No**, not a warning. Labels are pinned to a version, because `-latest` moves.

Providers quote sizes loosely. A "16 GB" machine has less than 16 GiB available, so compare requirements with a table of usable sizes for each runner, not the advertised number. The compiler assumes the smaller, private sizes unless the pipeline's `github` settings say `"public": true`.

## Graph and conditions

| IR feature | GitHub | AWS |
|---|---|---|
| `needs` and output dependencies | **Full** | **Full** |
| Skips spread to dependants | **Full** | **Full** |
| `run_on: failure` | **Full.** Reads the result of every job before it, so an allowed failure does not count | **Full** |
| `run_on: always` | **Full.** Compiles to `!cancelled()`, not `always()` | **Full** |
| `allow_failure` | **Full.** `continue-on-error` | **Full** |
| `when` | **Limited.** String comparison ignores case | **Full** |
| `concurrency` | **Full**, for up to 100 waiting runs, using `queue: max`. Group names ignore case | **Full.** Group names are shared by every project on the platform |

## Running a job

| IR feature | GitHub | AWS |
|---|---|---|
| Shell command | **Full.** Needs an explicit `shell:`, because the default lacks `nounset` | **Full** |
| `exec` command | **Helper.** Quoted into a script | **Full** |
| Parameters, secrets and context in `env` | **Helper.** The job first checks that its secrets are set and its integers are in range | **Full** |
| Leftover processes | **Limited.** Stopped when the job ends, not the action | **Full** |
| A clean environment | **Limited.** Commands also see GitHub's own variables and home folder | **Full** |
| `timeout_seconds` | **Limited.** Whole minutes, at most 6 hours. It applies to each command, with the whole job given 30 minutes more; `always` commands still run after it | **Full.** Up to 7 days planned |
| `cancel_grace_seconds` | **Limited.** Fixed at about 10 seconds: SIGINT, SIGTERM after 7.5, then killed after 2.5 more | **Full** |
| `retry.infrastructure_loss` | **Limited.** No automatic retry; a person re-runs the job | **Full** |
| `retry.command_failure` above 0 | **No.** A retry needs a clean workspace | **Full** |
| `checkpoint` | **Limited.** Ignored: a job that is run again starts from nothing | **Full.** Up to 5 GB, packed |
| `external_effects` | **Full.** Only affects local runs and caching | **Full** |

## Files

| IR feature | GitHub | AWS |
|---|---|---|
| Triggering source | **Full.** `actions/checkout` | **Helper.** Archive from S3 |
| Other Git source at a commit | **Helper.** Fetched by a script, without credentials | **Helper.** Archive from S3 |
| `keep_git: false` | **Helper.** Deletes `.git` after checkout | **Full** |
| Outputs | **Helper.** Packed with `tar`, because uploads drop permissions and skip hidden files | **Full.** Packed the same way |
| `retention_days` | **Limited to** 90 days | **Full** |
| `dependency_caches` | **Limited.** 10 GB for each repository by default, and saved only when the job succeeds. Cargo compiles a project's own code again, as every file is new | **Full.** Up to 2 GB each, packed, and started again after 7 days |
| `result_cache` | **Limited.** Ignored: the job always runs | **Full.** From Phase 8 |

## Starting a run

| IR feature | GitHub | AWS |
|---|---|---|
| `push`, `pull_request` | **Full** | **Not yet.** From Phase 7, except pull requests from forks |
| `manual` with parameters | **Limited.** At most 25; the workflow must be on the default branch | **Full.** `pipe run --aws` |
| `schedule` | **Limited.** Default branch only, every 5 minutes at most, may be late or dropped | **Full.** EventBridge |
| Secrets for fork pull requests | Not provided | Fork runs are refused |

## eCad's pipelines

| Pipeline | GitHub | AWS |
|---|---|---|
| `ecad-ci` | Compiles, with warnings for retries | Refused for `mac-app`; the other jobs can be selected with `--jobs` |
| `ecad-publish-web` | Compiles, with warnings for retries | Can run, once its secrets are given. Only runs of the default branch get them. It has not been tried |
| `ecad-routing-eval`, `ecad-routing-eval-small` | Refused: CPUs, memory, disk and timeout | Can run |

The GitHub column is the compiler's own output, in [`examples/ecad/.github/workflows`](../examples/ecad/.github/workflows). The workflows have not run on GitHub yet. The AWS column is a reading of the matrix.

The first draft of these pipelines asked for 40 GB of disk and 30 seconds to shut down, which GitHub cannot give. They now ask for 12 GiB and 10 seconds. Whether eCad's Linux builds fit in 12 GiB has not been measured.

## Portability boundary

**Portable, and the same everywhere:** the graph, conditions, commands, environment, inputs, outputs, secrets by name, and what success, failure and skipping mean. If a backend cannot do one of these, it refuses.

**May differ, with a warning:** anything that changes only speed, cost or how long something is kept. That covers caches, infrastructure retries, shutdown time, retention and start time.

**Not portable, so kept in `extensions`:** instance types, GitHub permissions and environments, and anything only one backend understands.

GitHub's documentation does not say outright that dependants run after an allowed failure. The compiler does not rely on it: it writes the condition out, accepting either result.

One exception needs care: comparing strings without regard to case can change a result. The compiler warns when a condition compares a branch name or a free text parameter.

Not every **Limited** row prints a warning. Leftover processes, the environment and the timeout differ for every job, so they are only described here.

## Sources

- GitHub: [runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners), [limits](https://docs.github.com/en/actions/reference/limits), [workflow syntax](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax), [expressions](https://docs.github.com/en/actions/reference/workflows-and-actions/expressions), [cancellation](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-cancellation), [events](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows), [upload-artifact](https://github.com/actions/upload-artifact)
- AWS: [Step Functions quotas](https://docs.aws.amazon.com/step-functions/latest/dg/service-quotas.html), [Spot interruption notices](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/spot-instance-termination-notices.html), [EC2 Mac](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-mac-instances.html)
