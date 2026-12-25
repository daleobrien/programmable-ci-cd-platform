# Programmable, Multi-Provider CI/CD and Ephemeral Compute Platform
## Architecture and implementation plan

**Status:** Proposal  
**Implementation language:** Rust  
**AWS infrastructure:** AWS CDK v2, whose definitions are the only TypeScript  
**Initial execution backend:** AWS EC2 Spot and On-Demand  
**Initial CI provider target:** GitHub Actions  
**Future targets:** GitLab CI and additional CI/execution platforms

---

## 1. Executive summary

Build a programmable CI/CD system in which pipelines are authored using a general-purpose programming language, compiled into a platform-independent intermediate representation (IR), and then either:

1. compiled into native CI configuration for an external provider, such as GitHub Actions; or
2. executed directly by a platform-owned runtime using ephemeral AWS compute.

The system should not be designed as merely a GitHub Actions runner autoscaler. GitHub Actions is one integration and one compilation target. The core product is a portable pipeline compiler and execution platform.

The architecture combines useful ideas from:

- **Dagger:** programmable pipelines, composability, typed operations and developer experience.
- **Earthly** (no longer actively maintained; a design reference, not a dependency): explicit inputs and outputs, reproducibility, build targets and dependency graphs.
- **Bazel:** action graphs, hermetic execution, content-addressable caching, incremental work and remote execution concepts.
- **AWS Step Functions:** durable orchestration, retries, timeouts, state visibility and cleanup.
- **AWS EC2 Spot:** inexpensive, elastic, short-lived compute with On-Demand fallback.

The design deliberately separates the pipeline language, compiler, execution model, scheduler, execution backends and infrastructure.

### Core design principle

> Describe the work once. Compile or execute it through different providers without making the pipeline definition depend on a particular CI vendor.

The platform should preserve portability where practical, while exposing provider-specific capabilities explicitly rather than pretending all providers have identical semantics.

---

## 2. Goals and non-goals

### 2.1 Goals

- Provide an imperative, typed and composable way to define CI/CD pipelines.
- Compile pipeline definitions into a canonical, platform-independent IR.
- Generate native workflow definitions, initially GitHub Actions and later GitLab CI.
- Execute the same IR directly using an AWS-native execution platform.
- Use AWS Step Functions for durable job lifecycle orchestration.
- Provision ephemeral EC2 Spot instances, with configurable On-Demand fallback.
- Support x86-64 and ARM64/Graviton execution.
- Support container-based and machine-based workloads.
- Model job dependencies and execute independent jobs concurrently.
- Capture logs, status, metadata and artefacts.
- Design for retries, interruption, cancellation and idempotent cleanup.
- Establish a foundation for content-addressable caching and remote execution.
- Keep infrastructure-as-code in AWS CDK v2, avoiding Terraform.

### 2.2 Non-goals for the first release

- Replacing Cargo, CMake, Maven, npm, Bazel or other build systems.
- Implementing a complete general-purpose distributed build system immediately.
- Supporting every CI provider at launch.
- Guaranteeing bit-for-bit reproducibility for arbitrary shell commands.
- Running untrusted multi-tenant workloads in shared containers without a stronger isolation boundary.
- Reimplementing all provider-specific features in a lowest-common-denominator abstraction.
- Running macOS jobs on AWS. EC2 Mac needs a dedicated host with a 24-hour minimum and has no Spot; macOS jobs run locally or on GitHub-hosted runners.
- Building a large web UI before the compiler and runtime are proven.

### 2.3 Why build this

Existing tools cover large parts of this plan. The last column is what this project must do better to be worth building:

| Alternative | Already provides | What this project must do better |
|---|---|---|
| Dagger | Programmable, containerised pipelines, local execution and caching. Its Rust SDK is experimental, and it advises against ephemeral engines | Native provider output, whole-machine jobs, macOS through GitHub, placement across Spot and architectures |
| CodeBuild-hosted or third-party GitHub runners on AWS | Ephemeral AWS runners for existing workflows | Portable pipelines that are not tied to GitHub |
| AWS Batch | Queues, job dependencies, Spot and retries | Per-job machine isolation, pipeline semantics, CI-grade logs and artefacts |

The project goes ahead without a comparison trial, so the last column is a set of claims, not findings. The [design reviews](docs/design-reviews.md) support the Dagger row from its documentation. The decision points at the end of R1 and R2 (section 17) test them against eCad, the first real workload (section 20).

### 2.4 Success measures

These are proposed starting targets. Confirm them in Phase 0 and replace them with measured baselines.

| Measure | Proposed target |
|---|---|
| Evaluate, validate and graph the eCad pipeline, with a warm Cargo cache | Under 5 seconds. Measured: 0.1 s unchanged, 0.5 s after an edit, 6.2 s with nothing built |
| Job dispatched to first command running, p95 | Under 120 seconds |
| Worker still running after its job reaches a terminal state | Under 5 minutes, including after control-plane failure |
| Jobs lost or stuck without a terminal state | Zero |
| eCad routing eval: elapsed time | Within 10% of the baseline: about 26 minutes for `core` on `c8g.24xlarge`, not counting setup |
| eCad routing eval: cost | Below the baseline, by using more of the machine or a smaller one ([findings](docs/phase-0-findings.md)) |
| eCad routing eval: manual steps after a Spot interruption | None (today the user reruns with `--resume`) |

eCad's repository is public, so standard GitHub-hosted runners cost it nothing. Lower cost than GitHub is therefore not a target for its ordinary CI jobs.

---

## 3. Product model

The platform has three primary ways to use a pipeline.

### 3.1 Compile for a CI provider

A developer authors a pipeline and compiles it into provider-native configuration.

Examples:

```bash
pipe compile --target github
pipe compile --target gitlab
pipe compile --target github --check   # fail if committed output is stale
```

The GitHub target produces workflow YAML and any required helper files. The GitLab target produces its native pipeline configuration. AWS is not a compile target: it executes the IR directly (section 7.4). Use `pipe plan --target aws` to preview placement.

Generated output must be deterministic and is committed to source control, because GitHub reads workflows from the repository. Each file carries a "generated, do not edit" header with the IR and compiler versions, and CI runs `--check` to catch drift.

### 3.2 Execute directly

A developer or automation system submits a pipeline to the platform:

```bash
pipe submit
pipe submit --jobs routing-eval        # selected jobs and their dependencies
pipe status <run-id>
pipe logs <run-id>
pipe cancel <run-id>
pipe artifacts <run-id>
```

The platform schedules the graph and executes its jobs using the configured backends.

### 3.3 Develop and test locally

The same pipeline should be inspectable and, where possible, executable locally:

```bash
pipe check
pipe graph
pipe plan
pipe run --local
```

Local execution is important for rapid feedback and for testing pipeline logic without provisioning cloud resources.

---

## 4. High-level architecture

```mermaid
flowchart TD
    A["Pipeline source<br/>Rust DSL / future frontends"] --> B["Frontend and semantic analysis"]
    B --> C["Canonical Pipeline IR"]
    C --> D["Validation and optimisation"]
    D --> E["Compiler / target selection"]

    E --> G["GitHub Actions backend"]
    E --> H["GitLab CI backend"]
    E --> I["AWS execution backend"]
    E --> J["Local execution backend"]

    I --> K["Submission API"]
    K --> L["Run and job state<br/>DynamoDB"]
    K --> M["SQS run events"]
    M --> N["Scheduler"]
    N <--> L
    N --> O["Step Functions<br/>one execution per job"]
    O -->|"job finished"| M
    O --> P["Compute provider"]
    P --> Q["EC2 Spot"]
    P --> R["EC2 On-Demand"]
    P --> S["Future execution backends"]

    Q --> T["Job agent / executor"]
    R --> T
    T --> U["Logs, results and artefacts"]
    U --> V["S3 / CloudWatch"]
    U --> L
```

### 4.1 Main logical components

