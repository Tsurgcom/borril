# How the fleet benchmark works

This describes the measurements in [results.md](results.md) and how to repeat them.

## Setup

- **Machine.** Intel Core i7-14700F, 15.4 GiB RAM, Arch Linux. Each fleet ran in a cgroup with 3,584 MiB, no swap and two efficiency cores. That stands in for a server with 2 shared vCPUs and 4 GB, less what its system uses. A rented server may have slower vCPUs, and its disk certainly differs.
- **Model.** [`sim_model`](../crates/borril-eval/examples/sim_model.rs) serves the OpenAI Responses API outside the cgroup, on other cores. No real model is called.
- **Versions.** Codex 0.179.0, OpenCode 2.6.6, Pi and Pi Durable 1.11.0, fx 0.0.21, eve 1.24.0, microsandbox 0.8.7, Node.js 26.13.1, bubblewrap 0.13.1.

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

## Long conversations

The `context` suite gives every agent a history of 100,000, 250,000 or 500,000 tokens and then measures normal turns.

1. The driver asks for `Write 25000 tokens of notes.` and the simulator answers with a text of that size at once. This repeats until the history has the wanted size. Asking for one huge message instead would hit command-line limits.
2. Then the usual workload runs for 45 seconds. Only those turns count.

Every harness gets a raised context window, so that it holds the history instead of compacting it: 1,050,000 tokens, or 872,000 for Codex, which caps it. Codex uses `gpt-6.2-sol` here because `gpt-5.3-codex` does not allow more than 272,000. That model has a shorter prompt, so its CPU figures are not comparable with the Codex rows of the `fleet` suite.

| Borril rows | Setting |
| --- | --- |
| `borril-*` | Continues the previous response, so a call sends only what is new. The default with OpenAI. |
| `borril-resend-*` | Sends the whole history with every call |
| `borril-cold-*` | Resends, and hibernates between turns, with pauses of 5 s on average |
| `borril-small-*` | Resends, with a history of 1,000-token messages instead of 25,000 |
| `borril-default-*` | Default window and compaction. Measured when the default window was 128,000 tokens, which compacted at 111,616. |

`eve` stores its messages with the provider, as the AI SDK does by default, and sends a reference to each one. The simulator looks the references up, so they count towards the context. `fx` sends the whole history.

The simulator counts four bytes as a token. `requests.jsonl` shows the size of each call, which is how to check that a harness really held its history.

## How each harness ran

| Rows | Setup | Isolation of commands |
| --- | --- | --- |
| `borril-*`, `interactive-*`, `chat-*` | One [`fleet_host`](../crates/borril-plugins/examples/fleet_host.rs) process with SQLite. `interactive` pauses 60 s on average between turns and `chat` uses no tools. | One bubblewrap sandbox per command, one workspace per agent |
| `codex-1`, `opencode-1`, `pi-1`, `fx-*` | One command-line process per turn, resuming the agent's session | None |
| `codex-server-*` | One `codex app-server` shared by all agents | None |
| `pi-durable-*` | One Node.js process with SQLite, shared by all agents | None |
| `eve-*` | One production build served by `eve start`, shared by all agents, with its default SQLite storage | None: `HostSandbox`, with one directory per agent |
| `codex-microvm-*` | One microsandbox VM per agent with 1 vCPU and 512 MiB, Codex inside | A VM per agent |

This machine's `/etc/profile.d` adds about 17 ms to every login shell. `run.py` hides it from every harness outside a VM, which matches a plain Debian server. The VMs run Debian.

## What is recorded

Each run of `run.py` writes a new folder, `benchmark/.results/<UTC time>/`, which Git ignores. Values are not rounded. Times are Unix time in milliseconds and memory is in bytes.

| File | Holds |
| --- | --- |
| `environment.json` | Processor, memory, kernel, commit, uncommitted files, checksums of the binaries, versions, arguments |
| `summary.json` | The results and derived figures of every row |
| `tables.md` | The printed tables |
| `<row>/run.json` | The exact command, limits and start time |
| `<row>/samples.jsonl` | Memory by kind and CPU counters of the cgroup, every 0.1 s |
| `<row>/turns.jsonl` | Every turn: agent, start, end and failure |
| `<row>/requests.jsonl` | Every model call: start, end, bytes, context size and outcome |
| `<row>/result.json`, `stdout.txt`, `stderr.txt` | What the fleet reported |

