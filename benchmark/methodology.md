# How the fleet benchmark works

This describes the measurements in [results.md](results.md) and how to repeat them.

## Setup

- **Machine.** Intel Core i7-14700F, 15.4 GiB RAM, Arch Linux. Each fleet ran in a cgroup with 3,584 MiB, no swap and four efficiency cores. That stands in for a server with 4 vCPUs and 4 GB, less what its system uses. A rented server may have slower vCPUs, and its disk certainly differs.
- **Model.** [`sim_model`](../crates/borril-eval/examples/sim_model.rs) serves the OpenAI Responses API outside the cgroup, on the performance cores. No real model is called.
- **One at a time.** Rows never overlap, and every row uses the same four cores, 24 to 27. They share one cluster and one kind of core, without hyperthreading. `run.py` refuses a set of cores of different kinds. Builds and tests on the machine waited for the row to end.
- **Versions.** Codex 0.179.0, OpenCode 2.6.7, Pi 1.10.0, Pi Durable 1.11.0, fx 0.0.21, eve 1.24.0, microsandbox 0.8.7, Node.js 26.13.1, bubblewrap 0.13.1.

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
| `borril-default-*` | Default window of 400,000 tokens, compacted at 128,000 |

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
| `*-microvm-*` | One microsandbox VM per agent with 1 vCPU and up to 512 MiB, the harness inside. Pi Durable and eve run their server in each VM. `fx` accepts plain HTTP only on localhost, so its VM forwards a port with `socat`. | A VM per agent |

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

- **Memory** is the peak of the cgroup's anonymous memory plus the peak of its kernel memory, up to the moment the fleet has finished three turns per agent. Agents hold more history with every turn, so memory only compares after the same amount of work. In the `context` suite, and in the row with pauses, it is the peak of the whole run. It covers sandboxes and VMs. The Python driver of the other harnesses, about 13 MiB, is subtracted. Page cache is left out because the kernel can reclaim it.
- **CPU per turn** is all CPU time used in the cgroup, start-up included, divided by finished turns.
- **Median turn** is the time from sending a message to its final answer. About 14 s of it is the simulated model. A fleet keeps up while its median turn takes at most 29 s, twice an unloaded one.

## Files

| File | Holds |
| --- | --- |
| [`run.py`](run.py) | The command to run |
| [`rows.py`](rows.py) | Each row's harness, number of agents and duration |
| [`cores.py`](cores.py) | The CPU cores of the fleet and of the simulated model |
| [`microvm_images.py`](microvm_images.py) | Builds the images of the microVM rows |
| [`microvm_limit.py`](microvm_limit.py) | Finds how many microVMs fit |
| [`harnesses.py`](harnesses.py) | Where each harness is installed and how a fleet of it starts |
| [`measure.py`](measure.py) | One row's run in its own cgroup |
| [`report.py`](report.py) | The derived figures and the table |
| [`environment.py`](environment.py) | The machine, commit, checksums and versions |
| [`harness/`](harness/) | The cgroup runner, the drivers of the other harnesses and the daemon tests |

## Run it

You need Linux with cgroups v2 and a systemd user session, plus Rust, Python 3.10 or later and `bwrap`.

```sh
python3 benchmark/run.py --rows borril-1 borril-10 borril-100
python3 benchmark/run.py
```

The first command runs only Borril. The second runs every row of both suites and skips harnesses that are not installed. `--suite context` or `--suite fleet` runs one suite. By default the fleet gets the last four cores of one kind and the simulator the other kind; `--cpus` and `--sim-cpus` choose others.

The other harnesses are expected here:

- **Codex, OpenCode and Pi:** `/usr/lib/openai-codex/bin/codex`, `/usr/bin/opencode` and `/usr/bin/pi`. They get an empty home directory and a dummy key.
- **Pi Durable:** `npm install --ignore-scripts @earendil-works/pi-durable@1.11.0 @earendil-works/pi-coding-agent@1.11.0` in `target/bench-js`.
- **fx:** the `fx-linux-x86_64` archive of [release 0.0.21](https://github.com/vercel-labs/fx/releases/tag/v0.0.21), unpacked in `target/bench-fx/bin`. The npm package called `fx` is a different program.
- **eve:** a copy of [`harness/eve_app`](harness/eve_app/) in `target/bench-eve`, then `npm install --ignore-scripts` and `node node_modules/eve/bin/eve.js build` there.
- **The microVM rows:** microsandbox installed in `target/bench-msb`, and Docker. `python3 benchmark/microvm_images.py` builds an image per harness from the programs above and loads them. `python3 benchmark/microvm_limit.py` then finds how many fit.

The daemon tests need `target/release/borrild`. They cover bursts and recovery after `SIGKILL`:

```sh
cargo build --release -p borrild
uv run --project sdk/python python benchmark/harness/burst.py poll 1000 --cpus 0,2,4,6
uv run --project sdk/python python benchmark/harness/burst.py kill 100 --cpus 0,2,4,6
```

The hibernation figures come from the [`scale_sweep`](../crates/borril-eval/examples/scale_sweep.rs) example, run as `full <scratch directory> idle`.

## Limits of the measurements

- **Single runs.** Each row ran once, on its own. In an earlier round, repeated rows differed by up to 20% in memory, so smaller differences mean little.
- **Where a harness stops.** The limit lies between two measured fleet sizes: 10, 100, 200, 400, 800, 1,400, 2,000 and 2,600 for Borril, and similar steps for the others. Every harness was measured at least up to its first fleet that no longer kept up. The website's charts leave out the fleets that did not keep up.
- **microVM limits.** `microvm_limit.py` adds one VM at a time until a run fails. All of them failed by running out of memory.
- **Few turns for one agent.** Those rows have only a few turns each.
- **Large messages.** Only Borril was measured with a history of small messages, which costs more to process.
- **Earlier build.** The hibernation figures came from a build whose benchmark host differed.
- **No TLS.** The simulator speaks plain HTTP. Real providers add encryption cost to every harness.
- **Different products.** Isolation, features and durability are not equal. See [What each harness provides](results.md#what-each-harness-provides) and [What the comparison leaves out](results.md#what-the-comparison-leaves-out).