| Component | Responsibility |
|---|---|
| Pipeline language | Express pipeline intent using a programming language |
| Frontend | Parse or evaluate source definitions and construct pipeline IR |
| Semantic analyser | Validate types, references, dependencies and capabilities |
| IR | Canonical representation of the pipeline and execution graph |
| Optimiser | Analyse dependencies, identify parallelism and apply safe transformations |
| Provider compiler | Generate native provider configuration |
| CLI | Validate, inspect, compile, submit and manage runs |
| API | Accept submissions and expose job/run operations |
| Scheduler | Select execution capacity and dispatch eligible jobs |
| Orchestrator | Manage durable lifecycle of runs and jobs |
| Executor/agent | Prepare and execute work on a worker |
| Cache service | Resolve and store reusable action results |
| Artifact service | Store and retrieve inputs, outputs and logs |
| Provider adapters | Implement provider-specific submission and status handling |

---

## 5. Pipeline programming model

### 5.1 Language choice

Start with a Rust-based pipeline authoring API and compiler.

Rust is a good fit for:

- A strongly typed pipeline model.
- A reliable compiler and validation toolchain.
- A small, efficient CLI and worker agent.
- Reusing types between the compiler, scheduler and runtime.
- Efficient processing of large execution graphs.

The first implementation can use a Rust API or embedded DSL. A procedural macro or a dedicated syntax can be considered later.

Avoid designing a complex custom language before the semantics are understood. Start with ordinary Rust functions and typed builders, then introduce syntax sugar only where it materially improves usability.

Rust is the only authoring language planned. If another frontend is ever added, it must compile to the same IR.

#### How a pipeline is evaluated

A pipeline is a small Cargo binary crate, by default in `.pipe/`, that depends on `pipeline-api` and writes IR to a file chosen by the CLI. `pipe` builds and runs it, then reads the IR.

- **One crate defines several pipelines.** Each becomes its own IR document with its own triggers. eCad needs three (section 20), because no single backend can run all its jobs.
- **It is its own workspace.** `.pipe/Cargo.toml` has an empty `[workspace]` table, so it can sit inside a repository such as eCad without joining that project's workspace.
- **Evaluation runs arbitrary code.** It happens on the developer's machine or inside an isolated worker, never in the API or scheduler. The submission API accepts only serialized IR and validates it again.
- **Evaluation must be deterministic.** Commit the lockfile, pass parameters explicitly, and do not read the clock, network or undeclared environment variables. `pipe` runs the crate with an empty environment, and `pipe check` evaluates twice and compares the results. `--locked` refuses a stale lockfile, for use in CI.
- **Rust compile time is a product risk.** Keep `pipeline-api` light on dependencies and measure cold and warm evaluation in Phase 1. The section 2.4 target is met, so the built binary is not cached separately. Cargo's own cache is enough.

### 5.2 Pipeline API

This is a shortened version of eCad's publish pipeline. All three are in [`examples/ecad`](examples/ecad/.pipe/src/main.rs).

```rust
fn publish_web(p: &Pipeline) {
    p.on_request();
    let ecad = p.source("ecad");
    let token = p.secret("cloudflare-api-token", "Workers Scripts: Edit");

    let core = core_tests(p, &ecad, "core-x86", Arch::X86_64); // shared between pipelines
    let page = web_page(p, &ecad);

    let publish = p.job("publish", Machine::linux(Arch::Any).cpus(2).memory_gib(4));
    publish.external_effects().when(branch().equals("main"));
    publish.input(&ecad, "ecad").input(&page, "ecad/build/web"); // an output: also a dependency
    publish.needs(&core); // ordering only
    publish.working_directory("ecad");
    publish.run("fingerprint", "python3 web/fingerprint.py build/web build/site");
    publish
        .run("deploy", "npx --yes wrangler@4 deploy --config web/wrangler.jsonc")
        .env("CLOUDFLARE_API_TOKEN", &token);
}
```

Dependencies come from typed output handles, or from `needs` when there is ordering without data. Source order never implies a dependency, and independent jobs run in parallel without being declared parallel.

- **Declaring something returns a handle.** Shared functions pass handles around, and using one in another pipeline is an error.
- **The compiler catches some mistakes.** Using a secret in a condition, or comparing a number with text, does not compile.
- **Other mistakes are collected.** `pipe` reports them all at once, each with its line.
- **`external_effects` makes a job cautious.** It uses On-Demand capacity and is not repeated after losing its machine, unless the job says otherwise.

### 5.3 Core language concepts

The first version should support:

- Pipelines and jobs.
- Steps/actions within jobs.
- Explicit job dependencies.
- Parallel branches.
- Conditional execution.
- Parameters and environment variables.
- Secrets references.
- Resource requirements.
- Execution platform constraints.
- Inputs and outputs.
- Artefacts.
- Timeouts.
- Retry policies.
- Caching declarations.
- Triggers and provider-specific extensions.

Later features may include:

- Reusable pipeline modules.
- Functions returning typed job outputs.
- Matrices and dynamic job generation.
- Fan-out/fan-in.
- Manual approval gates.
- Deployment environments.
- Scheduled triggers.
- Workflow templates and organisation-wide policy.

### 5.4 Imperative authoring, declarative execution

The authoring experience can be imperative, but the compiled representation should be a declarative graph.

This distinction is essential.

The compiler should resolve loops, function calls, conditions that can be evaluated at compile time, and dynamic declarations into a graph with explicit nodes and edges. Runtime conditions remain explicit IR expressions.

The scheduler should not need to execute arbitrary pipeline-language code to understand job dependencies.

Rust's own `if` and `for` run at evaluation time. Runtime conditions use a small typed expression set, such as `when(branch().equals("main"))`, limited to parameters, the branch and the event. Upstream status is covered by `on_failure` and `always`. Pointing users to the right one is a job for the API and its diagnostics.

### 5.5 Core execution semantics

These rules define what a pipeline means on every backend. A backend that cannot honour one must report it through the capability model.

| Topic | Rule |
|---|---|
| Workspace | Actions in a job run in order and share one workspace. Jobs share nothing except declared inputs and outputs. |
| Surroundings | A job has its own home and temporary folders, and sees only the environment variables it declares and a few basic ones, such as `PATH`. |
| Leftover processes | Anything an action leaves running is stopped when that action ends. |
| Timeout | It covers all of a job's actions. When it runs out, nothing more in the job runs, `always` included. |
| Failure | The first failing action fails the job. Later actions are skipped unless marked `always`. |
| Dependants | A job runs only if all its dependencies succeed. Otherwise it is skipped, and the skip propagates. |
| Failure handling | A `failure` job runs if anything it depends on failed, directly or not. An `always` job runs whatever happened, unless the run was cancelled. |
| Allowed failure | A job marked `allow_failure` counts as successful to the run and its dependants, so none may take its outputs. |
| Run result | A run fails if any other job fails. |
| Outside effects | A job marked `external_effects` is never cached, and is left out of local runs unless asked for. |
| Pull requests | The source is the merge result. The branch name is empty, so a fork's branch called `main` never passes for the real one. |
| Overlapping runs | A waiting run keeps its place, unless the pipeline lets newer runs cancel older ones. |
| Execution guarantee | Jobs run at least once, not exactly once. |
| Command failure | Not retried unless the job declares a retry policy. |
| Infrastructure loss | Retried by default within a limit. Jobs with external effects are not, unless they ask. |
| Cancellation | Running actions receive a termination signal, then are killed after a grace period. Cancelled is distinct from failed. |

---

## 6. Canonical intermediate representation

The IR is the most important long-term architectural asset. It must not be tied to GitHub Actions, Step Functions or EC2.

### 6.1 Proposed IR entities

| Entity | Description |
|---|---|
| Pipeline | Named workflow, parameters, triggers and graph |
| Job | Independently schedulable unit of work |
| Action | Operation or command executed within a job |
| Dependency | Ordering relationship between jobs/actions |
| Input | Declared data required by an action |
| Output | Declared data produced by an action |
| Artifact | Durable or transferable output |
| ResourceRequirements | CPU, memory, architecture, OS, accelerator |
| ExecutionEnvironment | Container, VM image or other environment |
| PlatformConstraint | Requirements or preferences for execution |
| RetryPolicy | Retryable failures, count and backoff |
| Condition | Runtime expression controlling execution |
| SecretReference | Logical reference to a secret, not secret material |
| CacheDeclaration | Cache key inputs and cacheable outputs |
| Trigger | Event or schedule that starts a pipeline |

### 6.2 Separate action intent from execution placement

An action describes what must happen:

```text
Action:
  command: cargo build --release
  architecture: aarch64
  toolchain: rust-toolchain.toml
  inputs: source tree
  outputs: release binary
```

