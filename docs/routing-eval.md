# eCad's routing eval on AWS

Two pipelines in [`examples/ecad`](../examples/ecad/.pipe/src/main.rs) route eCad's corpus of real boards. The large one has run to the end on AWS twice, [once left alone](#a-whole-run) and [once losing its machine](#a-whole-run-that-lost-its-machine). Every routing was the same as before, both times. The small one has not been tried.

| Pipeline | Machine | Boards at once | What it's for |
|---|---|---|---|
| `ecad-routing-eval` | `c8g.24xlarge`, 96 CPUs | 64 | The same as the saved runs, so results and times can be compared |
| `ecad-routing-eval-small` | `c8g.12xlarge`, 48 CPUs | 48 | Costing less |

## What a `core` run should cost

Spot prices are Melbourne's on 25 December 2026, from the cheapest zone to the dearest.

| | 96 CPUs | 48 CPUs |
|---|---|---|
| Routing | 26.4 minutes | 28.0 minutes |
| With about 4 minutes to start, build and stop | 30 minutes | 32 minutes |
| Spot, an hour | $0.63 to $0.71 | $0.38 to $0.62 |
| **Spot, a run** | **$0.32 to $0.36** | **$0.20 to $0.33** |
| On-Demand, a run | $2.52 | $1.33 |
| The most it can cost: three tries of 3 hours, On-Demand | $45 | $22 |

- **The routing times are a replay** of each board's time in the saved run `core4`, in the order that `ecad-eval` starts them. For 64 at once it gives 26.4 minutes, and the real run took 26.3. It assumes that a board takes no longer on a full machine, which the 96-CPU runs never were.
- **The 4 minutes were a guess.** On 96 CPUs [it took 3](#a-whole-run). It may be longer on 48.
- **48 CPUs should be about 6% slower**, inside the 10% that the plan allows. With 32 at once it would be 28% slower.
- **The platform doesn't look for the cheapest zone.** It starts with one picked from the run's name.
- **It uses On-Demand if there is no Spot machine**, at up to eight times the price. A job can't ask for Spot only.
- **A run that loses its machine goes on from what it last saved**, at most 5 minutes before, and builds eCad again first. In [the one tried](#a-whole-run-that-lost-its-machine), that took 7 minutes from losing the machine to routing again.

The pipelines used to allow six tries of 30 hours. At On-Demand prices that is nearly $900.

## A whole run

On 26 December 2026 `ecad-routing-eval` ran on one Spot `c8g.24xlarge`, and was left alone.

| | This run | `core4`, through `eval_ec2.sh` |
|---|---|---|
| Routings the same, by the hash of their copper | **249 of 249** | |
| Killed at 25 minutes | 11 | The same 11 |
| Routing | **26 min 17 s** | 26 min 16 s |
| From asking for the machine to ending it | 29 min 22 s | Not recorded |
| Cost of the machine | **$0.36**, at $0.7335 an hour | Not recorded |

- **The time target is met.** It allows 10% more than the baseline.
- **The cost target is not.** It asks for less than the baseline, and this is the same machine for the same time. Neither this nor the script picks a cheaper size. The way to meet it is `ecad-routing-eval-small`, which should cost about half as much at the cheapest price.
- **It was in the dearest zone.** The cheapest was 8% less.
- **249 of the 260 were done after 21 minutes.** The last 5 were spent on the 11 that are killed.

It had the same two changes to `core4`'s commit as the run below.

## A whole run that lost its machine

On 26 December 2026 `ecad-routing-eval` ran on Spot, and its machine was terminated by hand, without notice, 5 seconds after the first [checkpoint](aws.md#checkpoints) was saved. The run then finished by itself.

| | |
|---|---|
| Routings the same as `core4`'s, by the hash of their copper | **249 of 249**. The other 11 were killed at 25 minutes, and are the 11 that `core4` killed |
| Saved when the machine went | 217 of 260, in 6.3 MB |
| Routed again | One that ended after the checkpoint, and those that were still going |
| Until another machine was asked for | 4 min 17 s, nearly all of it waiting for the first to answer |
| Until it was routing again | 7 min 4 s, of which building eCad was 1 min 57 s |
| Saving or bringing a checkpoint | About 0.2 s |
| Time in all, from dispatched to ended | 38 minutes |
| Both machines, `c8g.24xlarge` in the dearest zone | About $0.41, from their hours and the Spot price |

- **It was `core4`'s commit with two changes:** the compiler pinned to that of 21 December, and eCad's later fix for resuming after a line that was cut short. No line was, this time.
- **Each board took as long as in `core4`**: 0.2% more in all, over the 249.
- **AWS did not take the machine back itself**, so what happens on its notice is tested only against Moto.

## What a partial run showed

On 25 December 2026 `ecad-routing-eval` ran on a Spot `c8g.24xlarge` with `core4`'s commit and compiler. It was stopped by hand after 7 minutes of routing, as routing every board wasn't needed.

| | This run | `core4` |
|---|---|---|
| Routings finished | 241 of 260 | 249, and 11 killed at 25 minutes |
| Finished ones that are the same | **241 of 241** | |
| 90% done after | 5 min 45 s | 5 min 44 s |
| From sending the run to the first routing | 3 min 3 s, of which building took 1 min 56 s | Not recorded |
| Machine | About $0.12, for 10 minutes | Not recorded |

- **"The same" is from the log:** nets routed, problems at the gate, length, vias and steps. The hashes of the copper were lost with the machine, as a job that is stopped sends no outputs. [The later run](#a-whole-run-that-lost-its-machine) has them.
- **Not shown by this one:** the 19 that were still going, of which `core4` had killed 11, the time and cost of a whole run, and anything about 48 CPUs.

## How to tell if it matches

Compare with `core4`, which ran from a clean commit, `1b3c2e4b`. Each line of its results has a hash of the copper that was laid, so boards can be compared exactly. `ecad-eval compare` shows the rest.

- Run that commit, not the newest: routing has changed since.
- It asks for the newest nightly Rust, and `core4` was built with that of 21 December. Pin `nightly-2026-12-22`, or a new compiler could change a board.
- Its 11 routings killed after 25 minutes have no hash. They should be killed again.
