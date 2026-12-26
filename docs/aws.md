# The AWS platform

What Phases 4 and 5 built, and how to deploy it. It takes runs, works out which jobs are ready, and runs each on an EC2 machine of its own.

**Both parts have run on AWS.** The control plane was [deployed and tested](#what-the-first-deployment-showed) first, and then [jobs ran on real machines](#what-the-first-machines-showed). `pipe run --aws` has since [run eCad's core tests](#ecads-core-tests-on-both-processors) on both processors.

## What it makes

`pipe-aws` generates five CloudFormation stacks from Rust, in [`crates/infrastructure`](../crates/infrastructure).

| Stack | Region | What it has |
|---|---|---|
| `pipe-deployer` | Melbourne | The role this repository's pipeline deploys with, a limit on what other roles can do, and the settings |
| `pipe-budget` | `us-east-1` | An email at 50%, 80% and 100% of a monthly amount, and when the forecast passes it. Melbourne cannot make budgets |
| `pipe-storage` | Melbourne | The DynamoDB table, S3 bucket and ECR repository |
| `pipe-machines` | Melbourne | What jobs' machines are made from: a network, a launch template, and an image for each kind of processor |
| `pipe-control` | Melbourne | The API, eight functions, queues, state machine, alarms and roles |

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

### Runs that mustn't overlap

Runs in the same [`concurrency` group](writing-pipelines.md#starting-a-run) take turns, in the order they were submitted. Both waiting and cancelling have [worked on AWS](#runs-in-a-group).

- **A run that is waiting starts no jobs.** `GET /runs/<run>` gives the run it waits for as `waiting_for`, and `pipe run --aws` says so.
- **With `cancel_in_progress`, a new run cancels every one before it in the group.** Their waiting jobs end at once. A running job is told at its next report, within 30 seconds, and has its `cancel_grace` to stop. A job whose machine is still starting is stopped once that is up, and one with no machine yet is not given one.
- **The new run still waits for the old ones to end**, so the two never overlap.
- **A cancelled job is not tried again**, and no more jobs of its run start, `always` included. The run ends as `cancelled`, unless every job had already ended.
- **Each project has its own groups.** A project is known by the address of its repository's `origin`. Those without one share their groups. Runs with no branch count as one branch.

### When the platform is full

```bash
pipe run <pipeline> --aws <url> --priority high
```

Jobs that there is no room for wait in a queue, which goes by run: `high` first, then `normal`, then `low`. A run is `normal` unless it says otherwise. Of two the same, the older goes first. **This has been tested only against Moto.**

- **Room goes to the first in the queue as soon as a job ends.** If that message is lost, it goes within a minute.
- **A small job doesn't slip past a bigger one that is ahead of it**, even if only the small one would fit. Otherwise the big one might never start. So one that needs most of the platform holds up those behind it until it starts.
- **A run that can't use more room holds up nobody**, such as one with as many jobs as a run may have, or one waiting for its [group](#runs-that-mustnt-overlap). Priority doesn't change the order in a group.
- **Nothing that has started is stopped** to make room.
- **`low` runs can wait for ever**, if others keep coming. Anyone who can submit a run can choose its priority.

### Stopping a run

```bash
pipe cancel <run> --aws <url>
```

`pipe run --aws` prints this command, with the run filled in. It works from any folder, and waits until the run has stopped. It has [worked on AWS](#stopping-one-by-hand).

- It stops jobs in the same way as a newer run does, above. A job that has no machine yet is not given one.
- The jobs' reason says who stopped the run.
- It works while the platform is paused. Pausing only stops new jobs, so to stop all spending, pause and then cancel the runs that are going.
- Anyone who can submit runs can stop any run, not only their own.

### Caches

They save an unchanged job of eCad's about 71 seconds of 203. [What a cache is](writing-pipelines.md#files) is the same as in a local run. Here it goes to S3 when the job ends, and to the next machine from there.

- **It belongs to one project, pipeline, job, branch and machine image.** A branch with none starts with `main`'s. It can't change that one: it leaves its own.
- **A run with uncommitted changes, no branch, or no `origin` leaves none.** The first two can still start with one.
- **A job that failed leaves one too**, as what it compiled is still good. One that was stopped or lost doesn't.
- **One that hasn't changed isn't sent again.** A job with several sends all of them or none.
- **It starts again after 7 days**, as nothing takes old builds out of it.
- **A cache never fails a job.** If one is missing, damaged, too big, or takes over a minute to move, the job goes on without. The job's log says so, or else its size and how long it took.
- `pipe run --aws --no-cache` starts without, and leaves new ones.

The project and branch are what the caller says they are. That will do only while everyone who can submit a run is trusted.

### Checkpoints

A job that asks for a [checkpoint](writing-pipelines.md#files) has that folder saved to S3 as it runs. If its machine is lost, or it fails and is tried again, the next attempt starts with the last one saved. It has [worked on AWS](routing-eval.md#a-whole-run-that-lost-its-machine) for a machine that went without notice. With notice, it has been tested only against Moto.

- **It is saved** as often as the job asked, if anything has changed. It is also saved as soon as AWS gives notice that it is taking the machine back, or might, and again once the job has stopped.
- **A machine that goes without notice loses what was written since the last one.** A copy can also be from part way through a write. The job must cope with both.
- **It belongs to one job of one run.** A new run starts from nothing. Each attempt has its own, so a machine that was taken for lost can't replace what a later one saved.
- **One that can't be saved doesn't fail the job.** The last one stands, and the log says so. That is so if it is over 5 GB packed, or takes over a minute to send. While it is packed, it needs room on the disk for a copy.
- **If there is one and it can't be brought, that attempt counts as lost**, rather than doing hours of work again. If it came but is damaged, the job starts from nothing.

### What a job's code can reach

A job can read everything on its machine, so nothing there is worth much:

- The machine has no AWS credentials, and nothing can connect to it.
- Its start-up script holds a secret that takes that one job, once. The worker has used it before the job's code starts.
- The worker's own token reaches only that job's declared files, caches and checkpoint, its log and its result, and stops working when the attempt ends. Files move over links that last an hour.
- The token that Step Functions uses stays in the control plane.

A job can still use the internet, on ports 80 and 443.

### Not there yet

| What | For now |
|---|---|
| Containers | Refused when the run is submitted |
| Outputs over 5 GB, or kept over 365 days | The job fails, or is refused |
| Logs over 50 MB | The rest is dropped, and the log says so |

## Limits on spending

| Guard | Default |
|---|---|
| Jobs at once | 8, and 4 for one run |
| CPUs at once, counting the whole of each machine | 128 |
| Retries of a job | 5 for each reason |
| Longest job timeout | 30 hours |
| Stop everything | [`./install.sh --off`](#turning-it-off), until `--on` |
| Stop starting jobs | "Pause" on [the pages](#the-pages) or `POST /pause`, until "Resume" or `POST /resume` |
| Logs, sources and stored pipelines | Deleted after 30, 30 and 90 days |
| Caches | Deleted 14 days after a job last left one there, and never over 2 GB each |
| Checkpoints | Deleted after 7 days, and never over 5 GB each |
| Outputs | Deleted after 7, 14, 30, 90 or 365 days: the shortest that is at least what the job asked |

A budget only sends emails, and can be hours behind. Use the pause switch to stop spending. It does not stop jobs that have already started; [`pipe cancel`](#stopping-a-run) does. The budget covers the whole account, not just this platform.

With nothing running, expect one or two dollars a month: eleven alarms at about $0.10 each, $0.40 for each secret, of which the platform has up to three, and storage for two images. That is an estimate from US prices, not a bill. Machines are nearly all of the cost of anything more.

## Deploying

### The first time

This needs `rustup`, `zig`, `cargo-zigbuild`, and the `aws` and `gh` commands, both signed in. It asks for an email and a monthly amount, shows the account, and waits for a yes:

```bash
./install.sh
```

It sets everything up, then stores the role's name on GitHub as the secret `AWS_DEPLOY_ROLE`. That is the only secret, and it is not a key.

**Deploying starts two machines** the first time, and whenever [what is on the images](../crates/infrastructure/src/tools.sh) changes. Each builds an image and is then terminated.

AWS then emails a link that must be clicked before alarms arrive.

### After that

Every push to `main` deploys, once it passes the checks. The pipeline is in [`.pipe`](../.pipe/src/main.rs), and GitHub runs it, so a push can fix a platform that is broken. To deploy again without a push, start the `deploy` workflow by hand.

Run `./install.sh` again:

- **To change a setting**, such as `./install.sh --max-jobs 4`. Settings that are not given stay as they were. The pipeline uses the limits kept in `pipe-deployer`, and leaves the email and monthly amount as they are on the stacks.
- **After changing [`deployer.rs`](../crates/infrastructure/src/deployer.rs)**, which a new kind of AWS resource may need. The pipeline cannot change its own role. Do this before pushing, or the deployment fails.

This deploys what is in the working folder, with the same settings as the pipeline:

```bash
cargo run -p infrastructure -- deploy --account <account>
```

### Connecting it to GitHub

This makes a GitHub App of your own, for the repositories that you name. Give each with an option of its own:

```bash
cargo run -p infrastructure -- github --account <account> --repository <owner/name>
```

It prints an address to open. GitHub then asks you to approve the App, and where to install it. **GitHub's page starts with every repository chosen**, so change that to the ones you named. The command waits, and says what is wrong, until the App can see those and no others.

- The App can read code and pull requests, and write check results. It can't change code or settings.
- Its key goes straight to AWS Secrets Manager, and is never shown. GitHub signs its webhook with another secret, made each time that this is run. Each costs about $0.40 a month, whether it is used or not.
- Run it again to change the repositories, or with `--new` to replace an App that has been deleted.
- Deleting the platform deletes the key, and leaves the App on GitHub for you to delete.

### Runs started by a push

GitHub calls the platform's webhook, `POST /github`, when something is pushed or a pull request changes. The platform then asks GitHub for that repository's branches and open pull requests. Any that has a new commit starts the pipelines that are [triggered by it](writing-pipelines.md#starting-a-run). **It works on real GitHub** with a small private repository: a push to `main` and one to a pull request, on 26 December 2026.

- **A webhook that is lost only delays things.** GitHub doesn't send one again, so every repository is looked at every 5 minutes as well.
- **What is there when a repository is first seen starts nothing.** Only what comes after does.
- **Only the newest commit runs**, if there were several since the last look.
- **A pull request runs as it would be if merged**, as on GitHub Actions. One that conflicts starts nothing until that is mended. It isn't run again when only the branch it is for has moved.
- **Pull requests from forks are ignored**, as anyone can open one.
- **A pull request's run has no branch**, so it starts with `main`'s caches and leaves none.
- **The same commit on the same branch runs once.** Forcing a branch back to an earlier commit starts nothing.
- While the platform is paused, nothing starts. Afterwards the newest of each does.
- A pipeline that asks for `.git`, or has a parameter with no default, can't be started this way.

### Results on GitHub

Each job has a check on the commit, such as `ci / build`, that changes as the job goes. A pull request's say `(pull request)` after that. Another, `pipe`, says which pipelines were started, or why none could be. **The checks work on real GitHub.** So does running jobs again, which took 20 to 30 seconds from the press to the job running. **"Cancel" is untested there**: it has only been pressed on a stand-in for GitHub.

- **A job that failed shows the end of its log**, up to 60,000 characters. On a public repository, anyone can read that.
- A job that may fail, and does, is shown as neutral.
- **No run waits for GitHub.** What can't be shown is tried again each minute while the run is active, and then every 5 minutes.

| Press | What it does |
|---|---|
| **Cancel**, on a job | Stops that job only. Jobs that need it are skipped |
| **Run again**, on a job that failed or was cancelled | Runs it again, with the jobs before it that didn't succeed and those skipped after it |
| **Re-run**, GitHub's own | Runs all that didn't succeed on that commit. GitHub shows it only once every check is over |

- **Only someone who can push to the repository can do these.** The platform asks GitHub each time.
- One that the webhook misses is found within 5 minutes, in GitHub's record of what it sent.
- A job runs again in the same run, with the same source. What succeeded isn't run again. Its source is kept for 30 days. After that it can't be, and only the function's log says so.

### The pages

The platform's address, opened in a browser, shows what GitHub can't: every run, the queue, what is in use, how a run's jobs depend on each other, and logs as they are printed. Signing in works on the real GitHub. **What a run looks like while it goes has been tested only against Moto.**

This says who may use them, by their names on GitHub:

```bash
cargo run -p infrastructure -- web --account <account> --operator <name> --person <name>
```

| Option | They may |
|---|---|
| `--person` | Look, at everything |
| `--operator` | Also start pipelines, cancel, run again, pause and resume. **What they start runs on machines that you pay for** |

The first time, it asks for two things that GitHub lets only the App's owner do. It prints the address of the page to do them on: set the App's callback URL, which GitHub may call a redirect URI, and generate a client secret. Copy the secret before leaving the page, as GitHub shows all of it only once, and paste it when asked. The command checks it with GitHub before keeping it. It goes straight to AWS Secrets Manager, but stays on your screen until you clear the terminal. Keeping it costs about $0.40 a month.

- **People are kept by GitHub's number for them**, as a name can be given up and taken by someone else.
- **To add or remove someone, run it again** and name everyone, each with their option. It takes effect within a minute, also for someone who is signed in.
- **Everyone on the list sees every run and log**, whichever repository it's from. Someone who can't read a private repository on GitHub can read its logs here.
- Signing in lasts 12 hours. GitHub says only who someone is, and what it gives us for that is not kept.
- **The function behind the pages can only read.** It can't start a machine, change a run, or read the App's key or any source. It passes what an operator presses to functions that nobody outside can call, and those look again at whether it can be done.
- **Another site can't press a button for you.** Every form has a code in it that is only good with your own sign-in.
- They have no scripts. A page about something still going asks for itself again every 5 seconds.
- Runs from before the pages were added aren't in the list.

### Starting a pipeline by hand

An operator chooses "Start a pipeline", a repository and a branch. The platform asks GitHub for that branch's newest commit, and shows the pipelines there that call [`on_request`](writing-pipelines.md), each with its parameters. If nobody has asked about that `.pipe` before, a machine works them out first, which takes a minute or so.

- It runs the commit that was shown, even if the branch has moved since. The choice is good for a day.
- The repository's [settings](#what-a-repository-may-do) hold here too, and nothing starts in one that is turned off.
- Pressing twice with the same parameters starts one run. To start another, choose the branch again.
- The result is shown on that commit on GitHub, as for a push.

**This has been tested only against Moto and a stand-in for GitHub.**

### Who can call the webhook

Anyone on the internet can, so it believes only what GitHub has signed. The function behind it can read the secret that GitHub signs with, and add to one queue. It can't read the App's key, the table or any file. API Gateway passes on 10 calls a second at most, apart from the calls that machines make.

### What a repository may do

Anyone who can push to a repository can use whatever it is allowed here, so each has limits of its own as well as the platform's:

```bash
cargo run -p infrastructure -- repository --account <account> <owner/name> --max-cpus 32 --leave-out ci.mac-app
```

That prints the settings, after any change. What isn't given stays as it was.

| Setting | At first |
|---|---|
| `--max-jobs`, at once | 4 |
| `--max-cpus`, at once, so also the most that one job can have | 16 |
| `--max-job-hours`, the longest timeout | 2 |
| `--leave-out`, a job that isn't to run here | None. Jobs that need it are skipped |
| `--off` and `--on` | On |

- A pipeline with a job over the limits isn't started at all.
- A job that waits for its repository's limit holds up nobody else, and starts within a minute of there being room.
- Working out pipelines doesn't count towards these.

### Secrets for jobs

A [job that names a secret](writing-pipelines.md#values) gets its value from AWS Secrets Manager. Each repository has its own. To give one, or a new value for it:

```bash
cargo run -p infrastructure -- secret --account <account> <owner/name> --set deploy-token
```

It asks for the value, which can be seen as you type it. For one with several lines, or to keep it off the screen, add `< file`. With no option it names the secrets there are, and `--remove` removes one, which AWS can restore for 30 days. Each costs about $0.40 a month.

- **Only runs that GitHub started for the default branch get any**: a push to it, or a [start by hand](#starting-a-pipeline-by-hand) on it. In a run for a pull request or another branch, or from `pipe run --aws`, a job that asks for one fails before it has a machine.
- **So anyone who can push to the default branch can use them.** Protect that branch if that is too many people.
- **A machine is given only what its own job names**, once, as it takes the job. The worker keeps them in memory, and only the commands that name one get it.
- Of the platform's functions, only the one that answers machines can read them.
- **In logs each line of a secret is shown as `***`.** That is for accidents. A job that writes one in another form, such as Base64, or puts it in an output, cache or checkpoint, does show it.
- A job whose secret nobody has given fails, and says which. That takes a machine.
- Deleting the platform removes them too.

**This has been tested only against Moto.**

### Which pipelines a commit has

A function called `Github` answers this, for a repository that the App is installed on. Nothing on the internet can call it. The platform asks it by itself. To ask by hand:

```bash
aws lambda invoke --function-name <its name> --cli-binary-format raw-in-base64-out --payload '{"repository":"owner/name","commit":"<full commit ID>"}' /dev/stdout
```

The first time, a machine builds and runs the commit's `.pipe`, as a run called `evaluate-pipe`. The answer is `waiting`, with the run, until that ends. Ask again for the pipelines, or for what is wrong with them. **This has been tested only against Moto.**

- **The machine gets `.pipe` and nothing else**: not the rest of the source, nor any credential. So `.pipe` must not use a path outside itself. It must name `pipeline-api` by a commit of this repository, and have its own `Cargo.lock`. A toolchain file must be in `.pipe` too.
- **The answer is kept for 90 days**, and used for every commit with the same `.pipe`, unless the machine image changes. So most commits need no machine.
- **It runs twice**, and fails if the two differ.
- **If it doesn't build or run, that stands for the commit**, until someone presses "Run again" on its `pipe` check. A lost machine is replaced up to three times.
- **What it says is checked again**, as any run that is submitted is.
- Files that `.gitattributes` marks `export-ignore` are missing, as GitHub leaves them out.

### What the pipeline can do

- GitHub proves which repository and branch a job is from, and AWS gives it the role for two hours. Only `main` can have it, and only the `deploy` job can ask.
- That role uploads programs and asks CloudFormation to change the other four stacks. CloudFormation makes the changes with a role of its own.
- Every role in those stacks has a boundary that leaves out IAM. So the pipeline cannot make a role that is an administrator.

Anyone who can push to `main` can still change or delete the platform, and run code as its functions.

### Turning it off

```bash
./install.sh --off
```

Nothing in the platform runs after that, whatever is pushed, pressed or asked for: AWS refuses every call to its functions, and its timers and queues are stopped. The pages and the API answer only with an error. Runs, settings, images and secrets are kept, and so are the few dollars a month that they cost.

- **It stays off** through later deployments and other changes of settings, until `./install.sh --on`.
- It refuses while a job has a machine. Cancel its run first.
- A push to `main` of this repository still deploys, and the platform is still off after it.
- What was pushed to a connected repository meanwhile is found once it's on. The newest commit of each branch then runs.
- If it was paused too, it still is once it's on.

### Deleting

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

`--jobs` runs only some jobs, and those they wait for. The platform refuses a run with a job it can't do, so eCad's checks, which have a Mac job, need it:

```bash
pipe run ecad-ci --aws <url> --jobs core-x86,core-arm
```

This sends the project's working files, less those that Git ignores, then shows the logs until the run ends. The run goes on if the command stops. It uses the credentials of the `aws` command, which need the `Submitter` policy in `pipe-control`. That allows starting, reading and stopping runs, but not pausing.

The API behind it, where every request must be signed:

| Request | What it does |
|---|---|
| `POST /sources` | Gives a link to upload the source to. The body has its `sha256` |
| `GET /runs` | Lists 50 runs, the newest first, and a `next` to give as `after` for more |
| `POST /runs` | Starts a run. The body has `idempotency_key`, `pipeline` (from `pipe ir`), `commit`, and optionally `branch`, `source` (its SHA-256) and `parameters` |
| `GET /runs/<run>` | Shows a run and its jobs, and what it is waiting for or was cancelled by |
| `POST /runs/<run>/cancel` | Asks for a run to stop. It has stopped when its status is no longer `active` |
| `GET /runs/<run>/jobs/<job>/logs` | Shows what a job printed, from `after` if given |
| `GET /runs/<run>/jobs/<job>/outputs/<output>` | Gives a link to an output |
| `POST /pause`, `POST /resume` | Stops and restarts the starting of jobs |

Sending the same request twice gives the same run. Using a key again for something else is refused.

## Testing

`cargo test` covers the templates. The rest needs a new Moto server each time, started with `moto_server -p 5555`:

```bash
PIPE_TEST_AWS=http://127.0.0.1:5555 cargo test --workspace -- --include-ignored
```

GitHub runs these too, for each pull request and before each deployment, which waits for them to pass. It leaves out the two tests whose names start with `installing`, as they build every program for AWS. The version of Moto and all it needs are pinned in [`test-tools.txt`](../.pipe/test-tools.txt), which says how to make it again.

[One set of tests](../crates/worker/tests/parity.rs) runs the same pipelines locally and through the AWS code, and fails if anything differs: how each job and the run ended and why, what was printed, or the files in the outputs. Add a pipeline there when changing what one means.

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

## What the first machines showed

Also on 25 December 2026, with every job on Spot:

| What | Result |
|---|---|
| Small jobs on ARM and x86, passing files from one to the other | Worked. Logs and outputs were fetched through the API |
| Dispatched to first command, first Ubuntu Minimal image | 41 to 62 seconds |
| The same, with package updates and AWS's agent off | 24 to 26 seconds, from only five jobs |
| Worker killed | Noticed after about 3 minutes of silence, then worked on a new machine |
| Network cut | Noticed, and the machine terminated, after just under 4 minutes. Then worked on a new machine |
| State machine stopped by hand | Recorded as failed, and the machine told to stop, within about 7 seconds |
| Job over its time limit | Stopped at 20 seconds, as asked |
| AWS took a machine back, by chance | Reported 3 seconds after AWS's own record of it. That job had no retries |
| Cold build, tests and clippy of eCad's core, 4 ARM CPUs | 4 minutes 4 seconds in all, 46 of them starting. Under a cent for the machine |

Fetching, building and clippy were 43% of the eCad job. A cache would save only part of that, so it can wait. It ran once.

A job's code found no AWS credentials. With its start-up secret it could not register, get files or finish a job, and it could not use the API. It did not try to read another job's files: only the tests against Moto cover that.

Afterwards no machine or disk was left, nothing was counted as in use, and no function had logged an error.

Three faults showed only on AWS, and are fixed:

- API Gateway encodes a body that does not say it is JSON, so no worker could register.
- Step Functions calls a missed heartbeat `States.Timeout`, so a lost machine was not tried again.
- The `pipe-control` template had grown past the 51,200 bytes that CloudFormation takes directly. It now goes through the bucket.

### eCad's core tests on both processors

On 26 December 2026, `pipe run ecad-ci --aws <url> --jobs core-x86,core-arm` ran eCad's commit `e176e21`. Both jobs passed first time, on Spot:

| | `core-arm` | `core-x86` |
|---|---|---|
| Machine | `m8g.xlarge` | `m7i-flex.xlarge` |
| Dispatched to started | 21 seconds | 31 seconds |
| Dispatched to ended | 3 min 39 s | 3 min 33 s |

No machine or disk was left, nothing was counted as in use, and the run had left its group.

### Runs in a group

Also on 26 December 2026, five short runs in two groups, on `c8g.large` Spot machines:

| What | Result |
|---|---|
| Two runs taking turns | The second waited 47 seconds, and started its job in the second that the first ended |
| A run with a job going, when a newer one came | The job was told to stop 22 seconds later, had 2 seconds to tidy up, and ended as cancelled. Its `always` job did not run |
| A run that was waiting, when a newer one came | Cancelled within about a second, without a machine |
| The newest | Started its job within a second of the last one ending, and succeeded |

Nothing was left running or counted as in use. Not tried on AWS: cancelling a job whose machine is still starting.

### Stopping one by hand

The same day, `pipe cancel` stopped a run whose job was working, on a `c8g.large` Spot machine. The job was told 14 seconds later and had 2 seconds to tidy up. The command came back after 19 seconds, with the run cancelled and its `always` job not run. The machine was terminated, and nothing was counted as in use. Cancelling it again changed nothing.

### Testing a lost network

To cut a network in a test, use a network ACL. Changing the security group leaves open connections working.

Not checked: falling back to On-Demand, and that alarm and budget emails arrive.
