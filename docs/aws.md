# The AWS platform

What Phases 4 and 5 built, and how to deploy it. It takes runs, works out which jobs are ready, and runs each on an EC2 machine of its own.

**Only the Phase 4 part has run on AWS.** It was [deployed and tested](#what-the-first-deployment-showed) before there were machines. Everything about machines has been tested only on a Mac, against [Moto](https://docs.getmoto.org), which imitates AWS. No image has been built and no machine started.

## What it makes

`pipe-aws` generates four CloudFormation stacks from Rust, in [`crates/infrastructure`](../crates/infrastructure).

| Stack | Region | What it has |
|---|---|---|
| `pipe-budget` | `us-east-1` | An email at 50%, 80% and 100% of a monthly amount, and when the forecast passes it. Melbourne cannot make budgets |
| `pipe-storage` | Melbourne | The DynamoDB table, S3 bucket and ECR repository |
| `pipe-machines` | Melbourne | What jobs' machines are made from: a network, a launch template, and an image for each kind of processor |
| `pipe-control` | Melbourne | The API, six functions, queues, state machine, alarms and roles |

The functions are one Rust program, [`crates/control-plane`](../crates/control-plane), with a role each.

## How a job runs

1. The scheduler starts the job's state machine, which asks the launcher for a machine.
2. The launcher picks the cheapest size that is enough, then tries similar types in each zone, on Spot first and then On-Demand. A job with `on_demand()` skips Spot. A job can name its types with `extension("aws", {"instance_types": [...]})`.
3. The machine downloads the [worker](../crates/worker), checks its SHA-256, and runs it as a user that cannot become root.
4. The worker takes the job, brings its inputs, and runs it with the same code as `pipe run --local`. It sends logs every two seconds, then the outputs, then the result.
5. The state machine terminates the machine, whatever happened. Only then does it retry or finish.

### When a machine is lost

A worker reports every 30 seconds. After four minutes of silence, or a Spot interruption notice, the attempt is lost. The job is tried again if its `retry_lost_machine` allows, which is twice by default, and never for a job with external effects.

Three things can end a machine, and any one is enough:

- The state machine terminates it after every attempt.
- It shuts down when its worker ends, or 30 minutes after the job's own time limit. Shutting down terminates it.
- Every minute, the waker terminates any machine whose job is over.

### What a job's code can reach

A job can read everything on its machine, so nothing there is worth much:

- The machine has no AWS credentials, and nothing can connect to it.
- Its start-up script holds a secret that takes that one job, once. The worker has used it before the job's code starts.
- The worker's own token reaches only that job's declared files, its log and its result, and stops working when the attempt ends. Files move over links that last an hour.
- The token that Step Functions uses stays in the control plane.

A job can still use the internet, on ports 80 and 443.

### Not there yet

| What | For now |
|---|---|
| Secrets, containers and `concurrency` groups | Refused when the run is submitted |
| Checkpoints | Ignored: a job that is tried again starts from nothing |
| Dependency caches | Ignored: every job starts cold |
| Cancelling a run | Not possible. Pausing stops new jobs, not running ones |
| Outputs over 5 GB, or kept over 365 days | The job fails, or is refused |
| Logs over 50 MB | The rest is dropped, and the log says so |

## Limits on spending

| Guard | Default |
|---|---|
| Jobs at once | 8, and 4 for one run |
| CPUs at once, counting the whole of each machine | 128 |
| Retries of a job | 5 for each reason |
| Longest job timeout | 30 hours |
| Stop starting jobs | `POST /pause`, until `POST /resume` |
| Logs, sources and stored pipelines | Deleted after 30, 30 and 90 days |
| Outputs | Deleted after 7, 14, 30, 90 or 365 days: the shortest that is at least what the job asked |

A budget only sends emails, and can be hours behind. Use the pause switch to stop spending. It does not stop jobs that have already started. The budget covers the whole account, not just this platform.

With nothing running, expect one or two dollars a month: nine alarms at about $0.10 each, and storage for two images. That is an estimate from US prices, not a bill. Machines are nearly all of the cost of anything more.

## Deploying

This needs the `aws` command, signed in, and `cargo-zigbuild` with Zig. The account must be named, and must be the one you are signed in to. The worker is built for both processors:

```bash
rustup target add aarch64-unknown-linux-gnu aarch64-unknown-linux-musl x86_64-unknown-linux-musl
```

**Deploying starts two machines** the first time, and whenever [what is on the images](../crates/infrastructure/src/tools.sh) changes. Each builds an image and is then terminated.

```bash
cargo run -p infrastructure -- deploy --account <account> --alert-email <email> --monthly-dollars 20
```

AWS then emails a link that must be clicked before alarms arrive.

This terminates every machine and deletes everything, including the images and the history of runs:

```bash
cargo run -p infrastructure -- destroy --account <account>
```

This only writes the templates:

```bash
cargo run -p infrastructure -- templates /tmp/pipe-templates
```

## Using it

```bash
pipe run <pipeline> --aws <url> --outputs <folder>
```

This sends the project's working files, less those that Git ignores, then shows the logs until the run ends. The run goes on if the command stops. It uses the credentials of the `aws` command, which need the `Submitter` policy in `pipe-control`. That allows starting and reading runs, but not pausing.

The API behind it, where every request must be signed:

| Request | What it does |
|---|---|
| `POST /sources` | Gives a link to upload the source to. The body has its `sha256` |
| `POST /runs` | Starts a run. The body has `idempotency_key`, `pipeline` (from `pipe ir`), `commit`, and optionally `branch`, `source` (its SHA-256) and `parameters` |
| `GET /runs/<run>` | Shows a run and its jobs |
| `GET /runs/<run>/jobs/<job>/logs` | Shows what a job printed, from `after` if given |
| `GET /runs/<run>/jobs/<job>/outputs/<output>` | Gives a link to an output |
| `POST /pause`, `POST /resume` | Stops and restarts the starting of jobs |

Sending the same request twice gives the same run. Using a key again for something else is refused.

## Testing

`cargo test` covers the templates. The rest needs a new Moto server each time, started with `moto_server -p 5555`:

```bash
PIPE_TEST_AWS=http://127.0.0.1:5555 cargo test --workspace -- --include-ignored
```

Moto is not AWS. It accepted a template with a `null` in it, which CloudFormation refuses. It has no HTTP APIs and builds no images, and its machines run nothing, so the tests run the worker themselves.

## What the first deployment showed

On 25 December 2026 the platform, without machines, was deployed, tested, deleted, deployed again and tested again. Both rounds passed:

- Unsigned requests are refused, and signed ones reach the API.
- A run goes from start to end. Sending it again gives the same run.
- Pausing stops new jobs. After resuming, the waker restarts the run within a minute.
- A job whose state machine is stopped by hand is recorded as failed.
- Six runs with 36 jobs all ended with 60 extra messages sent at once. No job started twice, and nothing was left counted as in use.
- No function logged an error, so each role's permissions are enough for what was tried.

Deploying took about 5 minutes and deleting about 6. Deleting left nothing behind.

Not checked: that alarm and budget emails arrive.
