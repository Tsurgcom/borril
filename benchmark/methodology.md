# How the fleet benchmark works

This describes the measurements in [results.md](results.md) and how to repeat them.

## Setup

- **Machine.** Intel Core i7-14700F, 15.4 GiB RAM, Arch Linux. Each fleet ran in a cgroup with 3,584 MiB, no swap and two efficiency cores. That stands in for a server with 2 shared vCPUs and 4 GB, less what its system uses. A rented server may have slower vCPUs, and its disk certainly differs.
- **Model.** [`sim_model`](../crates/borril-eval/examples/sim_model.rs) serves the OpenAI Responses API outside the cgroup, on other cores. No real model is called.
- **Versions.** Codex 0.179.0, OpenCode 2.0.31, Pi and Pi Durable 1.11.0, microsandbox 0.8.7, Node.js 26.13.1, bubblewrap 0.13.1.

## Workload

Each agent sends a message, waits for the answer and sends the next one. One turn is four model calls: three ask for a shell command and the last one answers. The commands really run. They write and list a notes file, search it, and do some arithmetic in `awk`.

The simulator behaves like a hosted model:

| Behaviour | Value |
| --- | --- |
| Wait before the first token | random, 0.9 s median |
| Streaming speed | about 60 tokens per second, with reasoning |
| Rate limits (429) | 1% of requests |
| Server errors (503) | 0.3% |
| Stalled streams | 0.5% |
| Dropped streams | 0.2% |

Each harness handles these faults with its own retries. A turn counts as failed only when the harness gives up.

## How each harness ran

| Rows | Setup | Isolation of commands |
| --- | --- | --- |
| `borril-*`, `interactive-*`, `chat-*` | One [`fleet_host`](../crates/borril-plugins/examples/fleet_host.rs) process with SQLite. `interactive` pauses 60 s on average between turns and `chat` uses no tools. | One bubblewrap sandbox per command, one workspace per agent |
| `codex-1`, `opencode-1`, `pi-1` | One command-line process per turn, resuming the agent's session | None |
| `codex-server-*` | One `codex app-server` shared by all agents | None |
| `pi-durable-*` | One Node.js process with SQLite, shared by all agents | None |
| `codex-microvm-*` | One microsandbox VM per agent with 1 vCPU and 512 MiB, Codex inside | A VM per agent |

This machine's `/etc/profile.d` adds about 17 ms to every login shell. `run.py` hides it from every harness outside a VM, which matches a plain Debian server. The VMs run Debian.

## What is measured

- **Memory** is the peak of the cgroup's anonymous memory plus the peak of its kernel memory. It covers sandboxes and VMs. The Python driver of the other harnesses, about 13 MiB, is subtracted. Page cache is left out because the kernel can reclaim it.
- **CPU per turn** is all CPU time used in the cgroup, start-up included, divided by finished turns.
- **Median turn** is the time from sending a message to its final answer. About 14 s of it is the simulated model.

## Files

| File | Holds |
| --- | --- |
| [`run.py`](run.py) | The command to run |
| [`rows.py`](rows.py) | Each row's harness, number of agents and duration |
| [`harnesses.py`](harnesses.py) | Where each harness is installed and how a fleet of it starts |
| [`measure.py`](measure.py) | One row's run in its own cgroup |
| [`report.py`](report.py) | The derived figures and the table |
| [`harness/`](harness/) | The cgroup runner, the drivers of the other harnesses and the daemon tests |

## Run it

You need Linux with cgroups v2 and a systemd user session, plus Rust, Python 3.10 or later and `bwrap`.

```sh
python3 benchmark/run.py --rows borril-1 borril-10 borril-100 borril-1000
python3 benchmark/run.py
```

The first command runs only Borril. The second runs every row, one at a time, in about 25 minutes, and skips harnesses that are not installed. By default a fleet gets the last two CPUs and the simulator the rest. Set `--slots` and `--sim-cpus` to choose others.

The other harnesses are expected here:

- **Codex, OpenCode and Pi:** `/usr/lib/openai-codex/bin/codex`, `/usr/bin/opencode` and `/usr/bin/pi`. They get an empty home directory and a dummy key.
- **Pi Durable:** `npm install --ignore-scripts @earendil-works/pi-durable@1.11.0 @earendil-works/pi-coding-agent@1.11.0` in `target/bench-js`.
- **Codex in microsandbox:** microsandbox installed in `target/bench-msb`, with an image named `borril-bench/codex:0.179.0`. Build the image from `python:3.12-slim-bookworm` with Codex at `/usr/local/bin/codex`, and `/root/.codex/config.toml` set like `CONFIG` in [`agent_fleet.py`](harness/agent_fleet.py). Load it with `docker save … | msb load`. Stopped VMs stay in `target/bench-msb` until you remove them.

The daemon tests need `target/release/borrild`. They cover bursts and recovery after `SIGKILL`:

```sh
cargo build --release -p borrild
uv run --project sdk/python python benchmark/harness/burst.py poll 1000 --cpus 0,2,4,6
uv run --project sdk/python python benchmark/harness/burst.py kill 100 --cpus 0,2,4,6
```

The hibernation figures come from the [`scale_sweep`](../crates/borril-eval/examples/scale_sweep.rs) example, run as `full <scratch directory> idle`.

## Limits of the measurements

- **Single runs.** Each fleet row is one run, and up to four fleets ran at once on separate cores. Two runs at 800 agents gave medians of 15.3 and 17.1 s. A repeat of 100 agents on the Codex app-server used 187 ms of CPU per turn instead of 261.
- **Few turns for one agent.** Those rows have four or five turns each. They were repeated once or twice, and their CPU is given as a range.
- **Earlier builds.** The 1,400-agent row and the hibernation figures came just before the final build, which changed only the benchmark host.
- **No TLS.** The simulator speaks plain HTTP. Real providers add encryption cost to every harness.
- **Different products.** Isolation, features and durability are not equal. See [What the comparison leaves out](results.md#what-the-comparison-leaves-out).