Execution placement describes where and how it happens:

```text
Execution requirements:
  operating_system: linux
  architecture: arm64
  cpu: 8
  memory: 16 GiB
  capacity: spot-preferred
  isolation: dedicated-ephemeral-machine
```

The scheduler or backend maps these requirements to actual capacity.

Distinguish:

- **Requirements:** Must be satisfied.
- **Preferences:** Optimisation hints, such as Spot preferred over On-Demand.
- **Provider constraints:** Capabilities that only exist on a particular backend.

Use one canonical name per concept in the IR: `aarch64` and `x86_64` for architecture, and integer bytes for memory. Backends translate to provider spellings such as `arm64`.

### 6.3 IR validation

Before execution or code generation, validate:

- Unique IDs and names.
- Valid dependency references.
- No dependency cycles.
- Valid input/output references.
- Type compatibility.
- Valid resource requests.
- Supported platform capabilities.
- Secret references without embedding secret values.
- Retry and timeout constraints.
- Artifact path and ownership rules.
- Whether requested semantics can be represented by a selected target.

Validation should report actionable source locations where possible.

### 6.4 IR versioning

Version the IR from the beginning.

Generated provider files, cached action metadata and persisted runs may outlive a compiler release. Define compatibility and migration rules rather than assuming all components always run the same version.

The draft is in `crates/pipeline-ir`. Its Rust types are the source of truth, and the JSON Schema beside them is generated for other tools. Its tests cover eCad's three pipelines and a set of broken documents.

Rules:

- **Format.** RFC 8785 canonical JSON with a `major.minor` version. The digest is the SHA-256 of that form. Numbers are integers, because fractions print differently between languages.
- **No defaults.** Every field is required, so a changed default can never alter what a stored document means. The authoring API supplies defaults.
- **Unknown fields are errors**, so an older component never silently ignores new semantics. A new field therefore needs a new minor version. The compiler writes the lowest version that can express a pipeline.
- **Support.** A component reads every minor version of its major up to its own, and the previous major. Version 0.x is a draft with no such promise.
- **Pinned runs.** A run keeps the IR it was submitted with.
- **Stable names.** Job IDs come from the author, not position, so unrelated edits do not change them.
- **No substitution into scripts.** Parameters, secrets and run context reach a command only through its environment. This removes the script-injection risk of templated CI files.
- **Nothing incidental.** Source locations and the compiler version go in a separate file, so moving a line does not change the digest.

---

## 7. Compiler and provider backends

### 7.1 Compiler architecture

```text
Source frontend
    |
    v
Typed pipeline model
    |
    v
Canonical IR
    |
    v
Validation
    |
    v
Optimisation
    |
    +---- GitHub Actions compiler
    |
    +---- GitLab CI compiler
    |
    +---- AWS execution-plan compiler
    |
    +---- Local executor
```

Each backend should implement a defined compiler interface and declare its supported capabilities.

### 7.2 GitHub Actions backend

Generate:

- Workflow YAML.
- Job definitions.
- `needs` dependencies.
- Runner labels or `runs-on` expressions.
- Steps and shell commands.
- Environment variables.
- Artifact upload/download steps.
- Cache configuration where semantics match.
- Timeouts and supported retry wrappers.
- Required helper actions or scripts.

For jobs targeting the platform's own AWS runner fleet, generate labels that route jobs to the appropriate runner class.

For example:

```yaml
jobs:
  build:
    runs-on: [self-hosted, ephemeral-aws, rust, arm64]
    steps:
      - uses: actions/checkout@v7   # generated output pins a full commit SHA
      - run: cargo build --release
```

The GitHub backend must account for provider-specific details such as workflow permissions, event triggers, secrets, concurrency, environments and cancellation.

Do not claim full portability for features that cannot be represented faithfully.

### 7.3 GitLab CI backend

Generate:

- Stages or DAG-style `needs`.
- Runner tags.
- Scripts.
- Cache and artefact declarations.
- Variables.
- Rules and supported trigger mappings.

Model differences explicitly. For example, GitLab's stages and DAG scheduling do not map exactly to every GitHub Actions workflow construct.

### 7.4 AWS backend

The AWS backend should execute the IR directly rather than generate a GitHub workflow and then attempt to run it.

It maps graph nodes to platform jobs, schedules eligible jobs, and uses the execution runtime described below.

Source delivery is part of this contract. For a clean, pushed revision the control plane fetches the commit through the GitHub App and stores a source archive in S3. For local changes, `pipe submit` uploads an archive that honours `.gitignore`, and records the run as built from a dirty tree. Workers receive only the archive, never repository credentials. Unpacked files get the current time: with older times, Cargo could take a cached build of earlier code as up to date. An archive has no `.git` folder, so commands get the commit through the run context; a source can set `keep_git` when a tool must read Git data, as eCad's eval does for its corpus.

### 7.5 Capability model

The first [capability matrix](docs/capability-matrix.md) covers GitHub and AWS, and sets the portability boundary. In short: a backend must refuse anything that would change a result, and may only warn about differences in speed, cost or retention.

Each backend should publish a capability description.

Example capabilities:

```text
BackendCapabilities:
  operating_systems: [linux]
  architectures: [x86_64, arm64]
  containers: true
  machine_isolation: true
  native_job_dependencies: true
  secrets: true
  cancellation: true
  artifact_transfer: true
  conditional_jobs: true
  manual_approval: false
```

The compiler should distinguish:

1. Fully supported semantics.
2. Supported through generated helper code.
3. Supported with limitations.
4. Unsupported features.

Fail compilation for unsupported required semantics rather than silently generating a workflow that behaves differently.

---

## 8. Execution engine and AWS architecture

### 8.1 AWS services

| Concern | Initial technology |
|---|---|
| Infrastructure as code | AWS CDK v2, TypeScript |
| API | API Gateway + Lambda |
| Run events | SQS with a dead-letter queue |
| Job/run metadata | DynamoDB |
| Durable orchestration | Step Functions Standard Workflows |
| Compute | EC2 Spot and On-Demand |
| Machine configuration | EC2 Launch Templates |
| Container images | ECR |
| IR, source, artefacts and cache objects | S3 |
| Secrets | AWS Secrets Manager |
| Logs and metrics | CloudWatch |
| Notifications | EventBridge and/or SQS |

Use CDK constructs to define reusable components. Keep infrastructure deployment code separate from the Rust compiler and runtime.

### 8.2 Submission flow

1. The CLI, or an isolated evaluation job, evaluates the pipeline to IR.
2. The client uploads the IR and source archive to S3 and calls the API with an idempotency key.
3. The API authenticates the caller and validates the IR. It never evaluates pipeline source.
4. The API creates run and job records in DynamoDB and sends a `run-changed` event to SQS.
5. The scheduler loads the run, finds jobs whose dependencies are satisfied, and applies concurrency limits and priority.
6. For each admitted job it conditionally moves the record from `pending` to `dispatched`, then starts one Step Functions execution, named with a hash of the run and job IDs because names are limited to 80 characters.
7. The execution provisions a worker, waits for the result, and handles retries and cleanup.
8. The execution writes the job's terminal state and sends another `run-changed` event.
9. The scheduler repeats from step 5 until every job is terminal, then records the run result.

A crash between the state change and the Step Functions call in step 6 is recovered by redelivery: the scheduler also starts `dispatched` jobs that have no execution, and the deterministic name prevents duplicates. If the name has already been used, treat the job as dispatched.

**State ownership.** DynamoDB is the source of truth for runs and jobs. SQS messages are only wake-up signals, so losing, duplicating or reordering them cannot corrupt a run. The periodic reconciler re-sends the event for any active run that has not progressed, so a lost message delays a run rather than stalling it. Queue priority lives in DynamoDB because SQS has no message priorities.

### 8.3 Step Functions responsibilities

Use Step Functions Standard Workflows for durable orchestration, long-running jobs and visible execution history.

A representative job lifecycle:

```mermaid
stateDiagram-v2
    [*] --> ResolveInputs
    ResolveInputs --> CheckCache
    ResolveInputs --> RecordResult: Input error
    CheckCache --> RecordResult: Hit
    CheckCache --> LaunchWorker: Miss or not cacheable
    LaunchWorker --> LaunchWorker: No capacity, try next option
    LaunchWorker --> RecordResult: Options exhausted
    LaunchWorker --> WaitForRegistration
    WaitForRegistration --> Execute
    WaitForRegistration --> TerminateWorker: Registration timeout
    Execute --> TerminateWorker: Finished, timed out, interrupted, cancelled or lost
    TerminateWorker --> Decide
    Decide --> LaunchWorker: Retry allowed
    Decide --> RecordResult: Final outcome
    RecordResult --> [*]
```

Every attempt passes through `TerminateWorker` before a retry or a final result, so no path leaves a worker behind. `CheckCache` always misses until Phase 8. The worker uploads outputs before reporting completion.

Design rules:

- **One retry owner.** The job's execution owns every attempt. The scheduler and the agent never retry a job.
- **Waiting.** Do not keep a Lambda invocation alive while a build runs. `Execute` uses a callback task token with a heartbeat timeout. Heartbeats do not extend the task's total timeout, so set that to the job's timeout plus an allowance for uploads.
- **Tokens stay in the control plane.** The worker reports to the platform API, which looks up the token and calls Step Functions. Job code can therefore never obtain it.
- **Cancellation.** Record the request in DynamoDB, then fail the callback with a `Cancelled` error so that the normal cleanup path runs. Do not use `StopExecution`, which skips the remaining states.
- **Payloads.** State data is limited to 256 KiB. Pass S3 references, not IR, logs or results.
- **History.** An execution fails at 25,000 history events. One execution per job with bounded retries stays far below this; heartbeats must not add states.

### 8.4 Job orchestration versus pipeline scheduling

Keep these responsibilities distinct:

- **Pipeline scheduler:** Determines which graph nodes are ready and eligible to run.
- **Job orchestrator:** Manages the lifecycle of one dispatched job or a well-defined execution unit.
- **Compute provider:** Provisions and terminates the worker when the job orchestrator asks.
- **Worker agent:** Executes the assigned actions and reports progress/results.

Avoid creating a separate Step Functions execution for every tiny shell command. A job should normally be the independently scheduled and retried unit. Multiple sequential steps can run inside one worker job.

The queue-driven scheduler handles fan-out by admitting jobs only up to its concurrency limits, so a large graph does not create a matching burst of executions or instances.

---

## 9. Ephemeral compute and worker design

### 9.1 Initial execution model

Start with one isolated EC2 instance per job.

This is easy to reason about and provides a stronger isolation boundary than running arbitrary jobs in shared containers.

Use:

- Prebuilt AMIs.
- EC2 Launch Templates.
- Spot capacity with multiple instance types and Availability Zones.
- On-Demand fallback according to job policy.
- A small worker agent.
- Instance termination after completion or timeout.

Request capacity with EC2 Fleet in `instant` mode, which tries several instance types and Availability Zones in one synchronous call. Request Spot and On-Demand vCPU quota increases during Phase 4, since new accounts often start low.

Termination has three independent layers: the job's state machine, a maximum-lifetime timer on the instance with shutdown behaviour set to `terminate`, and the periodic reconciler.

### 9.2 Worker agent

Implement a small Rust agent installed in the AMI.

Responsibilities:

- Obtain its assigned job securely.
- Report registration and health.
- Download declared inputs.
- Prepare the execution environment.
- Execute actions.
- Stream logs.
- Upload declared outputs and artefacts.
- Report exit status and structured results.
- Respond to cancellation.
- Handle shutdown and interruption notifications.
- Avoid retaining secrets or job data after completion.

The worker agent should be independent of the pipeline compiler.

#### Worker identity and credentials

Job code may gain root on its machine, for example through Docker. Assume it can read anything the agent can, and limit what that is worth:

1. The instance launches without an instance profile.
2. Before any job code runs, the agent sends its signed EC2 instance identity document to the API. The API checks it against the instance ID recorded at launch and returns a token for that one attempt. The exchange works once.
3. The token allows only this attempt's calls: heartbeat, logs, input download, output upload and result.
4. The API issues short-lived STS credentials restricted by session policy to the attempt's S3 prefix and log stream, and refreshes them on request. Sessions made this way last at most an hour. This avoids creating an IAM role per job.
5. Declared secrets are fetched just before the action that needs them, passed by environment or file, and masked in logs. Masking is best effort, not a security control.
6. The token is revoked when the attempt ends.

### 9.3 Runner profiles

Provide configurable machine profiles rather than hardcoding one instance type.

Examples:

| Profile | Architecture | Typical workload |
|---|---|---|
| General | x86-64 | General builds and tests |
| Rust ARM | Graviton ARM64 | Native ARM builds |
| Heavy | x86-64 or ARM64 | High-memory compilation |
| Compute | Graviton ARM64, up to 96 vCPUs | Long parallel runs, such as eCad's routing eval |
| Docker | x86-64 or ARM64 | Container builds |
| Custom | Configurable | Specialised toolchains |

The scheduler should choose among compatible instance types using resource requirements, current capacity, cost and policy.

### 9.4 Spot interruption

Spot is interruptible capacity, not guaranteed capacity.

Implement:

- Spot interruption notice monitoring.
- Worker shutdown notification.
- Best-effort log and result upload.
- State transition to interrupted.
- Cleanup of the worker.
- Retry on alternate Spot capacity or On-Demand according to policy.
- Idempotent handling of duplicate events.

AWS normally gives two minutes' notice, and sometimes none, so correctness must rest on the heartbeat timeout rather than the notice. A rebalance recommendation can arrive earlier: use it to take a checkpoint, not to stop.

Do not assume an interrupted job can resume exactly where it stopped. Initially, retry the job from its declared inputs, unless it sets `retry_lost_machine(0)`, as `external_effects` does by default. Jobs that must not be interrupted should also require On-Demand capacity.

A job that can resume its own work may opt in to checkpointing. It declares a checkpoint path, which the agent uploads at an interval and on an interruption notice. The next attempt restores that path before the job starts, and the job continues from it. The platform moves the files; the job must be able to read a checkpoint that is slightly out of date, or that was copied part way through a write. eCad's routing eval justifies this: runs can last hours, results are written one line per board, and `ecad-eval run --resume` already exists.

### 9.5 AMI creation

Use EC2 Image Builder or Packer to produce versioned AMIs.

Preinstall common toolchains and the worker agent. Keep job-specific dependencies in declared containers or environments where practical.

AMI provenance and version should be recorded in job metadata to support reproducibility and debugging.

---

## 10. GitHub Actions integration

GitHub integration has two distinct roles.

### 10.1 GitHub Actions as a generated target

The compiler emits native GitHub workflow files. GitHub manages the workflow and schedules jobs on its own runners or on the platform's self-hosted runner fleet.

### 10.2 GitHub Actions as a client of the AWS platform

A generated workflow or reusable action can submit a pipeline/job to the platform API and wait for its completion.

This allows GitHub Actions to delegate expensive or specialised work to AWS without requiring every job to be represented as a GitHub runner job.

### 10.3 Ephemeral self-hosted runner integration

For jobs that need to appear as normal GitHub Actions jobs, there are two ways to learn about demand:

- **Runner scale set client:** GitHub's standalone Go client (`actions/scaleset`, public preview since February 2026) polls for jobs and needs no webhook endpoint. It needs a long-running process and adds Go to the stack.
- **`workflow_job` webhooks:** Fits the serverless design, but depends on timely delivery and needs a reconciler for missed events.

Choose at the start of Phase 7, based on the client's maturity at that point. The webhook flow is:

1. Receive and validate GitHub `workflow_job` webhooks.
2. Identify queued jobs and their labels.
3. Deduplicate webhook delivery.
4. Request a GitHub ephemeral/JIT runner configuration using a GitHub App.
5. Launch a matching EC2 worker.
6. Register the runner and accept one job.
7. Observe completion or failure.
8. Terminate the instance and clean up registration.
9. Periodically list queued jobs through the GitHub API to recover missed webhooks.

GitHub may assign a runner to any queued job with matching labels, not necessarily the one that triggered the launch. Track runner capacity per label set, not a fixed job-to-instance pairing.

**Pricing risk:** GitHub announced a $0.002 per minute charge for self-hosted runner use in December 2025, then postponed it without a new date. Check the current position before Phase 7 and include it in cost comparisons. Direct execution (section 3.2) avoids it.