`report.py` works the figures out from these files.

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
| [`environment.py`](environment.py) | The machine, commit, checksums and versions |
| [`harness/`](harness/) | The cgroup runner, the drivers of the other harnesses and the daemon tests |

## Run it

You need Linux with cgroups v2 and a systemd user session, plus Rust, Python 3.10 or later and `bwrap`.

```sh
python3 benchmark/run.py --rows borril-1 borril-10 borril-100 borril-1000
python3 benchmark/run.py
```

The first command runs only Borril. The second runs every row of both suites, one at a time, in about an hour and a half, and skips harnesses that are not installed. By default a fleet gets the last two CPUs and the simulator the rest. Set `--slots` and `--sim-cpus` to choose others. `--suite context` or `--suite fleet` runs one suite.

Run rows of 800 agents or more alone. Two fleets of over 1,000 agents side by side slowed each other from 18 to 33 s per turn, although they had separate cores.

The other harnesses are expected here:

- **Codex, OpenCode and Pi:** `/usr/lib/openai-codex/bin/codex`, `/usr/bin/opencode` and `/usr/bin/pi`. They get an empty home directory and a dummy key.
- **Pi Durable:** `npm install --ignore-scripts @earendil-works/pi-durable@1.11.0 @earendil-works/pi-coding-agent@1.11.0` in `target/bench-js`.
- **fx:** the `fx-linux-x86_64` archive of [release 0.0.21](https://github.com/vercel-labs/fx/releases/tag/v0.0.21), unpacked in `target/bench-fx/bin`. The npm package called `fx` is a different program.
- **eve:** a copy of [`harness/eve_app`](harness/eve_app/) in `target/bench-eve`, then `npm install --ignore-scripts` and `node node_modules/eve/bin/eve.js build` there.
- **Codex in microsandbox:** microsandbox installed in `target/bench-msb`, with an image named `borril-bench/codex:0.179.0`. Build the image from `python:3.12-slim-bookworm` with Codex at `/usr/local/bin/codex`, and `/root/.codex/config.toml` set like `CONFIG` in [`agent_fleet.py`](harness/agent_fleet.py). Load it with `docker save … | msb load`. Stopped VMs stay in `target/bench-msb` until you remove them.

The daemon tests need `target/release/borrild`. They cover bursts and recovery after `SIGKILL`:

```sh
cargo build --release -p borrild
uv run --project sdk/python python benchmark/harness/burst.py poll 1000 --cpus 0,2,4,6
uv run --project sdk/python python benchmark/harness/burst.py kill 100 --cpus 0,2,4,6
```

The hibernation figures come from the [`scale_sweep`](../crates/borril-eval/examples/scale_sweep.rs) example, run as `full <scratch directory> idle`.

## Limits of the measurements

- **Single runs.** Most rows with several agents are one run, and up to five rows ran at once on separate cores. The rows with 200, 400, 1,000 and 1,400 agents ran alone. Earlier runs at 800 agents gave medians of 15.3 and 17.1 s, against 15.6 s here. The rows of other harnesses from 10 agents up, except at 100, all ran alone; Pi Durable at 400, 800 and 1,000 ran twice, and its peak memory at 800 differed by 20% between the runs.
- **Where a harness stops.** A fleet counts as overloaded when its median turn is longer than the time its workload runs. Above that most agents cannot finish a turn, so the figures describe a queue rather than a fleet. Overloaded rows are recorded in [`measurements.json`](measurements.json) but not drawn as points, and no point is drawn between measured fleets. Above 100 agents the fleet sizes are 200, 400, 800, 1,000 and 1,400, and each harness ran upward until its first overloaded size.
- **Few turns for one agent.** Those rows have four or five turns each. In the `fleet` suite they were repeated and are given as a range.
- **Large messages.** Only Borril was measured with a history of small messages, which costs more to process.
- **Earlier build.** The hibernation figures came from a build whose benchmark host differed.
- **No TLS.** The simulator speaks plain HTTP. Real providers add encryption cost to every harness.
- **Different products.** Isolation, features and durability are not equal. See [What the comparison leaves out](results.md#what-the-comparison-leaves-out).
