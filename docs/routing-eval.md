# eCad's routing eval on AWS

Two pipelines in [`examples/ecad`](../examples/ecad/.pipe/src/main.rs) route eCad's corpus of real boards. **Neither has run on AWS yet.** The times and costs here are estimates.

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
- **The 4 minutes are a guess**, from a smaller eCad build that was measured.
- **48 CPUs should be about 6% slower**, inside the 10% that the plan allows. With 32 at once it would be 28% slower.
- **The platform doesn't look for the cheapest zone.** It starts with one picked from the run's name.
- **It uses On-Demand if there is no Spot machine**, at up to eight times the price. A job can't ask for Spot only.
- **A run that loses its machine starts again**, as checkpoints are ignored for now. That could cost as much again.

The pipelines used to allow six tries of 30 hours. At On-Demand prices that is nearly $900.

## How to tell if it matches

Compare with `core4`, which ran from a clean commit, `1b3c2e4b`. Each line of its results has a hash of the copper that was laid, so boards can be compared exactly. `ecad-eval compare` shows the rest.

- Run that commit, not the newest: routing has changed since.
- It asks for the newest nightly Rust, and `core4` was built with that of 21 December. Pin it, or a new compiler could change a board.
- Its 11 routings killed after 25 minutes have no hash. They should be killed again.