Use GitHub's documented ephemeral runner approach. Never treat a normal long-lived registration token as a durable credential.

### 10.4 Security

- Validate webhook signatures.
- Use a GitHub App with minimum required permissions.
- Store private keys in Secrets Manager.
- Use short-lived credentials where supported.
- Do not place GitHub credentials in AMIs or logs.
- Give GitHub runner workers no AWS credentials by default. They cannot use the agent token flow in section 9.2, so jobs that need AWS should use GitHub's OIDC federation.
- Avoid sharing a writable workspace between unrelated jobs.
- Do not run pull requests from forks on this fleet until the trust levels in section 12 are enforced.

---

## 11. Caching, reproducibility and remote execution

This is where Bazel and Earthly provide especially important lessons.

Do not attempt to implement a complete Bazel replacement in the first release. Design the IR so that correct caching and remote execution can be introduced incrementally.

### 11.1 Explicit inputs and outputs

Every cacheable action should declare:

- Source inputs.
- Toolchain and environment identity.
- Command and arguments.
- Relevant environment variables.
- Dependency inputs.
- Output paths.

Undeclared dependencies make cache correctness unreliable.

**Granularity.** Actions in a job share a mutable workspace, so an earlier step can affect a later one without declaring it. The first cache therefore works on whole jobs: the key covers the job's full action list, and a hit skips the worker entirely. Caching individual actions waits until actions can run in isolated workspaces with enforced inputs.

Dependency caches, such as the Cargo registry and `target/`, are a separate and simpler feature. They speed up a job but never replace its result, and a job must give the same result without them. They will help eCad first: none of its jobs is hermetic enough for result caching, since they use tools from the machine image and write into their sources.

### 11.2 Action cache key

A conceptual action key:

```text
action_key = hash(
    action_definition,
    input_content_digests,
    toolchain_digest,
    timeout,
    operator_salt,
    execution_environment_digest,
    declared_environment,
    relevant_platform_properties
)
```

The timeout is included so that a result from a long limit cannot hide that a shorter one is too short. Changing the salt abandons every existing entry, for use if the cache is ever poisoned.

Do not include irrelevant machine details if they cannot affect the result. Conversely, include architecture, OS, toolchain and other properties that can affect output.

### 11.3 Content-addressable storage

Use:

- An Action Cache mapping action keys to results.
- A Content Addressable Store mapping content hashes to objects.
- S3 initially as the storage layer.
- DynamoDB or another suitable index for action metadata.

**Cache trust.** A writer can poison every later reader. Only trusted runs, such as those on protected branches, write to the shared cache. Other runs may read it, subject to the trust levels in section 12, but write only to their own namespace. Verify digests on download, and never cache failed jobs.

A cache hit should allow a job to retrieve outputs without provisioning expensive compute where all required outputs are already available.

### 11.4 Hermeticity levels

Not all operations can be hermetic.

Classify operations:

1. **Hermetic:** Fully declared inputs and controlled environment; eligible for strong caching.
2. **Constrained:** Mostly controlled, but with explicitly declared external dependencies.
3. **Non-hermetic:** Deployments, network integrations, time-dependent work or arbitrary side effects; no automatic result reuse.

Make cache eligibility explicit and conservative.

### 11.5 Remote execution compatibility

Investigate the Bazel Remote Execution API and its action/result model.

It may be valuable to implement compatible interfaces later, but do not adopt the entire protocol until the platform's own action model is stable.

---

## 12. Security and isolation

Security must be part of the architecture, not a later enhancement.

### Trust levels

Each run gets a trust level at submission, from its trigger and submitter, never from the pipeline itself.

| Level | Example | Secrets | Shared cache | AWS roles |
|---|---|---|---|---|
| Trusted | Protected branch, authorised operator | Declared secrets | Read and write | Declared roles |
| Internal | Branch or pull request by a repository member | Non-production only | Read only | None by default |
| Untrusted | Pull request from a fork | None | Read only, public data only | None |

The first release supports a single organisation and the first two levels. Untrusted runs are rejected until their isolation is tested.

### Initial requirements

- Use dedicated ephemeral EC2 instances for untrusted or repository-controlled workloads.
- Give each attempt narrowly scoped, short-lived credentials (section 9.2).
- Authenticate CLI users with IAM-signed API requests at first; add organisation sign-in when there are users without AWS access.
- Do not share credentials across unrelated jobs.
- Keep control-plane credentials away from build processes.
- Separate control-plane and worker subnets/security groups where practical.
- Encrypt S3 objects and DynamoDB data.
- Apply retention policies to logs and artefacts.
- Allow no inbound connections to workers, and restrict egress where practical.
- Use an S3 gateway endpoint, and compare NAT gateway cost with public subnets that have no inbound rules.
- Validate all external webhook and API requests.
- Make cleanup robust against failures and duplicate events.

### Future isolation options

Evaluate:

- Firecracker microVMs.
- Dedicated container hosts with stronger sandboxing.
- AWS Batch isolation characteristics.
- Separate accounts for stronger tenant boundaries.

Containers are useful packaging and execution tools, but should not automatically be treated as a sufficient security boundary for hostile multi-tenant workloads.

---

## 13. Observability, lifecycle and reliability

Every pipeline run and job should have stable identifiers and a traceable lifecycle.

Capture:

- Pipeline and IR version.
- Source revision.
- Trigger and submitting identity.
- Job dependency state.
- Selected backend and machine type.
- AMI/container image digest.
- Queue delay and provisioning time.
- Execution start/end time.
- Exit code and failure classification.
- Retry/interruption history.
- Cache hit/miss information.
- Artefact locations.
- Estimated and actual compute cost where available.

Provide CLI operations:

```bash
pipe runs
pipe status <run-id>
pipe status <run-id> --graph
pipe logs <job-id> --follow
pipe cancel <run-id>
pipe artifacts <run-id>
pipe inspect <job-id>
```

### Reliability requirements

- All state-changing operations must be idempotent.
- Webhook delivery must be deduplicated.
- Queue messages must tolerate at-least-once delivery.
- Worker completion events must be authenticated and correlated.
- Cleanup must run after success, failure, timeout, cancellation and interruption.
- A periodic reconciler should detect orphaned instances, stale job records and stalled runs.
- Use explicit state transitions and reject invalid transitions.

---

## 14. Cost and scheduling strategy

The scheduler should eventually optimise for more than the lowest instance price.

Consider:

- Spot availability.
- On-Demand fallback.
- Architecture compatibility.
- CPU and memory fit.
- Startup latency.
- Queue wait time.
- Estimated job duration.
- Cache availability.
- Data transfer and artefact location.
- Capacity quotas.
- User or project priority.

Initial policy:

1. Prefer a compatible Spot instance.
2. Diversify across compatible instance types and Availability Zones.
3. Fall back to On-Demand when policy or queue-age thresholds require it.
4. Retry interrupted work only when safe.
5. Terminate workers promptly.
6. Record resource usage and cost estimates.

Spending guardrails, required before the first shared deployment:

- A default and maximum timeout for every job.
- Limits on concurrent jobs and vCPUs, per run and for the platform.
- Run and job tags on every instance, for cost attribution.
- An AWS Budgets alert, and a switch that stops new dispatches.
- S3 lifecycle rules for source archives, artefacts, logs and cache objects.

Avoid sophisticated predictive scheduling until actual workload data exists.

---

## 15. Implementation technology choices

| Area | Choice | Reason |
|---|---|---|
| Pipeline frontend | Rust | Strong typing and reusable APIs |
| Compiler and IR | Rust | Shared types and reliable validation |
| CLI | Rust | Portable, fast executable |
| Worker agent | Rust | Small and efficient |
| Infrastructure | AWS CDK v2 / TypeScript | AWS-native infrastructure definitions |
| API and scheduler | Lambda in Rust | Reuses IR validation and graph logic |
| Other Lambda functions | Rust | One language and one set of types |
| Orchestration | Step Functions Standard | Durable lifecycle and visibility |
| Queue | SQS | Scheduler wake-ups and buffering |
| Metadata | DynamoDB | Serverless operational state |
| Object storage | S3 | Artefacts and cache objects |
| Container registry | ECR | Runtime images |
| Monitoring | CloudWatch | AWS-native logs and metrics |

