# Design reviews

What five existing systems teach this project, from their documentation on 25 December 2026. Each review ends with what changes here. Nothing was installed or run.

## Dagger

**How it works.** Dagger runs typed functions as a lazily evaluated graph of sandboxed steps. One engine schedules, runs and caches them. CI on GitHub or GitLab is a job that calls the Dagger CLI.

**What matters here**

- **It depends on a warm cache.** Its self-hosting guide says "Do not run engines on a pool of ephemeral machines", because each new one starts empty. This project's model is exactly such a pool. That is a real difference between the two, and a warning: without a shared cache, every job here starts cold.
- **It needs Linux containers.** macOS builds such as eCad's app do not fit inside it.
- **Its Rust SDK is experimental**, and says not to use it for anything mission-critical.
- **Caches are best effort.** A pipeline must give the same result with every cache empty.
- **Compiler caches can be wrong, not just stale.** Cargo and Make rebuild when a source file is newer than its output. If sources arrive with old timestamps next to a cached `target` folder, an old build of changed code can be reused.

**Changes here**

- Unpacked source files get the current time, never the commit's or the archive's. Dependency caches are restored first.
- Test every pipeline with caches empty as well as full.
- Move dependency caches ahead of result caching in Phase 8.

## Earthly

**How it works.** Targets run in containers and pass files on only by saving them as named artefacts. The project is [no longer actively maintained](https://earthly.dev/blog/shutting-down-earthfiles-cloud/).

**What matters here**

- **Files cross between targets only when declared.** The IR has the same rule for jobs.
- **Commands with outside effects are marked.** `RUN --push` commands are never cached, and do not run unless asked for.
- **Running on the host is a separate, uncached mode** (`LOCALLY`), with a warning that results may differ between machines.

**Changes here**

- The IR has a new job field, `external_effects`. Such a job cannot cache its result, and `pipe run --local` leaves it out unless asked. Without this, running eCad's publish pipeline locally would publish the website.
- Local runs on the host never write to a shared cache.

## Bazel

**How it works.** A build is a graph of actions. In the [Remote Execution API](https://github.com/bazelbuild/remote-apis), an action is the digest of its command, its whole input tree and its platform. Results are stored under the action's digest, and files under their own.

**What matters here**

- **Tools are inputs.** A build that uses whatever compiler is installed is not hermetic.
- **The timeout is part of the action's digest.** Otherwise a result from a long timeout would hide that a shorter one is too short.
- **An optional salt** changes every key, so that a poisoned cache can be abandoned at once.
- **Outputs keep the executable bit and symlinks.**
- **Writing into the source tree breaks reuse.** Most eCad jobs do this.

**Changes here**

- The result cache key includes the timeout, the machine image and a salt set by the operator.
- No eCad job qualifies for result caching yet: each uses tools from the machine image and writes into its sources. This supports doing dependency caches first.
- Stay with whole-job caching. Do not adopt the Remote Execution API now, but keep SHA-256 digests and an input tree that could map to it.

## GitHub Actions and GitLab CI

GitHub's limits are in the [capability matrix](capability-matrix.md). These are the differences in meaning.

| Topic | GitHub | GitLab | IR |
|---|---|---|---|
| Automatic job retry | None | 0 to 2, by cause | Any number, by cause |
| Direct dependencies of a job | No limit found | 50 | No limit |
| Allowed failure | Run passes | Pipeline passes and later jobs run | Later jobs run |
| Revision for a pull request | The merge result | Not reviewed | The merge result |
| Waiting runs in a group | Newest replaces the waiting one, unless `queue: max` | Not reviewed | Each keeps its place |

**What matters here**

- **Branch names on pull requests are a trap.** If "branch" meant the source branch, a fork's branch called `main` would pass a check meant for the real one.
- **`always()` runs even after cancellation.** GitHub recommends `!cancelled()` instead.
- **Fork pull requests get no secrets, and cannot write to the main branch's cache.** The trust levels in the plan agree.

**Changes here**

- The IR now defines each of these. `branch` is empty for pull requests, `always` stops at cancellation, `failure` covers indirect dependencies, and a job cannot take outputs from one that is allowed to fail.
- A GitLab backend can offer real infrastructure retries, up to two.

## Step Functions and EC2 Spot

**What matters here**

- **The callback pattern fits.** A task can wait up to a year, and fails if heartbeats stop. Its total timeout applies however many heartbeats arrive.
- **Only this account can return a task token**, and a task that times out gets a new one.
- **Starting an execution twice is safe while it runs.** Afterwards the same name is refused for 90 days. Names are at most 80 characters.
- **Spot notices are best effort**: two minutes, and sometimes nothing. AWS suggests checking every five seconds. A rebalance recommendation can come earlier.
- **An instant EC2 Fleet tries once.** It returns what launched and an error for each option that did not.
- **Chained role sessions last at most an hour.**

**Changes here**

- Execution names are a hash of the run and job IDs. Together the two could pass 80 characters.
- The heartbeat is the authority on whether a worker is alive. The Spot notice only makes recovery faster.
- A rebalance recommendation triggers a checkpoint, not a shutdown.
- The task timeout is the job's timeout plus an allowance for uploads.
- The worker refreshes its credentials well inside the hour. An eval can run for much longer.
- The agent sends a heartbeat every 30 seconds. At AWS's default sustained rate of 300 to 500 calls a second, depending on region, that allows thousands of workers.

## Overall

The design stands. The strongest reason to build it is the one Dagger's own documentation gives: Dagger wants long-lived engines with warm disks, while this project gives each job its own machine, of any size, including macOS through GitHub.

The biggest risk is the other side of that. Cold machines are slow for Rust, and nothing before Phase 8 addresses it. Phase 5 should measure cold builds, and bring dependency caches forward if they dominate.

## Sources

- Dagger: [self-hosting](https://docs.dagger.io/self-hosting), [cache volumes](https://docs.dagger.io/reference/api/cache-volume), [Rust SDK](https://github.com/dagger/dagger/tree/main/sdk/rust)
- Earthly: [Earthfile reference](https://github.com/earthly/earthly/blob/main/docs/earthfile/earthfile.md)
- Bazel: [hermeticity](https://bazel.build/basics/hermeticity), [Remote Execution API](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto)
- GitLab: [YAML reference](https://docs.gitlab.com/ci/yaml/)
- AWS: [callback tasks](https://docs.aws.amazon.com/step-functions/latest/dg/connect-to-resource.html), [StartExecution](https://docs.aws.amazon.com/step-functions/latest/apireference/API_StartExecution.html), [rebalance recommendations](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/rebalance-recommendations.html), [instant fleets](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instant-fleet.html), [IAM roles](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_roles.html)
