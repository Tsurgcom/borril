# How many agents fit on a small VPS

**On 2 vCPUs and 4 GB, Borril ran 1,000 sandboxed agents that never paused, or 2,000 whose users paused about a minute between messages. Codex with one microVM per agent stopped at 12.** No Borril run had a failed turn. The two setups do not isolate equally: see [What the comparison leaves out](#what-the-comparison-leaves-out). The [methodology](methodology.md) says how each number was measured and how to repeat it.

## One agent

Every harness ran the same task: four model calls and three shell commands per turn. Memory is the peak of anonymous plus kernel memory, without the benchmark driver.

| Harness | Isolation of commands | Memory | CPU per turn |
| --- | --- | ---: | ---: |
| Borril | bubblewrap | 5–6 MiB | 67–80 ms |
| fx 0.0.21 | none | 4–5 MiB | 82–106 ms |
| Codex 0.179.0 | none | 46–47 MiB | 500–1,120 ms |
| Pi 1.11.0 | none | 60–61 MiB | 646–820 ms |
| Pi Durable 1.11.0 | none | 67–68 MiB | 269–340 ms |
| eve 1.24.0 | none | 208–212 MiB | 1,007–1,398 ms |
| OpenCode 2.6.6 | none | 267–274 MiB | 2,644–3,175 ms |
| Codex in microsandbox 0.8.7 | microVM | 298–366 MiB | 634–900 ms |

Each run has only four or five turns, so the figures are the range over three or four runs. Codex, Pi, OpenCode and fx start a process per turn, as their command lines do.

**For one agent, fx is as light as Borril.** It is a small native program, and its memory was slightly lower. The difference shows with many agents: every fx agent is a process of its own, while Borril agents share one.

## Many agents

| Fleet | Memory | Memory per agent | CPU per turn | Median turn |
| --- | ---: | ---: | ---: | ---: |
| 10 Borril | 9.9 MiB | 0.99 MiB | 65 ms | 14.5 s |
| 100 Borril | 41.6 MiB | 0.42 MiB | 48 ms | 14.3 s |
| 200 Borril | 68.5 MiB | 0.34 MiB | 41 ms | 13.9 s |
| 400 Borril | 118.8 MiB | 0.30 MiB | 39 ms | 14.1 s |
| 800 Borril | 240.8 MiB | 0.30 MiB | 41 ms | 15.6 s |
| 1,000 Borril | 292.4 MiB | 0.29 MiB | 40 ms | 17.9 s |
| 1,400 Borril | 391.1 MiB | 0.28 MiB | 41 ms | 22.9 s |
| 2,000 Borril, 60 s pauses | 286.6 MiB | 0.14 MiB | 42 ms | 14.4 s |
| 1,000 Borril, chat without tools | 193.2 MiB | 0.19 MiB | 6 ms | 5.8 s |
| 10 on one Pi Durable process | 118.4 MiB | 11.84 MiB | 158 ms | 14.5 s |
| 100 on one Pi Durable process | 226.3 MiB | 2.26 MiB | 83 ms | 14.0 s |
| 200 on one Pi Durable process | 332.8 MiB | 1.66 MiB | 74 ms | 14.1 s |
| 400 on one Pi Durable process | 469.9–481.7 MiB | 1.20 MiB | 64–67 ms | 17.2–17.4 s |
| 800 on one Pi Durable process | 518.4–620.3 MiB | 0.65–0.78 MiB | 60–62 ms | 28.3–29.0 s |
| 1,000 on one Pi Durable process | 641.3–662.1 MiB | 0.66 MiB | 62 ms | 34.9–35.2 s |
| 10 on one Codex app-server | 120.0 MiB | 12.00 MiB | 222 ms | 13.9 s |
| 100 on one Codex app-server | 260.5 MiB | 2.60 MiB | 189 ms | 14.3 s |
| 200 on one Codex app-server | 471.8 MiB | 2.36 MiB | 186 ms | 16.9 s |
| 400 on one Codex app-server | 875.1 MiB | 2.19 MiB | 212 ms | 36.0 s |
| 10 fx, a process per turn | 27.5 MiB | 2.75 MiB | 57 ms | 14.7 s |
| 100 fx, a process per turn | 266.1 MiB | 2.66 MiB | 52 ms | 14.3 s |
| 200 fx, a process per turn | 557.9 MiB | 2.79 MiB | 53 ms | 14.4 s |
| 400 fx, a process per turn | 1,121.8 MiB | 2.80 MiB | 67 ms | 15.7 s |
| 10 on one eve server | 360.9 MiB | 36.09 MiB | 441 ms | 14.6 s |
| 100 on one eve server | 852.3 MiB | 8.52 MiB | 274 ms | 19.4 s |
| 200 on one eve server | 985.3 MiB | 4.93 MiB | 259 ms | 31.8 s |
| 12 Codex microVMs | 3,285.6 MiB | 274 MiB | 787 ms | 14.4 s |

Where a cell gives a range, the row ran twice. No row of any harness had a failed turn or ran out of memory.

**Where each harness stopped.** A fleet counts as overloaded when its median turn takes longer than the 35 to 45 seconds the workload runs, so that most agents cannot finish a turn in it. An unloaded turn takes about 14.5 s. Every harness stopped at CPU, not memory:

| Harness | Last fleet that kept up | Next fleet | What happened |
| --- | ---: | ---: | --- |
| Borril | 1,400, median 22.9 s | not measured | Larger fleets were measured only with pauses between turns. |
| Pi Durable | 1,000, median 35 s | 1,400 | Median turn 47.4 s. The one Node.js process used 1.1 cores from 400 agents on, which is all one thread can use. |
| Codex app-server | 400, median 36.0 s | 800 | Median turn 88.0 s, with both cores busy. |
| fx | 400, median 15.7 s | 800 | Median turn 49.9 s and fewer turns than agents. Starting a process per turn kept both cores busy, and CPU per turn doubled to 137 ms. |
| eve | 200, median 31.8 s | 400 | Median turn 68.6 s. The one Node.js process used 1.05 cores. |

- **Against Codex with microVMs,** 1,000 Borril agents used 700 to 900 times less memory per agent, depending on the run, and about 20 times less CPU per turn. All 1,000 needed about as much memory as one Codex microVM.
- **Against Pi Durable,** the gap shrinks as fleets grow. At 100 agents Borril used 5 times less memory and about 2 times less CPU per turn. At 800 and 1,000 agents it used 2.1 to 2.6 times less memory and 1.5 times less CPU, 40 against 62 ms. Pi Durable kept up to 1,000 agents, at the edge, and Borril to 1,400. Pi Durable does not sandbox its commands.
- **Against the Codex app-server,** 100 Borril agents used 6 times less memory and 4 times less CPU per turn. At 400 agents it was 7 times less memory. The app-server stopped keeping up between 400 and 800 agents, without sandboxing its commands.
- **Against fx,** 100 Borril agents used about 6 times less memory and about the same CPU, 48 against 52 ms per turn. Every fx agent costs about 2.8 MiB however many run, against 0.3 MiB for Borril from 800 agents on, and starting a process per turn overloaded 2 cores at 800 agents. fx did not sandbox its commands.
- **Against eve,** 100 Borril agents used about 20 times less memory and 6 times less CPU per turn. Its turns took 5 s longer at 100 agents and twice as long at 200: one Node.js process cannot use more than about 1.1 of the 2 cores.
- **Without microVMs, the limit is CPU.** No harness ran out of memory before it stopped keeping up. Borril's turns slow down from about 800 agents that never pause. Most of its CPU goes to the shell commands and their sandboxes.
- **The limit for the microVMs is memory.** The 13th VM ran out of it. So did 14 VMs limited to 256 MiB each.
- **Hibernated agents cost almost nothing.** An embedded runtime that reopened 100,000 stored agents used 28 MiB, wrote nothing to disk while idle and used 1.6% of one core.

## Long conversations

**A long history does not break Borril's scaling.** With 20 agents, going from 100,000 to 500,000 tokens each took two to four times the memory and 10 to 65% more CPU per turn, so both grew more slowly than the history. No turn failed. 100 agents holding 500,000 tokens each fit in 397 MiB, or 581 MiB when every model call sends the whole history again.

20 agents on one process, each holding the given history:

| Fleet | 100k tokens | 250k tokens | 500k tokens |
| --- | ---: | ---: | ---: |
| Borril, sending only what is new | 2.2 MiB, 55 ms | 3.1 MiB, 58 ms | 4.5 MiB, 60 ms |
| Borril, resending everything | 2.1 MiB, 59 ms | 4.7 MiB, 64 ms | 6.0 MiB, 71 ms |
| Borril, resending and hibernating between turns | 2.2 MiB, 55 ms | 4.2 MiB, 59 ms | 7.7 MiB, 73 ms |
| Borril, resending a history of small messages | 2.6 MiB, 56 ms | 6.3 MiB, 64 ms | 10.3 MiB, 92 ms |
| Codex app-server | 6.6 MiB, 88 ms | 7.9 MiB, 84 ms | 9.3 MiB, 86 ms |
| Pi Durable | 14.4 MiB, 116 ms | 15.0 MiB, 137 ms | 21.1 MiB, 167 ms |
| eve | 30.7 MiB, 399 ms | 39.2 MiB, 428 ms | 45.7 MiB, 560 ms |

One agent alone:

| Harness | 100k tokens | 250k tokens | 500k tokens |
| --- | ---: | ---: | ---: |
| Borril, sending only what is new | 8.7 MiB, 75 ms | 12.0 MiB, 93 ms | 17.0 MiB, 95 ms |
| Borril, resending everything | 9.1 MiB, 76 ms | 13.8 MiB, 95 ms | 22.9 MiB, 102 ms |
| Borril, resending a history of small messages | 11.1 MiB, 74 ms | 18.4 MiB, 100 ms | 29.3 MiB, 101 ms |
| fx | 5.9 MiB, 84 ms | 6.5 MiB, 117 ms | 12.9 MiB, 150 ms |
| Codex | 55.4 MiB, 496 ms | 71.6 MiB, 507 ms | 82.6 MiB, 530 ms |
| Pi | 63.2 MiB, 673 ms | 72.8 MiB, 719 ms | 86.7 MiB, 689 ms |
| Pi Durable | 79.8 MiB, 276 ms | 95.6 MiB, 333 ms | 124.1 MiB, 358 ms |
| eve | 238.9 MiB, 983 ms | 288.6 MiB, 1,101 ms | 389.8 MiB, 1,142 ms |
| OpenCode | 275.1 MiB, 2,605 ms | 280.0 MiB, 2,930 ms | 287.2 MiB, 2,891 ms |

Each cell is memory per agent and CPU per turn.

- **By default Borril does not get this far.** It compacts a conversation at 128,000 tokens, and in the background from 115,200, unless `compact_at_tokens` is raised. The default was 111,616 when this was measured. With 500,000 tokens written, 20 agents on default settings sent about 54,000 per call and used 2.3 MiB each.
- **A single fx agent holds a long history in less memory than Borril,** and uses more CPU per turn for it. fx was not measured with many long conversations.
- **Many small messages cost more than a few large ones.** The histories consist of 25,000-token messages, except in the row with small messages, which has 1,000-token messages and up to 568,000 tokens. That is the closest to a real conversation. Adding a message did not get slower as the history grew.
- **Resending is the case to watch.** Borril continues an OpenAI response, so each call carries only new messages. Providers without that feature get the whole history, about 2 MB per call at 500,000 tokens. That traffic, not Borril's CPU, is what a busy server will notice first.
- **Waking up is fast.** An unloaded agent with 500,000 tokens reached its first model call in 31 ms, against 21 ms when it was still loaded. This was timed once.
- **The gap to the Codex app-server closes.** At 500,000 tokens in large messages it used 1.2 to 2 times the memory of Borril and 1.2 to 1.4 times the CPU, without sandboxing its commands. It was not measured with small messages.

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
- **Repetition.** Most rows with several agents are one run. The [methodology](methodology.md#limits-of-the-measurements) lists what that means for the numbers.

[`measurements.json`](measurements.json) holds the figures of every run named here. The raw samples stay on the machine that measured them, in `benchmark/.results/`.