All of the platform's own code is Rust: the compiler, IR, CLI, worker agent and every Lambda function. The exception is the CDK application, because CDK does not support Rust. Keep it to resource definitions with no platform logic. Scripts that belong to a user's project, such as eCad's Python helpers, are not affected.

---

## 16. Repository structure

A possible monorepo structure:

```text
programmable-ci/
├── crates/
│   ├── pipeline-api/          # Authoring API and typed builders
│   ├── pipeline-ir/           # Versioned canonical IR
│   ├── pipeline-compiler/      # Frontend and semantic analysis
│   ├── pipeline-optimiser/     # Graph analysis and safe optimisation
│   ├── backend-github/         # GitHub Actions generator
│   ├── backend-gitlab/         # GitLab CI generator
│   ├── backend-aws/            # AWS execution-plan integration
│   ├── executor-local/         # Local execution
│   ├── scheduler/              # Ready-job selection and placement
│   ├── worker-agent/           # Machine-side agent
│   ├── cache/                  # Action cache and CAS interfaces
│   └── cli/                    # User-facing CLI
├── infrastructure/
│   ├── bin/
│   ├── lib/
│   │   ├── stacks/
│   │   └── constructs/
│   └── test/
├── lambdas/                    # Rust, thin wrappers over the crates
│   ├── api/
│   ├── webhook/
│   ├── dispatch/
│   └── notifications/
├── images/
│   ├── packer/
│   └── bootstrap/
├── examples/
│   ├── rust-project/
│   ├── ecad/
│   └── multi-architecture/
├── docs/
└── Cargo.toml
```

This is the eventual shape. `pipeline-ir`, which includes validation and graph logic, exists. So do `pipeline-api`, `executor-local`, `backend-github`, `cli` and `examples/ecad`. Add others when a phase needs them.

---

## 17. Phased implementation plan

The plan deliberately validates the language and IR before investing heavily in AWS infrastructure.

| Release | Phases | Useful result | Decision before continuing |
|---|---|---|---|
| R1: Compiler | 0–3 | eCad's CI runs locally and on GitHub Actions from one definition | Is this better than eCad's current YAML and Makefile? |
| R2: AWS runtime | 4–6 | eCad's Linux jobs and routing eval run on Spot workers | Does it replace `eval_ec2.sh`, and meet the targets? |
| R3: GitHub runners | 7 | Existing workflows can use the AWS fleet | Is there a private repository that needs it? |
| R4: Caching | 8 | Unchanged jobs are skipped safely | Which providers or features come next? |
| Later | 9–10 | More providers and advanced features | — |

R3 and R4 both depend on R2 but not on each other. **Do R4 first unless another project needs R3:** eCad already has free GitHub-hosted runners, and GitHub advises against self-hosted runners on public repositories. Estimate each release when its predecessor is finished; the plan gives no dates because team size is not yet known.

### Phase 0 — Research and architecture decisions

**Deliverables**

- Review Dagger's programming model and operation graph.
- Review Earthly's target/input/output model and reproducibility concepts.
- Review Bazel's action graph, remote caching, hermeticity and platform model.
- Review GitHub Actions and GitLab CI workflow semantics.
- Review AWS Step Functions callback patterns and EC2 Spot lifecycle.
- Decide the initial portability boundary.
- Write an IR schema and versioning proposal.
- Define a small set of representative pipelines.
- Record eCad baselines: CI duration per job, and one `core` routing eval through `eval_ec2.sh` with its duration, cost and instance type.
- Confirm which eCad crates pass their tests on Linux, on both architectures.

**Progress**

Finished, except for one item that was not needed to start Phase 1. The results are in the [findings](docs/phase-0-findings.md), [capability matrix](docs/capability-matrix.md) and [design reviews](docs/design-reviews.md).

- **Web build baseline.** Done since: 6 min 15 s, in one run.
- **Targets in section 2.4.** They need the owner's agreement.

No separate x86-64 hardware test is planned. The generated workflow will run eCad on real x86-64 machines in Phase 3.

**Exit criteria**

- A documented architecture.
- Explicit decisions on job/action boundaries.
- A first capability matrix for GitHub and AWS.
- A list of semantics that are intentionally out of scope.
- Confirmed targets for section 2.4.

### Phase 1 — Pipeline API and IR prototype

**Deliverables**

- Rust pipeline authoring API.
- Pipeline, job, action and dependency types.
- Resource and platform requirement types.
- Inputs, outputs and artefact declarations.
- IR serialization and versioning.
- Dependency graph construction.
- Cycle detection and validation.
- Text and Mermaid graph output.
- Pipeline crate evaluation through the CLI (section 5.1).

**Progress**

Finished. eCad's three pipelines, written in Rust, give exactly the IR that was written by hand in Phase 0. `pipe check`, `pipe graph` and `pipe ir` work. Rejecting what a backend does not support comes with each backend, from Phase 3.

**Exit criteria**

- Define a multi-architecture build pipeline in Rust.
- Produce a deterministic IR document.
- Reject invalid dependencies and unsupported declarations.
- Visualise the graph.
- Measure cold and warm evaluation time against the target.

### Phase 2 — Local executor

**Deliverables**

- Execute simple shell actions locally.
- Respect job dependencies.
- Run independent jobs concurrently.
- Capture stdout/stderr and exit status.
- Support environment variables and timeouts.
- Transfer declared outputs between jobs.
- Implement cancellation.
- Provide useful CLI status and logs.

**Exit criteria**

- Run eCad's macOS and platform-neutral jobs locally on a Mac.
- Run jobs the host can satisfy in parallel, and report other jobs as skipped with a reason, such as Linux jobs on a Mac.
- Leave out jobs with external effects unless asked for.
- Fail when a job reads a file from another job that it did not declare as an input.
- Correctly report success, failure and cancellation.

**Progress**

Finished. `pipe run --local` ran `ecad-ci` on an Apple silicon Mac with 12 cores, on 25 December 2026. The two jobs a Mac can do ran side by side, and the three Linux jobs were left out with a reason.

| Job | Empty caches | Second run |
|---|---|---|
| `mac-app` | 5 min 52 s | Not measured |
| `routing-cases` | 2 min 32 s | 1 min 40 s, nearly all of it compiling eCad's own two crates |

A direct Cargo build of `routing-cases` took about as long, so `pipe` adds little. The `mac-app` cache takes 6.5 GB.

How a local run works:

- **Sources are copied once, when the run starts.** The copy has uncommitted changes but not ignored files. `--source` takes one from another folder.
- **Runs are kept in `/var/tmp`, not the home folder.** Cargo looks for settings in every folder above a workspace, and would find the user's. A shared Cargo target folder is a real danger here: a job building an older copy could make the user's own next build look up to date.
- **Caches are kept for each job**, even when it fails, and dropped when their key files change. `--no-cache` starts without them.
- **Jobs run together while their `requires` fit the machine.**
- **Secrets come from variables** such as `PIPE_SECRET_CLOUDFLARE_API_TOKEN`, and are hidden in output.
- **Isolation catches mistakes, not attacks.** A command can still read the rest of the disk.

### Phase 3 — GitHub Actions compiler

**Deliverables**

- GitHub Actions backend.
- Workflow YAML generation.
- Job dependencies and runner labels.
- Shell steps and environment variables.
- Artefact handling.
- Timeouts and supported retry handling.
- Trigger mapping.
- Backend capability model and validation (section 7.5).
- `pipe compile --check` for drift.
- Golden-file tests for generated workflows.

**Exit criteria**

- Compile the same example pipeline into valid GitHub Actions YAML.
- Run it in GitHub Actions, including the macOS job, and match the checks in eCad's hand-written `build.yml`.
- Document any semantic differences or unsupported features.

**Progress**

Built, but **not yet run on GitHub**, so the second exit criterion is open. `pipe compile --target github` writes a workflow for each pipeline that has `github` settings, and `--check` fails if one is out of date.

- **eCad's checks match.** Every command in its `build.yml` is in the generated `ecad-ci` workflow, with `--locked` added to three. It adds the Linux tests and the routing cases.
- **The routing eval is refused**, with each reason.
- **Tested without GitHub.** The workflows are linted, and a test runs the generated steps that pass files between jobs, on a Mac.
- **Hand-written files are safe.** `pipe` replaces only workflows it made.

