# Programmable, Multi-Provider CI/CD and Ephemeral Compute Platform
## Architecture and implementation plan

**Status:** Proposal  
**Primary implementation language:** Rust  
**AWS infrastructure:** AWS CDK v2 with TypeScript  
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
- **Earthly:** explicit inputs and outputs, reproducibility, build targets and dependency graphs.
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
- Building a large web UI before the compiler and runtime are proven.

---

## 3. Product model

The platform has three primary ways to use a pipeline.

### 3.1 Compile for a CI provider

A developer authors a pipeline and compiles it into provider-native configuration.

Examples:

```bash
pipe compile --target github
pipe compile --target gitlab
pipe compile --target aws
```

The GitHub target produces workflow YAML and any required helper files. The GitLab target produces its native pipeline configuration. The AWS target can produce a deployment package or platform-specific execution plan.

Generated output should be deterministic and suitable for committing to source control.

### 3.2 Execute directly

A developer or automation system submits a pipeline to the platform:

```bash
pipe submit pipeline.rs
pipe status <run-id>
pipe logs <run-id>
pipe cancel <run-id>
pipe artifacts <run-id>
```

The platform schedules the graph and executes its jobs using the configured backends.

### 3.3 Develop and test locally

The same pipeline should be inspectable and, where possible, executable locally:

```bash
pipe check pipeline.rs
pipe graph pipeline.rs
pipe plan pipeline.rs
pipe run pipeline.rs --local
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
    K --> L["Job metadata store"]
    K --> M["SQS queues"]
    M --> N["Scheduler and dispatcher"]
    N --> O["AWS Step Functions"]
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

A TypeScript frontend could be added later if JavaScript/TypeScript authoring is valuable. All frontends must compile to the same IR.

### 5.2 Illustrative pipeline API

The following is conceptual Rust-like pseudocode, not a proposed final API:

```rust
pipeline("mars-release", |p| {
    let source = p.checkout("main");

    let linux = p.job("linux-build", |j| {
        j.architecture(Architecture::X86_64);
        j.cpu(8);
        j.memory("16Gi");

        j.run("cargo build --release");
        j.run("cargo test --release");
        j.artifact("target/release/mars");
    });

    let arm = p.job("arm-build", |j| {
        j.architecture(Architecture::Aarch64);
        j.cpu(8);
        j.run("cargo build --release");
        j.artifact("target/release/mars");
    });

    p.parallel([linux, arm]);

    p.job("release", |j| {
        j.depends_on([linux, arm]);
        j.run("./publish-release.sh");
    });
});
```

The final API should make dependencies explicit or infer them from typed output references. Avoid relying on source-code order to imply dependencies unless the semantics are unambiguous.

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
      - uses: actions/checkout@v4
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

### 7.5 Capability model

Each backend should publish a capability description.

Example capabilities:

```text
BackendCapabilities:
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
| Job queue | SQS |
| Job/run metadata | DynamoDB |
| Durable orchestration | Step Functions Standard Workflows |
| Compute | EC2 Spot and On-Demand |
| Machine configuration | EC2 Launch Templates |
| Container images | ECR |
| Artefacts and cache objects | S3 |
| Secrets | AWS Secrets Manager |
| Logs and metrics | CloudWatch |
| Notifications | EventBridge and/or SQS |

Use CDK constructs to define reusable components. Keep infrastructure deployment code separate from the Rust compiler and runtime.

### 8.2 Submission flow

1. A user submits a pipeline or a provider adapter receives a request.
2. The API authenticates and validates the request.
3. The compiler resolves the pipeline to a versioned IR.
4. The system creates a run record and job records in DynamoDB.
5. Eligible jobs are placed on SQS.
6. The scheduler selects an execution backend and capacity profile.
7. Step Functions starts an execution for the appropriate lifecycle unit.
8. The worker executes the assigned work.
9. Logs, results and artefacts are persisted.
10. The job and pipeline run statuses are updated.
11. Dependants become eligible when their prerequisites succeed.
12. The run completes, fails, or is cancelled.

### 8.3 Step Functions responsibilities

