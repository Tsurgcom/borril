# How many agents fit on a small VPS

**On 4 vCPUs and 4 GB, Borril kept up with 2,000 agents sandboxed in bubblewrap that never paused, in 649 MiB. With one microVM per agent, the other harnesses fit between 7 and 37.** No run had a failed turn. The two setups do not isolate equally: see [What each harness provides](#what-each-harness-provides) and [What the comparison leaves out](#what-the-comparison-leaves-out). The [methodology](methodology.md) says how each number was measured and how to repeat it.

## What each harness provides

No two setups below offer the same isolation. Borril ran every shell command in bubblewrap. The other harnesses ran theirs either without a sandbox or inside a microVM, which isolates more strongly than bubblewrap. Neither the others in bubblewrap nor Borril in microVMs was measured, so no row compares equal isolation.

This is what each harness had in the measured configuration, not everything it can do. Each harness's `context` rows ran the same way as its fleet rows. The `chat-*` rows ran no shell commands at all.

| Harness | Rows | Runs as | Shell commands run in | Sessions stored in | Idle agents | Approvals |
| --- | --- | --- | --- | --- | --- | --- |
| Borril | `borril-*`, `interactive-*`, `chat-*` | One process for every agent ([`fleet_host`](../crates/borril-plugins/examples/fleet_host.rs)) | bubblewrap, one workspace per agent (`SandboxPlugin`) | SQLite, every commit synced to disk | Hibernate after 30 s idle (20 s in `interactive-2000`, 0.5 s in `borril-cold-*`). Only those rows paused long enough. | Off: `PermissionMode::AllowAll` |
| Codex, OpenCode, Pi, fx | `codex-1`, `opencode-1`, `pi-1`, `fx-*` | A new process per turn | The host, no sandbox: Codex `sandbox_mode = "danger-full-access"`, fx `--full-access` ([driver](harness/agent_fleet.py)) | The harness's own session store, resumed each turn | Nothing in memory: the process exits after each turn | Off or never asked: Codex `approval_policy = "never"`, OpenCode `--auto`, fx `--full-access` |
| Codex app-server | `codex-server-*` | One `codex app-server` for every agent | The host, no sandbox: `danger-full-access` | Not checked: no thread was resumed | Not measured: no row paused | Off: `approval_policy = "never"` |
| Pi Durable | `pi-durable-*` | One Node.js process for every agent ([driver](harness/pi_durable_fleet.mjs)) | The host, no sandbox: `NodeExecutionEnv` | SQLite, `synchronous = NORMAL` | Not measured: no row paused | None asked for |
| eve | `eve-*` | One `eve start` server for every agent ([app](harness/eve_app/)) | The host, no sandbox: `HostSandbox`, one directory per agent | SQLite, eve's default | Not measured: no row paused | None asked for |
| Any of the above in microsandbox | `*-microvm-*` | One VM per agent, 1 vCPU and up to 512 MiB, with the harness inside | The agent's VM, with its own kernel | Inside the agent's VM | The VM keeps running | As above |

- **Approvals and scheduling.** No row waited for an approval or scheduled a turn, so neither feature is in any harness's figures.
- **Crash recovery.** Only Borril's was tested, by killing `borrild` mid-burst (see [Fixed since the 1.1.2 measurements](#fixed-since-the-112-measurements)), not `fleet_host` during these rows. No other harness was killed mid-turn.
- **Hibernation.** The figure for 100,000 hibernated agents comes from a separate tool on an earlier build ([methodology](methodology.md#limits-of-the-measurements)). No other harness was measured with idle agents.

## One agent

Every harness ran the same task: four model calls and three shell commands per turn. Memory is the peak of anonymous plus kernel memory, without the benchmark driver.

| Harness | Isolation of commands | Memory | CPU per turn |
| --- | --- | ---: | ---: |
| fx 0.0.21 | none | 3.2 MiB | 98 ms |
| Borril | bubblewrap | 6.0 MiB | 97 ms |
| Codex 0.179.0 | none | 46.9 MiB | 501 ms |
| Pi 1.10.0 | none | 63.3 MiB | 645 ms |
| Pi Durable 1.11.0 | none | 67.2 MiB | 337 ms |
| eve 1.24.0 | none | 211.2 MiB | 1,284 ms |
| OpenCode 2.6.7 | none | 277.8 MiB | 2,660 ms |
| fx in microsandbox 0.8.7 | microVM | 89.7 MiB | 474 ms |
| Pi in microsandbox 0.8.7 | microVM | 181.4 MiB | 946 ms |
| Pi Durable in microsandbox 0.8.7 | microVM | 190.8 MiB | 579 ms |
| Codex in microsandbox 0.8.7 | microVM | 363.8 MiB | 711 ms |
| eve in microsandbox 0.8.7 | microVM | 380.8 MiB | 1,518 ms |
| OpenCode in microsandbox 0.8.7 | microVM | 474.5 MiB | 3,006 ms |

These runs have only a few turns each, so treat small differences as ties. Codex, Pi, OpenCode and fx start a process per turn, as their command lines do.

**For one agent, fx is lighter than Borril.** It is a small native program. The difference shows with many agents: every fx agent is a process of its own, while Borril agents share one.

## Many agents

| Fleet | Memory | Memory per agent | CPU per turn | Median turn |
| --- | ---: | ---: | ---: | ---: |
| 10 Borril | 11.5 MiB | 1.15 MiB | 64 ms | 13.4 s |
| 100 Borril | 44.0 MiB | 0.44 MiB | 58 ms | 13.9 s |
| 200 Borril | 71.5 MiB | 0.36 MiB | 46 ms | 14.3 s |
| 400 Borril | 143.7 MiB | 0.36 MiB | 44 ms | 14.2 s |
| 800 Borril | 268.9 MiB | 0.34 MiB | 43 ms | 14.2 s |
| 1,400 Borril | 453.5 MiB | 0.32 MiB | 44 ms | 16.0 s |
| 2,000 Borril | 648.8 MiB | 0.32 MiB | 45 ms | 22.4 s |
| 2,600 Borril | 849.2 MiB | 0.33 MiB | 45 ms | 29.8 s |
| 2,000 Borril, 60 s pauses | 297.1 MiB | 0.15 MiB | 49 ms | 14.4 s |
| 1,000 Borril, chat without tools | 184.5 MiB | 0.18 MiB | 7 ms | 5.7 s |
| 10 on one Pi Durable process | 115.6 MiB | 11.56 MiB | 146 ms | 14.4 s |
| 100 on one Pi Durable process | 188.4 MiB | 1.88 MiB | 82 ms | 14.4 s |
| 200 on one Pi Durable process | 361.6 MiB | 1.81 MiB | 77 ms | 13.9 s |
| 400 on one Pi Durable process | 516.9 MiB | 1.29 MiB | 67 ms | 17.9 s |
| 800 on one Pi Durable process | 710.6 MiB | 0.89 MiB | 67 ms | 35.0 s |
| 1,000 on one Pi Durable process | 930.3 MiB | 0.93 MiB | 66 ms | 43.4 s |
| 10 on one Codex app-server | 77.0 MiB | 7.70 MiB | 235 ms | 14.7 s |
| 100 on one Codex app-server | 266.1 MiB | 2.66 MiB | 203 ms | 14.3 s |
| 200 on one Codex app-server | 473.9 MiB | 2.37 MiB | 196 ms | 14.3 s |
| 400 on one Codex app-server | 889.1 MiB | 2.22 MiB | 230 ms | 22.3 s |
| 800 on one Codex app-server | 1,754.0 MiB | 2.19 MiB | 246 ms | 52.9 s |
| 10 fx, a process per turn | 28.4 MiB | 2.84 MiB | 61 ms | 13.8 s |
| 100 fx, a process per turn | 276.0 MiB | 2.76 MiB | 52 ms | 14.2 s |
| 200 fx, a process per turn | 577.2 MiB | 2.89 MiB | 58 ms | 14.3 s |
| 400 fx, a process per turn | 1,313.0 MiB | 3.28 MiB | 64 ms | 14.4 s |
| 800 fx, a process per turn | 2,302.0 MiB | 2.88 MiB | 114 ms | 24.6 s |
| 1,200 fx, a process per turn | 3,171.5 MiB | 2.64 MiB | 451 ms | 162.7 s |
| 10 on one eve server | 372.3 MiB | 37.23 MiB | 428 ms | 14.1 s |
| 100 on one eve server | 1,053.1 MiB | 10.53 MiB | 268 ms | 19.9 s |
| 200 on one eve server | 1,057.9 MiB | 5.29 MiB | 267 ms | 39.9 s |
| 400 on one eve server | 1,130.3 MiB | 2.83 MiB | 243 ms | 77.8 s |

**Where each harness stopped.** An unloaded turn takes about 14 s, nearly all of it the simulated model. A fleet keeps up while its median turn takes at most 29 s. Beyond that, CPU was the limit for every harness, though fx was also close to the memory limit at 1,200 agents:

| Harness | Last fleet that kept up | Next fleet |
| --- | ---: | ---: |
| Borril | 2,000, median 22.4 s | 2,600, median 29.8 s |
| fx | 800, median 24.6 s | 1,200, median 162.7 s |
| Pi Durable | 400, median 17.9 s | 800, median 35.0 s |
| Codex app-server | 400, median 22.3 s | 800, median 52.9 s |
| eve | 100, median 19.9 s | 200, median 39.9 s |

The other harnesses did not sandbox their commands in this table, while Borril ran each one in bubblewrap. The comparisons below therefore set a sandboxed Borril against unsandboxed harnesses, not equal setups; see [What each harness provides](#what-each-harness-provides).

- **Against Pi Durable,** 100 Borril agents used 4.3 times less memory and 1.4 times less CPU per turn. At 400 agents it was 3.6 times less memory. Its one Node.js process can use little more than one core.
- **Against the Codex app-server,** Borril used 6 times less memory at 100 and at 400 agents, and 3.5 to 5 times less CPU per turn.
- **Against fx,** 100 Borril agents used 6 times less memory and about the same CPU, 58 against 52 ms per turn. At 800 agents it was 8.6 times less memory, and fx needed 2.6 times the CPU.
- **Against eve,** 100 Borril agents used 24 times less memory and 4.6 times less CPU per turn. eve also runs in one Node.js process.

## One microVM per agent

Agents were added until the 3,584 MiB ran out:

| Harness | Agents that fit | Memory per agent | CPU per turn |
| --- | ---: | ---: | ---: |
| fx | 37 | 91 MiB | 404 ms |
| Pi | 19 | 181 MiB | 974 ms |
| Pi Durable | 18 | 191 MiB | 634 ms |
| Codex | 11 | 315 MiB | 937 ms |
| eve | 9 | 375 MiB | 1,677 ms |
| OpenCode | 7 | 480 MiB | 3,541 ms |

Every limit was memory: one more VM ran out of it. For comparison, 2,000 Borril agents in bubblewrap used 0.32 MiB each and 45 ms per turn. That is about 280 times less memory per agent than fx in microVMs and 970 times less than Codex. The isolation is not the same: a microVM has its own kernel, while bubblewrap shares the host's, and Borril was not measured in microVMs.

## Other measurements

- **Hibernated agents cost almost nothing.** An embedded runtime that reopened 100,000 stored agents used 28 MiB, wrote nothing to disk while idle and used 1.6% of one core. This was Borril alone, with no turns running; no other harness was measured this way.

## Long conversations

**A long history does not break Borril's scaling.** With 20 agents, going from 100,000 to 500,000 tokens each took two to four times the memory and 10 to 50% more CPU per turn, so both grew more slowly than the history. No turn failed. As in the fleet tables, only Borril sandboxed its commands; see [What each harness provides](#what-each-harness-provides). 100 agents holding 500,000 tokens each fit in 396 MiB, or 619 MiB when every model call sends the whole history again.

20 agents on one process, each holding the given history:

| Fleet | 100k tokens | 250k tokens | 500k tokens |
| --- | ---: | ---: | ---: |
| Borril, sending only what is new | 2.4 MiB, 59 ms | 3.0 MiB, 63 ms | 4.8 MiB, 66 ms |
| Borril, resending everything | 2.4 MiB, 64 ms | 4.3 MiB, 67 ms | 6.6 MiB, 77 ms |
| Borril, resending and hibernating between turns | 2.3 MiB, 61 ms | 3.9 MiB, 71 ms | 8.1 MiB, 77 ms |
| Borril, resending a history of small messages | 3.0 MiB, 61 ms | 7.3 MiB, 73 ms | 12.1 MiB, 92 ms |
| Codex app-server | 7.4 MiB, 102 ms | 8.2 MiB, 100 ms | 9.9 MiB, 100 ms |
| Pi Durable | 9.6 MiB, 129 ms | 14.6 MiB, 144 ms | 18.9 MiB, 181 ms |
| eve | 30.3 MiB, 385 ms | 39.5 MiB, 437 ms | 43.9 MiB, 750 ms |

One agent alone:

| Harness | 100k tokens | 250k tokens | 500k tokens |
| --- | ---: | ---: | ---: |
| fx | 5.1 MiB, 96 ms | 7.0 MiB, 109 ms | 9.3 MiB, 142 ms |
| Borril, sending only what is new | 9.5 MiB, 88 ms | 16.0 MiB, 98 ms | 23.3 MiB, 108 ms |
| Borril, resending everything | 12.1 MiB, 84 ms | 18.6 MiB, 91 ms | 27.4 MiB, 105 ms |
| Borril, resending and hibernating between turns | 11.8 MiB, 89 ms | 18.8 MiB, 98 ms | 27.9 MiB, 128 ms |
| Borril, resending a history of small messages | 14.3 MiB, 107 ms | 29.4 MiB, 128 ms | 48.0 MiB, 112 ms |
| Codex | 56.1 MiB, 828 ms | 59.7 MiB, 462 ms | 90.9 MiB, 356 ms |
| Pi | 67.2 MiB, 654 ms | 76.5 MiB, 712 ms | 82.6 MiB, 820 ms |
| Pi Durable | 79.6 MiB, 274 ms | 87.5 MiB, 310 ms | 124.5 MiB, 264 ms |
| OpenCode | 273.6 MiB, 2,648 ms | 273.4 MiB, 2,752 ms | 295.0 MiB, 2,979 ms |
| eve | 244.5 MiB, 875 ms | 286.5 MiB, 983 ms | 384.0 MiB, 1,068 ms |

Each cell is memory per agent and CPU per turn.

- **By default Borril does not get this far.** It compacts a conversation at 128,000 tokens, and in the background from 115,200, unless `compact_at_tokens` is raised. With 500,000 tokens written, 20 agents on default settings sent about 54,000 per call and used 2.8 MiB each.
- **A single fx agent holds a long history in less memory than Borril.** fx was not measured with many long conversations.
- **Many small messages cost more than a few large ones.** The histories consist of 25,000-token messages, except in the row with small messages, which has 1,000-token messages and up to 568,000 tokens. That is the closest to a real conversation. Adding a message did not get slower as the history grew.
- **Resending is the case to watch.** Borril continues an OpenAI response, so each call carries only new messages. Providers without that feature get the whole history, about 2 MB per call at 500,000 tokens. That traffic, not Borril's CPU, is what a busy server will notice first.
- **Waking up is fast.** An unloaded agent with 500,000 tokens reached its first model call in 31 ms, against 21 ms when it was still loaded. This was timed once.
- **The gap to the Codex app-server narrows.** At 500,000 tokens in large messages it used 1.2 to 2.1 times the memory of Borril and 1.3 to 1.5 times the CPU, without sandboxing its commands. It was not measured with small messages.

## Fixed since the 1.1.2 measurements

[Borril 1.1.2 on four cores](1.1.2-four-cores/README.md) found slow bursts, a lost stream and high memory after a burst. The same burst of 1,000 sessions, on the same four CPUs:

| Measurement | 1.1.2 | Now |
| --- | ---: | ---: |
| Turns per second, polling | 30 | 939 |
| Turns per second, streaming | 33 | 783 |
| Polling requests that timed out | 411 of 1,000 | 0 |
| Streams that failed | 3 of 1,000 | 0 |
| Peak daemon memory, polling | 485 MiB | 87 MiB |
| 1,000 turns held open in a tool | not measured cleanly | 659 per second, 127 MiB |

- Commits that wait together [share one disk sync](../docs/design/stores.md#sqlite-commits-share-a-sync), with the same durability. This was the throughput limit.
- [Event channels](../docs/design/runtime.md#event-channels-hold-only-unread-events) no longer reserve memory for events nobody has sent.
- Subscribing to one session could close another session's new subscription. That was the lost stream.
- After a burst is evicted, `borrild` returns freed memory to the system. In a separate streaming burst it fell from 96 to 54 MiB; an empty daemon uses 25 to 30 MiB.

The SIGKILL test was repeated with 100 finished, 100 blocked and 100 queued turns. All finished turns survived, all queued turns completed, the blocked ones reported failure, and no tool ran twice. Everything settled 0.39 s after the kill.

## What the comparison leaves out

- **Isolation.** A microVM has its own kernel. bubblewrap shares the host's kernel, so it is a weaker boundary. A deployment that needs VMs pays for them with any harness.
- **Features.** Codex, OpenCode and Pi are complete coding agents with longer prompts and more tools. The Borril host is a small one with a sandboxed shell and file tools.
- **Durability.** Borril synced every commit to disk. Pi Durable's SQLite storage uses `synchronous = NORMAL`, which is cheaper and can lose the last commits in a power failure.
- **TLS.** The simulator speaks plain HTTP. Real providers add encryption cost to every harness.
- **Repetition.** Each row is one run. The [methodology](methodology.md#limits-of-the-measurements) lists what that means for the numbers.

[`measurements.json`](measurements.json) holds the figures of every run named here. The raw samples stay on the machine that measured them, in `benchmark/.results/`.
