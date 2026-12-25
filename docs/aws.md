# The AWS platform

What Phase 4 built, and how to deploy it. It is tested against [Moto](https://docs.getmoto.org), which imitates AWS, and has been [deployed and tested for real](#what-the-first-deployment-showed).

It takes runs, works out which jobs are ready, and records what happens to them. It cannot run commands until Phase 5, so for now every job fails with "this platform can't run commands yet".

## What it makes

`pipe-aws` generates three CloudFormation stacks from Rust, in [`crates/infrastructure`](../crates/infrastructure).

| Stack | Region | What it has |
|---|---|---|
| `pipe-budget` | `us-east-1` | An email at 50%, 80% and 100% of a monthly amount, and when the forecast passes it. Melbourne cannot make budgets |
| `pipe-storage` | Melbourne | The DynamoDB table, S3 bucket and ECR repository |
| `pipe-control` | Melbourne | The API, four functions, queues, state machine, alarms and roles |

The functions are one Rust program, [`crates/control-plane`](../crates/control-plane), with a role each.

## Limits on spending

| Guard | Default |
|---|---|
| Jobs at once | 8, and 4 for one run |
| CPUs at once | 128 |
| Longest job timeout | 30 hours |
| Stop starting jobs | `POST /pause`, until `POST /resume` |
| Logs and stored pipelines | Deleted after 30 and 90 days |

A budget only sends emails, and can be hours behind. Use the pause switch to stop spending. It does not stop jobs that have already started. The budget covers the whole account, not just this platform.

With nothing running, expect about a dollar a month or less, mostly for seven alarms at about $0.10 each. That is an estimate from US prices, not a bill. Workers, from Phase 5, will be nearly all of the cost.

## Deploying

This needs the `aws` command, signed in, and `cargo-zigbuild` with Zig. The account must be named, and must be the one you are signed in to.

```bash
cargo run -p infrastructure -- deploy --account <account> --alert-email <email> --monthly-dollars 20
```

AWS then emails a link that must be clicked before alarms arrive.

This deletes everything, including the history of runs:

```bash
cargo run -p infrastructure -- destroy --account <account>
```

This only writes the templates:

```bash
cargo run -p infrastructure -- templates /tmp/pipe-templates
```

## Using it

There is no `pipe submit` yet. Every request must be signed with AWS credentials that may call it; the `Submitter` policy in `pipe-control` allows starting and reading runs, but not pausing.

| Request | What it does |
|---|---|
| `POST /runs` | Starts a run. The body has `idempotency_key`, `pipeline` (from `pipe ir`), `commit`, and optionally `branch` and `parameters` |
| `GET /runs/<run>` | Shows a run and its jobs |
| `POST /pause`, `POST /resume` | Stops and restarts the starting of jobs |

Sending the same request twice gives the same run. Using a key again for something else is refused.

## Testing

`cargo test` covers the templates. The rest needs a new Moto server each time, started with `moto_server -p 5555`:

```bash
PIPE_TEST_AWS=http://127.0.0.1:5555 cargo test -p control-plane -p infrastructure -- --include-ignored
```

Moto is not AWS. It accepted a template with a `null` in it, which CloudFormation refuses, and it has no HTTP APIs.

## What the first deployment showed

On 25 December 2026 the platform was deployed, tested, deleted, deployed again and tested again. Both rounds passed:

- Unsigned requests are refused, and signed ones reach the API.
- A run goes from start to end. Sending it again gives the same run.
- Pausing stops new jobs. After resuming, the waker restarts the run within a minute.
- A job whose state machine is stopped by hand is recorded as failed.
- Six runs with 36 jobs all ended with 60 extra messages sent at once. No job started twice, and nothing was left counted as in use.
- No function logged an error, so each role's permissions are enough for what was tried.

Deploying took about 5 minutes and deleting about 6. Deleting left nothing behind.

Not checked: that alarm and budget emails arrive.