Differences from eCad's workflows to settle before replacing them:

- `make web` compiles `wasm-bindgen` itself, where `build.yml` downloads it ready-made. The first run will be slower.
- The Cloudflare account ID is typed in for each run, where `web.yml` reads a repository variable.
- eCad's caches are large (6.5 GB unpacked for `mac-app`) and GitHub keeps 10 GB, so some may be dropped.

### Phase 4 — AWS infrastructure foundation

**Deliverables**

- AWS CDK v2 TypeScript application.
- API Gateway and Lambda submission endpoint.
- SQS queues.
- DynamoDB run/job metadata.
- S3 artefact bucket.
- ECR repository.
- CloudWatch logging and alarms.
- IAM roles and least-privilege policies.
- Step Functions Standard Workflow skeleton.

**Exit criteria**

- Deploy and destroy the platform reliably using CDK.
- Submit a test job and observe its persisted lifecycle.
- Verify idempotent API and queue handling.
- Spending guardrails (section 14) are active.

### Phase 5 — Ephemeral EC2 execution

**Deliverables**

- Worker agent in Rust.
- Linux x86-64 and ARM64 AMIs, built from one definition.
- Job-level state machine: launch, wait, terminate and record.
- EC2 Launch Template.
- Spot instance provisioning.
- On-Demand fallback.
- Worker registration and secure job assignment.
- Input download and output upload.
- Log streaming.
- Completion callback/event.
- Termination and cleanup.

**Exit criteria**

- Submit a job through the API.
- Provision an ephemeral EC2 Spot instance.
- Execute a command.
- Retrieve logs and outputs.
- Terminate the instance after completion.
- Demonstrate cleanup after the agent is killed, the network is cut, and the state machine is stopped by hand.
- Show that job code cannot read another job's data or reach control-plane credentials.
- Measure startup time and cost against section 2.4.
- Measure a cold eCad build. If it dominates job time, bring dependency caches forward from Phase 8.

### Phase 6 — Pipeline scheduler and orchestration

**Deliverables**

- Ready-job detection from the IR graph.
- Concurrency limits.
- Queue priorities.
- Scheduler driven by `run-changed` events.
- Retry and backoff policies in the job state machine.
- Timeouts and cancellation.
- Spot interruption handling, with opt-in checkpoints (section 9.4).
- Orphan-resource reconciliation.
- Pipeline-level completion aggregation.

**Exit criteria**

- Execute a multi-job DAG with parallel branches.
- Retry a failed job according to policy.
- Recover from a Spot interruption.
- Match the semantics in section 5.5, checked by running the same test pipelines locally and on AWS.
- Survive duplicated, reordered and dropped SQS messages.
- Run eCad's Linux jobs on both architectures.
- Complete a `core` routing eval across a forced interruption, without manual steps and without routing finished boards again.

### Phase 7 — GitHub ephemeral runner integration

**Deliverables**

- GitHub App integration.
- Demand detection through the scale set client or webhooks (section 10.3).
- If webhooks: validation, deduplication and missed-event recovery.
- Label-to-runner-profile mapping.
- Ephemeral/JIT runner configuration.
- EC2 runner launch and registration.
- Completion detection and cleanup.
- Security and permissions documentation.

**Exit criteria**

- A normal GitHub Actions workflow can request an AWS-hosted ephemeral runner.
- One runner executes one job.
- The instance is terminated after the job.
- Failures and interruption do not leave orphaned capacity.

### Phase 8 — Caching and reproducibility

**Deliverables**

- Dependency caches for common toolchains.
- Whole-job result cache (section 11.1).
- Enforcement of declared inputs and outputs for cacheable jobs.
- Cache write rules by trust level.
- Content digest calculation.
- Toolchain and environment identity.
- Action cache interface.
- S3-backed content-addressable object storage.
- Cache hit/miss reporting.
- Conservative cache eligibility rules.
- Cache correctness tests.

**Exit criteria**

- Repeated execution with identical declared inputs reuses results.
- A changed input invalidates the affected job and the jobs that consume its changed outputs.
- A lower-trust run cannot alter what a trusted run reads.
- Cache objects can be reused across different ephemeral workers.
- Non-hermetic actions are not incorrectly cached.

### Phase 9 — Additional provider and execution backends

**Deliverables**

- GitLab CI compiler.
- AWS Batch adapter evaluation and, if useful, implementation.
- More runner profiles and instance types.
- Provider conformance suite, extending the parity tests from Phase 6.

**Exit criteria**

- The same pipeline IR can target GitHub Actions, GitLab CI and the AWS runtime where supported.
- Unsupported features fail clearly.
- Provider-specific extensions remain explicit.

### Phase 10 — Advanced execution platform

Potential later work:

- Dynamic job matrices.
- Reusable pipeline modules.
- Remote execution protocol compatibility.
- Firecracker microVM isolation.
- Warm worker capacity.
- Isolated action workspaces and action-level caching.
- Untrusted fork pull requests.
- Cross-run incremental execution.
- Cost-aware scheduling.
- Predictive capacity management.
- Web UI and organisation management.
- Multi-account and multi-tenant operation.

---

## 18. Testing strategy

### Compiler tests

- IR serialization stability.
- Dependency graph correctness.
- Cycle detection.
- Type checking.
- Capability validation.
- Deterministic code generation.
- Golden tests for each provider backend.

### Runtime tests

- Success and failure.
- Timeouts.
- Cancellation.
- Retry and backoff.
- Duplicate events.
- Worker disappearance.
- Spot interruption.
- Artifact upload failure.
- Orphan cleanup.

### Integration tests

- Local execution.
- GitHub Actions generated workflow.
- GitHub ephemeral runner.
- AWS Spot worker lifecycle.
- ARM64 and x86-64 execution.
- Cache reuse across instances.

### Security tests

- Invalid webhook signatures.
- Duplicate webhook delivery.
- Expired credentials.
- IAM privilege boundaries.
- Untrusted repository commands.
- Cross-job artefact and workspace isolation.
- Secret leakage in logs.

---

## 19. Key architectural risks and mitigations

| Risk | Mitigation |
|---|---|
| Lowest-common-denominator language becomes restrictive | Portable core plus explicit provider extensions |
| Generated CI differs subtly from native provider semantics | Capability model, conformance tests and clear diagnostics |
| IR becomes coupled to AWS | Keep compute placement and provider details outside core action semantics |
| Step Functions becomes expensive or unwieldy for fine-grained actions | Orchestrate jobs, not every shell command; benchmark fan-out strategies |
| Spot interruption loses work | Retry from declared inputs; add checkpointing only where justified |
| Cache returns incorrect results | Hermeticity classification and conservative cache keys |
| Untrusted code compromises workers | Dedicated ephemeral machines and least-privilege IAM |
| Duplicate events launch duplicate workers | Idempotency keys, conditional state transitions and reconciliation |
| Existing tools already solve the problem | Decision points after R1 and R2, judged against eCad's current YAML and `eval_ec2.sh` |
| eCad alone does not justify the AWS runtime | R1 is useful without it; the routing eval must show a gain at the end of R2 |
| Rust authoring feels slow or heavy | Measure evaluation time in Phase 1; cache the built pipeline binary |
| Interrupted jobs repeat side effects | `external_effects` for publishing and deployment |
| Untrusted run poisons the cache | Write access by trust level and digest verification |
| Cold machines make Rust builds slow | Measure in Phase 5; dependency caches first in Phase 8, or earlier |
| A cached build of old code is reused | Give unpacked sources the current time; test with caches empty and full |
| Runaway cost | Timeouts, quotas, budget alert and three termination layers |
| Infrastructure complexity grows too early | Validate compiler and local executor before full AWS deployment |
| Provider differences undermine portability | Explicit capability negotiation and provider-specific escape hatches |

---

## 20. First workload: eCad

