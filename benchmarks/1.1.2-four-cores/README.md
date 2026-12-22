# Borril 1.1.2 on four cores

**Hibernation looks strong.** Reopening 100,000 agents added 17.23 MiB to the empty daemon. Recovery preserved completed and queued work, but callers had to resolve interrupted tools. Interactive throughput is the main concern. The client took about 45 seconds to observe even the median completion in a 1,000-request burst with scripted replies.

These measurements cover part of the [fleet scaling goal](../../docs/goals/scale.md). Queue delay, sustained throughput, provider quotas, tenant isolation and the 10,000-runnable-turn tier remain unmeasured.

## Setup

Measured locally on dev at 57ecbac8f1f78f7bc4237b64f67a2db1b4da0cd4. The CLI and daemon were built with the release profile and Postgres support. The experiments used local on-disk SQLite and the production daemon over stdio with a Python client and scripted model replies. No external providers were involved. These single-run results include SDK and storage overhead. They do not establish sustained capacity.

The benchmark ran on an Intel Core i7-14700F with 15.36 GiB RAM, using CPUs 0, 2, 4 and 6, one hardware thread per core, with four Tokio workers, a 400% CPU ceiling, lower scheduling priority and swap disabled for the entire process group. The watchdog stopped attempts on host swap writes, an OOM kill, less than 5 GiB available, or more than 1,100 MiB anonymous memory. Earlier interrupted attempts are excluded. The primary measurements below had zero host swap reads, swap writes and OOM kills.

## Hibernation

The release [scale_sweep example](../../crates/borril-eval/examples/scale_sweep.rs) populated independent SQLite databases with a completed scripted turn per agent and one daily schedule per 100 agents. Seeding used NORMAL synchronization. The 100,000-agent database was 216.3 MiB. SQLite quick_check passed and all 100,000 instance rows were hibernated. The measurement used fresh production daemon processes, the default allocator and six one-second samples after two seconds of settling. Every daemon reported zero resident instances and zero active turns. Sample histories were verified after measurement.

| Stored agents | Median daemon RSS (MiB) | Median PSS (MiB) |
| ---: | ---: | ---: |
| 0 | 25.03 | 22.45 |
| 1,000 | 27.03 | 24.44 |
| 10,000 | 38.12 | 35.54 |
| 100,000 | 42.26 | 39.68 |

The 17.23 MiB increase includes caches and code pages. Dividing it by the fleet size would imply a linear memory cost that these measurements do not support. This measures a restarted daemon. Two seconds after the separate burst, 493 instances were still resident and the daemon used 410.75 MiB RSS. We did not measure whether that process eventually returned to its startup footprint.

## Concurrent turns

One thousand Python tasks each dispatched to a distinct session. All 1,000 unique turns completed in 45.064 seconds, or 22.19 turns/s. Daemon peak RSS was 517.54 MiB. Completion was observed with `wait_turn` polling at 200 ms. The connection advertised 64 in-flight RPCs. Median observed latency was 44.96 s and p95 was 45.05 s. Those times include queueing and polling. The test cannot separate time spent waiting for a client RPC slot from time spent executing turns.

A separate `dispatch_stream` attempt at width 1,000 reported `stream_lost` before a terminal event. It was stopped on the first error. That leaves the streaming path unverified at this load. A lost subscription alone does not establish loss of persisted turns.

### Excluded tool barrier timings

In three additional trials a Python tool waited until all 1,000 distinct turns were blocked inside it. Each time the daemon reported 1,000 active turns and 1,000 pending callbacks, then all turns completed. These runs used zero group swap, with zero host swap writes or OOM kills. The host read 8, 1,197 and 5 previously swapped pages respectively. Their timings are excluded under the strict host-wide rule. The burst above cannot substitute for a clean 1,000-active-turn measurement.

## SIGKILL recovery

The test killed only its own daemon while 100 tool calls were blocked and 100 more turns were queued on the same sessions. Another 100 turns had already completed. The client reconnected 18.2 ms after SIGKILL. Within 2.76 seconds all interrupted and queued turn IDs had terminal records. All 100 queued turns completed, and all 100 interrupted calls failed with `RecoveryRequired`. The recorded tool invocation count stayed at 100. All previous completions survived. No duplicate terminal events appeared, a new turn succeeded and SQLite integrity_check passed.

## Evidence

[Measurement records](measurements.json) include selected log entries and the final memory guard counters for each run. Process IDs and a truncated diagnostic payload were omitted. The primary runs are `repeat` (idle memory), `burst` (client concurrency) and `restart` (recovery). The `idle` run seeded the databases separately. The `thousand` run records the stream failure. The excluded tool trials are `barrier`, `active` and `last`.

Memory values are in MiB except database bytes and group swap peak in bytes. The idle sample array lists RSS, proportional set size, private dirty memory and swap, in that order. Host swap counters count pages. Latency percentiles are in milliseconds. Guard elapsed time includes setup and shutdown.

### Release build

```sh
cargo build --offline --locked --release -j 1 -p borrild -p borril-cli -p borril-eval --features borrild/postgres,borril-cli/postgres --bin borrild --bin borril --example scale_sweep
```

Daemon SHA-256 was `a29ef5cb7898d2ef1913a73cc8769904a2cf4bec397142400214bfa10e0ba6ae`.
