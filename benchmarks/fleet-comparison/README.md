# How many agents fit on a small VPS

**On 2 vCPUs and 4 GB, Borril ran 1,000 sandboxed agents that never paused, or 2,000 whose users paused about a minute between messages. Codex with one microVM per agent stopped at 12.** No Borril run had a failed turn. The two setups do not isolate equally: see [What the comparison leaves out](#what-the-comparison-leaves-out).

## One agent

Every harness ran the same task: four model calls and three shell commands per turn. Memory is the peak of anonymous plus kernel memory, without the benchmark driver.

| Harness | Isolation of commands | Memory | CPU per turn |
| --- | --- | ---: | ---: |
| Borril | bubblewrap | 6.2 MiB | 80 ms |
| Codex 0.179.0 | none | 46.5 MiB | 1,120 ms |
| Pi 1.11.0 | none | 60.2 MiB | 820 ms |
| Pi Durable 1.11.0 | none | 67.4 MiB | 340 ms |
| OpenCode 2.0.31 | none | 273.6 MiB | 3,175 ms |
| Codex in microsandbox 0.8.7 | microVM | 365.7 MiB | 900 ms |

These runs have four or five turns each, so the CPU figures are rough. Codex, Pi and OpenCode start a process per turn, as their command lines do.

## Many agents

| Fleet | Memory | Memory per agent | CPU per turn | Median turn |
| --- | ---: | ---: | ---: | ---: |
| 10 Borril | 9.1 MiB | 0.91 MiB | 72 ms | 15.0 s |
| 100 Borril | 37.4 MiB | 0.37 MiB | 54 ms | 14.4 s |
| 800 Borril | 309.2 MiB | 0.39 MiB | 45 ms | 17.1 s |
| 1,000 Borril | 388.1 MiB | 0.39 MiB | 44 ms | 20.0 s |
| 2,000 Borril, 60 s pauses | 295.9 MiB | 0.15 MiB | 45 ms | 15.2 s |
| 1,000 Borril, chat without tools | 193.0 MiB | 0.19 MiB | 5 ms | 5.7 s |
| 100 on one Pi Durable process | 273.5 MiB | 2.73 MiB | 113 ms | 13.7 s |
| 100 on one Codex app-server | 264.2 MiB | 2.64 MiB | 261 ms | 15.1 s |
| 12 Codex microVMs | 3,299.7 MiB | 275 MiB | 890 ms | 13.4 s |

- **Against Codex with microVMs,** 1,000 Borril agents used about 700 times less memory per agent and 20 times less CPU per turn. All 1,000 needed about as much memory as one Codex microVM.
- **Against the two shared processes,** at 100 agents each, Borril used about 7 times less memory. It used 2 times less CPU than Pi Durable and 5 times less than the Codex app-server. That is less than tenfold, although Borril sandboxes its commands and they do not.
- **The limit for Borril is CPU.** Turns slow down from about 800 agents that never pause. At 1,400 the median reached 23.6 s, still without failures, in 385 MiB. 2,500 agents with pauses took 17.2 s. Most of the CPU goes to the shell commands and their sandboxes.
- **The limit for the microVMs is memory.** The 13th VM ran out of it. So did 14 VMs limited to 256 MiB each.
- **Hibernated agents cost almost nothing.** An embedded runtime that reopened 100,000 stored agents used 28 MiB, wrote nothing to disk while idle and used 1.6% of one core.

## Fixed since the 1.1.2 measurements

[Borril 1.1.2 on four cores](../1.1.2-four-cores/README.md) found slow bursts, a lost stream and high memory after a burst. The same burst of 1,000 sessions, on the same four CPUs:

| Measurement | 1.1.2 | Now |
| --- | ---: | ---: |
| Turns per second, polling | 30 | 939 |
| Turns per second, streaming | 33 | 783 |
| Polling requests that timed out | 411 of 1,000 | 0 |
| Streams that failed | 3 of 1,000 | 0 |
| Peak daemon memory, polling | 485 MiB | 87 MiB |
| 1,000 turns held open in a tool | not measured cleanly | 659 per second, 127 MiB |

- Commits that wait together [share one disk sync](../../docs/design/stores.md#sqlite-commits-share-a-sync), with the same durability. This was the throughput limit.
- [Event channels](../../docs/design/runtime.md#event-channels-hold-only-unread-events) no longer reserve memory for events nobody has sent.
- Subscribing to one session could close another session's new subscription. That was the lost stream.
- After a burst is evicted, `borrild` returns freed memory to the system. In a separate streaming burst it fell from 96 to 54 MiB; an empty daemon uses 25 to 30 MiB.

The SIGKILL test was repeated with 100 finished, 100 blocked and 100 queued turns. All finished turns survived, all queued turns completed, the blocked ones reported failure, and no tool ran twice. Everything settled 0.39 s after the kill.

## Method

- **Machine.** Intel Core i7-14700F. Each fleet ran in a cgroup with 3,584 MiB, no swap and two efficiency cores, which stand in for the shared vCPUs and the memory a 4 GB server has left. This is not a rented server: its vCPUs may be slower, and its disk certainly differs.
- **Model.** [`sim_model`](../../crates/borril-eval/examples/sim_model.rs) serves the OpenAI Responses API outside the cgroup on other cores. It waits a random 0.9 s (median) before the first token, streams about 60 tokens per second with reasoning, and asks for real shell commands. It also sends rate limits, server errors, stalls and dropped connections, which each harness has to retry.
- **Fleets.** [`fleet.py`](../harness/fleet.py) starts the simulator and the cgroup, and measures everything inside it, including sandboxes and VMs. [`fleet_host`](../../crates/borril-plugins/examples/fleet_host.rs) is the Borril host, [`agent_fleet.py`](../harness/agent_fleet.py) drives Codex, OpenCode and Pi, and [`pi_durable_fleet.mjs`](../harness/pi_durable_fleet.mjs) hosts Pi Durable. [`burst.py`](../harness/burst.py) runs the daemon tests.
- **Shell profile.** The machine's own `/etc/profile.d` adds about 17 ms to every login shell. It was hidden from every harness outside a VM, which matches a plain Debian server.

```sh
cargo build --release -p borril-eval --example sim_model
cargo build --release -p borril-plugins --example fleet_host
python3 benchmarks/harness/fleet.py --memory 3584M --cpus 26,27 --sim-cpus 0-7 -- \
    bwrap --dev-bind / / --tmpfs /etc/profile.d -- \
    target/release/examples/fleet_host --agents 1000 --seconds 35 --ramp-s 16 --dir {dir} --base-url {url}
```

## What the comparison leaves out

- **Isolation.** A microVM has its own kernel. bubblewrap shares the host's kernel, so it is a weaker boundary. A deployment that needs VMs pays for them with any harness.
- **Features.** Codex, OpenCode and Pi are complete coding agents with longer prompts and more tools. The Borril host is a small one with a sandboxed shell and file tools.
- **Durability.** Borril synced every commit to disk. Pi Durable's SQLite storage uses `synchronous = NORMAL`, which is cheaper and can lose the last commits in a power failure.
- **TLS.** The simulator speaks plain HTTP. Real providers add encryption cost to every harness.
- **Repetition.** Each row is one run, and up to four fleets ran at once on separate cores. Two runs at 800 agents gave medians of 15.3 and 17.1 s. The 1,400-agent row and the hibernation figures came just before the final build, which changed only the benchmark host.

[`measurements.json`](measurements.json) holds every run named here, with the simulator's counts of injected faults.