[eCad](https://github.com/daleobrien/eCad) is a schematic and PCB editor in Rust, with a macOS app, a WebAssembly build, a headless server and a routing evaluation tool. It suits this project because its jobs need three different kinds of machine, and it already uses EC2 Spot through a purpose-built script.

### What exists today

| Work | Where it runs | Baseline |
|---|---|---|
| Format, build, test, clippy, app bundle | GitHub-hosted macOS | Median 4 min 36 s over 20 runs; the app bundle is over half of it |
| Web build | GitHub-hosted Ubuntu | 6 min 15 s, in its first run |
| Publish web | GitHub-hosted Ubuntu, started by hand, with a Cloudflare token | Not yet measured |
| Routing eval | One EC2 Spot machine through `scripts/aws/eval_ec2.sh` | Five `core` runs at 64 jobs on `c8g.24xlarge` took 25–26 minutes each, not counting setup |

### Target pipelines

Three pipelines, matching how the work is started:

- `ecad-ci`, on pushes and pull requests: `mac-app`, `core-x86`, `core-arm`, `web` and `routing-cases`.
- `ecad-routing-eval`, started by hand: `routing-eval`.
- `ecad-publish-web`, started by hand: `core-x86`, `web` and `publish-web`.

| Job | Needs | Runs on | Notes |
|---|---|---|---|
| `mac-app` | macOS | Local Mac, GitHub | `make check`, then `make app`; produces `eCad.app` |
| `core-x86`, `core-arm` | Linux, each architecture | GitHub, AWS | The four crates without a GUI. New coverage: CI runs these tests only on macOS today |
| `web` | Linux x86-64 | GitHub, AWS | `make web`; produces `build/web` |
| `routing-cases` | Any platform | Anywhere | `ecad-eval cases`; takes 7 seconds once built, and needs no corpus |
| `routing-eval` | Linux ARM64, up to 96 vCPUs | AWS | Started by hand; takes the split and arguments as parameters; checkpoints its results |
| `publish-web` | Linux, Cloudflare token | GitHub first, AWS later | Started by hand from `main`; consumes the `web` output; `external_effects` |

No single backend runs everything. GitHub runs `ecad-ci`, including macOS. Only AWS can run `ecad-routing-eval`. Submitting all of `ecad-ci` to AWS must fail with a clear message about `mac-app`; `--jobs` selects a subset, and the run is marked partial.

### What eCad demands of the design

- **Pinned toolchain.** eCad uses a dated nightly from `rust-toolchain.toml`. Workers install what that file names, with AMIs only pre-warming common versions. The toolchain is part of the cache key.
- **External inputs.** The eval reads a separate corpus repository. Declare it as an input pinned to a commit. Its boards keep their own licences, so do not publish them as artefacts.
- **Artefact fidelity.** `eCad.app` is a signed bundle. Preserve directory structure, executable bits and symlinks, by using an archive where a provider's artefact store does not.
- **Comparable results.** Timings are only comparable on the same instance type, and floating-point differences between platforms can slightly change routed copper. Pin the eval's instance type, disable substitution, and record the type with the results.
- **Quota.** eCad's docs give a 128-vCPU Spot quota in both Melbourne and Sydney. One 96-vCPU eval nearly fills a region, so comparisons need two regions, a larger quota or sequential runs.
- **Long jobs.** The script allows 30 hours by default. Job timeouts, the instance lifetime timer and credential refresh must support that.
- **Resume survives a cut-off write.** `ecad-eval --resume` now removes an incomplete last line, so a checkpoint taken during a write is safe.
- **Tools beyond Rust.** The web jobs need Python, Node and `wasm-bindgen`. The IR can name toolchain files but not these, so for now the machine image must have them.
- **Proven behaviour to keep.** Carry over the script's price estimate and confirmation, shutdown timer, periodic result pulls and resume.

### Order of adoption

1. Express the CI jobs, run them locally on a Mac, and generate a workflow alongside the existing `build.yml`.
2. Replace `build.yml` once both have agreed for a period of normal work.
3. Run the Linux jobs on AWS to prove the runtime.
4. Move the routing eval, keeping `eval_ec2.sh` until results and cost match.

Do not make the first proof of concept depend on a complete distributed cache or sophisticated scheduler.

---

## 21. Initial acceptance criteria

### R1: Compiler

- [x] A pipeline can be authored using a Rust API.
- [x] The compiler creates a versioned, serializable IR, and repeated evaluation gives the same digest.
- [x] Invalid graphs and unsupported features are rejected with a useful message.
- [x] The graph can be visualised.
- [x] eCad's macOS and platform-neutral jobs run locally on a Mac, concurrently where independent.
- [x] The same pipeline compiles to GitHub Actions YAML that performs every check in eCad's current `build.yml`.

### R2: AWS runtime

- [ ] The CDK application deploys and destroys cleanly.
- [ ] eCad's Linux jobs run on x86-64 and ARM64 Spot workers from the same definition.
- [ ] A `core` routing eval matches `eval_ec2.sh` in results, and meets the cost and time targets.
- [ ] A routing eval resumes by itself after a Spot interruption.
- [ ] Submitting the macOS job to AWS fails with a clear message.
- [ ] Logs and artefacts can be retrieved through the CLI.
- [ ] Success, failure, timeout, cancellation and interruption all end in the correct state with no worker left running.
- [ ] A job marked `external_effects` is never repeated after an interruption.
- [ ] Job code cannot access another job's data or control-plane credentials.
- [ ] Startup time and cost are measured against section 2.4.

### R3: GitHub runners

- [ ] A normal GitHub Actions job runs on a single-use AWS runner.
- [ ] A missed event does not leave a job queued indefinitely.

### Throughout

- [ ] A new provider backend can be added without changing the canonical IR.

---

## 22. Recommended order of architectural decisions

Some decisions are expensive to change later. Resolve these early:

1. **Define the portable semantics.** Decide what a pipeline means independently of any provider.
2. **Define the IR.** Version it and keep it independent of AWS and GitHub.
3. **Define the action/job boundary.** Jobs are scheduled and retried; actions are operations within jobs.
4. **Define input/output semantics.** This is foundational for artefacts, caching and remote execution.
5. **Define execution requirements.** Separate required capabilities from preferred placement.
6. **Define provider capabilities.** Make limitations visible to the compiler.
7. **Define the worker contract.** Keep the agent independent of the scheduler and pipeline frontend.
8. **Define lifecycle and idempotency.** Design for duplicate events, interruption and cleanup.
9. **Add caching only after inputs and outputs are reliable.**
10. **Add advanced scheduling only after real workload measurements.**

### Open questions

| Question | Needed by | Working assumption |
|---|---|---|
| Who will use this besides eCad? | Phase 0 | One organisation, trusted contributors |
| How many people will build it, and is there a deadline? | Phase 0 | Small team, no fixed date |
| Should fork pull requests to eCad, which is public, ever use AWS? | Phase 7 | No; they stay on GitHub-hosted runners |
| Should Linux jobs run locally on a Mac, through containers? | Undecided | Phase 2 leaves them out; add containers if that slows development |
| Which AWS region and account will host the platform? | Phase 4 | Melbourne (`ap-southeast-4`), as eCad's script prefers, once every service in section 8.1 is confirmed there; a dedicated account |
| Is TypeScript acceptable for the CDK definitions alone? | Phase 4 | Yes, since CDK has no Rust support; the alternative is another infrastructure tool |
| How should a job ask for tools such as Node or Python? | Phase 3 | The machine image supplies them |
| What is the monthly AWS budget? | Phase 4 | Must be set before deployment |

---

## 23. Final recommendation

Build a **programmable pipeline compiler and distributed execution platform**, not a GitHub runner manager.

The most important differentiator is the separation of concerns:

- The authoring language expresses intent.
- The compiler produces a canonical graph.
- Provider backends generate native CI configurations.
- The scheduler chooses where work should run.
- Step Functions manages the durable lifecycle of each job, while DynamoDB holds run state.
- Ephemeral AWS workers provide cost-effective compute.
- The cache and artifact layers make execution reusable and resilient.

Use Dagger as inspiration for the developer experience, Earthly for explicit and reproducible build modelling, and Bazel for graph execution and caching. Use AWS CDK v2 for infrastructure and Rust for the compiler, IR, CLI and worker agent.

### The first milestone

The first milestone should not be an AWS deployment.

It should be a small Rust prototype that can:

1. Define eCad's CI pipeline.
2. Compile it to a canonical IR.
3. Validate and visualise its dependency graph.
4. Execute the jobs a Mac can run locally.
5. Generate GitHub Actions YAML.

Once that works, add the AWS execution backend and Step Functions orchestration.

That sequence validates the core product before cloud infrastructure becomes the dominant engineering effort.
