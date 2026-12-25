# Capability matrix: GitHub Actions and AWS

What each backend can do with the [pipeline IR](../crates/pipeline-ir), checked against the providers' documentation on 25 December 2026. The GitHub column covers standard hosted runners. The AWS column is this project's design: the platform limits are real, but nothing is built yet.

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

Providers quote sizes loosely. A "16 GB" machine has less than 16 GiB available, so compare requirements with a table of usable sizes for each runner, not the advertised number.

## Graph and conditions

| IR feature | GitHub | AWS |
|---|---|---|
| `needs` and output dependencies | **Full** | **Full** |
| Skips spread to dependants | **Full** | **Full** |
| `run_on: failure` | **Full.** `failure()` covers indirect dependencies, as the IR does | **Full** |
| `run_on: always` | **Full.** Compiles to `!cancelled()`, not `always()` | **Full** |
| `allow_failure` | **Full.** `continue-on-error` | **Full** |
| `when` | **Limited.** String comparison ignores case | **Full** |
| `concurrency` | **Limited.** Up to 100 runs wait, using `queue: max`; group names ignore case | **Full** |

## Running a job

| IR feature | GitHub | AWS |
|---|---|---|
| Shell command | **Full.** Needs an explicit `shell:`, because the default lacks `nounset` | **Full** |
| `exec` command | **Helper.** Quoted into a script | **Full** |
| Parameters, secrets and context in `env` | **Full** | **Full** |
| `timeout_seconds` | **Limited.** Whole minutes, at most 6 hours | **Full.** Up to 7 days planned |
| `cancel_grace_seconds` | **Limited.** Fixed at about 10 seconds: SIGINT, SIGTERM after 7.5, then killed after 2.5 more | **Full** |
| `retry.infrastructure_loss` | **Limited.** No automatic retry; a person re-runs the job | **Full** |
| `retry.command_failure` above 0 | **No.** A retry needs a clean workspace | **Full** |
| `checkpoint` | **No** | **Full** |
| `external_effects` | **Full.** Only affects local runs and caching | **Full** |

## Files

| IR feature | GitHub | AWS |
|---|---|---|
| Triggering source | **Full.** `actions/checkout` | **Helper.** Archive from S3 |
| Other Git source at a commit | **Helper.** A second checkout | **Helper.** Archive from S3 |
| `keep_git: false` | **Helper.** Deletes `.git` after checkout | **Full** |
| Outputs | **Helper.** Packed with `tar`, because uploads drop permissions and skip hidden files | **Full.** Packed the same way |
| `retention_days` | **Limited to** 90 days | **Full** |
| `dependency_caches` | **Limited.** 10 GB for each repository by default | **Full** |
| `result_cache` | **Limited.** Ignored: the job always runs | **Full.** From Phase 8 |

## Starting a run

| IR feature | GitHub | AWS |
|---|---|---|
| `push`, `pull_request` | **Full** | **No** until the GitHub App in Phase 7 |
| `manual` with parameters | **Limited.** At most 25; the workflow must be on the default branch | **Full.** `pipe submit` |
| `schedule` | **Limited.** Default branch only, every 5 minutes at most, may be late or dropped | **Full.** EventBridge |
| Secrets for fork pull requests | Not provided | Fork runs are refused |

## eCad's pipelines

| Pipeline | GitHub | AWS |
|---|---|---|
| `ecad-ci` | Compiles, with warnings for retries | Refused for `mac-app`; the other jobs can be selected |
| `ecad-publish-web` | Compiles, with warnings for retries | Can run |
| `ecad-routing-eval` | Refused: CPUs, memory, disk, timeout and checkpoint | Can run |

This is a reading of the matrix, not a compiler's output. The compiler arrives in Phase 3, and this file becomes its test list.

The first draft of these pipelines asked for 40 GB of disk and 30 seconds to shut down, which GitHub cannot give. They now ask for 12 GiB and 10 seconds. Whether eCad's Linux builds fit in 12 GiB has not been measured.

## Portability boundary

**Portable, and the same everywhere:** the graph, conditions, commands, environment, inputs, outputs, secrets by name, and what success, failure and skipping mean. If a backend cannot do one of these, it refuses.

**May differ, with a warning:** anything that changes only speed, cost or how long something is kept. That covers caches, infrastructure retries, shutdown time, retention and start time.

**Not portable, so kept in `extensions`:** instance types, GitHub permissions and environments, and anything only one backend understands.

GitHub's documentation does not say outright that dependants run after an allowed failure. Confirm that in Phase 3.

One exception needs care: comparing strings without regard to case can change a result. The compiler should warn when a condition compares a branch name or a text parameter.

## Sources

- GitHub: [runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners), [limits](https://docs.github.com/en/actions/reference/limits), [workflow syntax](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax), [expressions](https://docs.github.com/en/actions/reference/workflows-and-actions/expressions), [cancellation](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-cancellation), [events](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows), [upload-artifact](https://github.com/actions/upload-artifact)
- AWS: [Step Functions quotas](https://docs.aws.amazon.com/step-functions/latest/dg/service-quotas.html), [Spot interruption notices](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/spot-instance-termination-notices.html), [EC2 Mac](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-mac-instances.html)