Use Step Functions Standard Workflows for durable orchestration, long-running jobs and visible execution history.

A representative job lifecycle:

```mermaid
stateDiagram-v2
    [*] --> Validate
    Validate --> ResolveInputs
    ResolveInputs --> CheckCache
    CheckCache --> CompleteFromCache: Cache hit
    CheckCache --> SelectCapacity: Cache miss
    SelectCapacity --> LaunchWorker
    LaunchWorker --> WaitForRegistration
    WaitForRegistration --> Execute
    Execute --> CollectResults
    CollectResults --> Complete
    Execute --> RetryDecision: Retryable failure
    RetryDecision --> SelectCapacity: Retry allowed
    RetryDecision --> Failed: Retry exhausted
    LaunchWorker --> CapacityFallback: Spot unavailable
    CapacityFallback --> LaunchWorker
    Execute --> Interrupted: Spot interruption
    Interrupted --> RetryDecision
    CompleteFromCache --> [*]
    Complete --> [*]
    Failed --> Cleanup
    Complete --> Cleanup
    Cleanup --> [*]
```

The exact state machine should be refined during implementation.

Step Functions should handle:

- State transitions.
- Retry policies and backoff.
- Timeouts.
- Capacity provisioning requests.
- Waiting for completion notifications.
- Spot interruption handling.
- Cancellation.
- Cleanup.
- Failure recording.

Do not keep a Lambda invocation alive while a build runs. Use event-driven completion or a Step Functions callback task token. Ensure callback tokens and execution state are handled securely.

### 8.4 Job orchestration versus pipeline scheduling

Keep these responsibilities distinct:

- **Pipeline scheduler:** Determines which graph nodes are ready and eligible to run.
- **Job orchestrator:** Manages the lifecycle of one dispatched job or a well-defined execution unit.
- **Compute provider:** Provisions and terminates the worker.
- **Worker agent:** Executes the assigned actions and reports progress/results.

Avoid creating a separate Step Functions execution for every tiny shell command. A job should normally be the independently scheduled and retried unit. Multiple sequential steps can run inside one worker job.

For very large fan-out pipelines, assess Step Functions Distributed Map or a queue-driven scheduler rather than creating an unbounded number of orchestration executions without considering quotas and cost.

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

### 9.3 Runner profiles

Provide configurable machine profiles rather than hardcoding one instance type.

Examples:

| Profile | Architecture | Typical workload |
|---|---|---|
| General | x86-64 | General builds and tests |
| Rust ARM | Graviton ARM64 | Native ARM builds |
| Heavy | x86-64 or ARM64 | High-memory compilation |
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

Do not assume an interrupted job can resume exactly where it stopped. Initially, retry the job from its declared inputs. Add checkpointing only for workloads that justify it.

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

For jobs that need to appear as normal GitHub Actions jobs:

1. Receive and validate GitHub `workflow_job` webhooks.
2. Identify queued jobs and their labels.
3. Deduplicate webhook delivery.
4. Request a GitHub ephemeral/JIT runner configuration using a GitHub App.
5. Launch a matching EC2 worker.
6. Register the runner and accept one job.
7. Observe completion or failure.
8. Terminate the instance and clean up registration.

Use GitHub's documented ephemeral runner approach. Never treat a normal long-lived registration token as a durable credential.

### 10.4 Security

- Validate webhook signatures.
- Use a GitHub App with minimum required permissions.
- Store private keys in Secrets Manager.
- Use short-lived credentials where supported.
- Do not place GitHub credentials in AMIs or logs.
- Restrict worker IAM roles to the current job's needs.
- Avoid sharing a writable workspace between unrelated jobs.
- Define a clear trust boundary for repository-controlled code.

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

### 11.2 Action cache key

A conceptual action key:

```text
action_key = hash(
    action_definition,
    input_content_digests,
    toolchain_digest,
    execution_environment_digest,
    declared_environment,
    relevant_platform_properties
)
```

Do not include irrelevant machine details if they cannot affect the result. Conversely, include architecture, OS, toolchain and other properties that can affect output.

### 11.3 Content-addressable storage

Use:

- An Action Cache mapping action keys to results.
- A Content Addressable Store mapping content hashes to objects.
- S3 initially as the storage layer.
- DynamoDB or another suitable index for action metadata.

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

### Initial requirements

- Use dedicated ephemeral EC2 instances for untrusted or repository-controlled workloads.
- Give each job a narrowly scoped instance role.
- Do not share credentials across unrelated jobs.
- Keep control-plane credentials away from build processes.
- Separate control-plane and worker subnets/security groups where practical.
- Encrypt S3 objects and DynamoDB data.
- Apply retention policies to logs and artefacts.
- Restrict network egress where practical.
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
- A periodic reconciler should detect orphaned instances and stale job records.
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
| API handlers | Lambda, initially TypeScript or Rust | Small event-driven functions |
| Orchestration | Step Functions Standard | Durable lifecycle and visibility |
| Queue | SQS | Decoupling and buffering |
| Metadata | DynamoDB | Serverless operational state |
| Object storage | S3 | Artefacts and cache objects |
| Container registry | ECR | Runtime images |
| Monitoring | CloudWatch | AWS-native logs and metrics |

Do not force Rust into every AWS integration. TypeScript Lambda functions may be simpler for CDK-adjacent orchestration code. Keep the core compiler, IR and worker agent in Rust.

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
├── lambdas/
│   ├── api/
│   ├── webhook/
│   ├── dispatch/
│   └── notifications/
├── images/
│   ├── packer/
│   └── bootstrap/
├── examples/
│   ├── rust-project/
│   ├── mars/
│   └── multi-architecture/
├── docs/
└── Cargo.toml
```

The exact crate boundaries should follow implementation experience. Avoid splitting every small module into its own crate prematurely.

---

## 17. Phased implementation plan

The plan deliberately validates the language and IR before investing heavily in AWS infrastructure.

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

**Exit criteria**

- A documented architecture.
- Explicit decisions on job/action boundaries.
- A first capability matrix for GitHub and AWS.
- A list of semantics that are intentionally out of scope.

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

**Exit criteria**

- Define a multi-architecture build pipeline in Rust.
- Produce a deterministic IR document.
- Reject invalid dependencies and unsupported declarations.
- Visualise the graph.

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

- Run a real Rust project pipeline locally.
- Demonstrate parallel x86/ARM-targeted build definitions, even if local hardware only executes a subset.
- Correctly report success, failure and cancellation.

### Phase 3 — GitHub Actions compiler

**Deliverables**

- GitHub Actions backend.
- Workflow YAML generation.
- Job dependencies and runner labels.
- Shell steps and environment variables.
- Artefact handling.
- Timeouts and supported retry handling.
- Trigger mapping.
- Provider capability validation.
- Golden-file tests for generated workflows.

**Exit criteria**

- Compile the same example pipeline into valid GitHub Actions YAML.
- Run it in GitHub Actions.
- Document any semantic differences or unsupported features.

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

### Phase 5 — Ephemeral EC2 execution

**Deliverables**

- Worker agent in Rust.
- Initial Linux x86-64 AMI.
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
- Demonstrate cleanup after a simulated failure.

### Phase 6 — Pipeline scheduler and orchestration

**Deliverables**

- Ready-job detection from the IR graph.
- Concurrency limits.
- Queue priorities.
- Job-level Step Functions lifecycle.
- Retry and backoff policies.
- Timeouts and cancellation.
- Spot interruption handling.
- Orphan-resource reconciliation.
- Pipeline-level completion aggregation.

**Exit criteria**

- Execute a multi-job DAG with parallel branches.
- Retry a failed job according to policy.
- Recover from a Spot interruption.
- Ensure downstream jobs only run when dependencies succeed.

### Phase 7 — GitHub ephemeral runner integration

**Deliverables**

- GitHub App integration.
- Webhook validation and deduplication.
- `workflow_job` event handling.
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

- Declared action inputs and outputs.
- Content digest calculation.
- Toolchain and environment identity.
- Action cache interface.
- S3-backed content-addressable object storage.
- Cache hit/miss reporting.
- Conservative cache eligibility rules.
- Cache correctness tests.

**Exit criteria**

- Repeated execution with identical declared inputs reuses results.
- A changed input invalidates the appropriate action.
- Cache objects can be reused across different ephemeral workers.
- Non-hermetic actions are not incorrectly cached.

### Phase 9 — Additional provider and execution backends

**Deliverables**

- GitLab CI compiler.
- Backend capability model.
- AWS Batch adapter evaluation and, if useful, implementation.
- More runner profiles and instance types.
- ARM64/Graviton AMI.
- Local and remote execution parity tests.
- Provider conformance test suite.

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
- Shared build caches.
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
| Infrastructure complexity grows too early | Validate compiler and local executor before full AWS deployment |
| Provider differences undermine portability | Explicit capability negotiation and provider-specific escape hatches |

---

## 20. Initial proof of concept: MARS

Use the MARS project as the first realistic example because it provides meaningful Rust compilation, testing, architecture and performance workloads.

A useful first pipeline would:

1. Check out the source revision.
2. Run formatting and static checks.
3. Build and test on Linux x86-64.
4. Build and test on ARM64.
5. Run selected compression benchmarks.
6. Collect binaries and benchmark results.
7. Publish or retain the outputs.

Initially execute locally and generate GitHub Actions YAML. Then execute the same IR on AWS Spot instances.

This provides a practical way to validate:

- Pipeline expressiveness.
- Parallel graph execution.
- Resource requirements.
- Provider compilation.
- Cross-architecture execution.
- Artefact handling.
- Caching.
- Spot lifecycle and recovery.

Do not make the first proof of concept depend on a complete distributed cache or sophisticated scheduler.

---

## 21. Initial acceptance criteria

The first meaningful end-to-end release should demonstrate all of the following:

- [ ] A pipeline can be authored using a Rust API.
- [ ] The compiler creates a versioned, serializable IR.
- [ ] The IR represents a dependency graph.
- [ ] Invalid graphs and unsupported features are rejected.
- [ ] The graph can be visualised.
- [ ] The pipeline can execute locally.
- [ ] The same pipeline can compile to GitHub Actions YAML.
- [ ] Generated GitHub Actions workflows execute successfully.
- [ ] The AWS CDK application deploys the required infrastructure.
- [ ] A submitted job is tracked in DynamoDB.
- [ ] Step Functions orchestrates its lifecycle.
- [ ] An EC2 Spot worker is provisioned.
- [ ] The worker executes a job and returns logs and artefacts.
- [ ] The worker is terminated after completion.
- [ ] Failure, cancellation and interruption trigger cleanup.
- [ ] Independent jobs execute concurrently.
- [ ] A GitHub ephemeral runner can execute a normal GitHub Actions job.
- [ ] The architecture allows another provider backend without changing the canonical IR.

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

---

## 23. Final recommendation

Build a **programmable pipeline compiler and distributed execution platform**, not a GitHub runner manager.

The most important differentiator is the separation of concerns:

- The authoring language expresses intent.
- The compiler produces a canonical graph.
- The optimiser analyses dependencies and safe reuse opportunities.
- Provider backends generate native CI configurations.
- The scheduler chooses where work should run.
- Step Functions manages durable execution lifecycles.
- Ephemeral AWS workers provide cost-effective compute.
- The cache and artifact layers make execution reusable and resilient.

Use Dagger as inspiration for the developer experience, Earthly for explicit and reproducible build modelling, and Bazel for graph execution and caching. Use AWS CDK v2 for infrastructure and Rust for the compiler, IR, CLI and worker agent.

### The first milestone

The first milestone should not be an AWS deployment.

It should be a small Rust prototype that can:

1. Define a real MARS pipeline.
2. Compile it to a canonical IR.
3. Validate and visualise its dependency graph.
4. Execute it locally.
5. Generate GitHub Actions YAML.

Once that works, add the AWS execution backend and Step Functions orchestration.

That sequence validates the core product before cloud infrastructure becomes the dominant engineering effort.
