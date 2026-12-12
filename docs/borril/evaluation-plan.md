# Borril evaluation and competitive benchmarks

Borril's first comparative claim should cover verified repository work, cost and recovery for a named workload. Adopt this protocol before running the comparisons so the result determines the claim.

## Baselines

These are release anchors checked on 2026-12-12. Record the installed binary, commit, protocol and any extensions when the tests run.

| Harness | Capabilities to measure |
| --- | --- |
| Pi 1.10.0 | Small core and fast onboarding, branching sessions, model switching, extension ergonomics, JSON/RPC/SDK access. Record any added delegation extension and the external isolation profile. [Changelog](https://pi.dev/changelog) · [Security](https://docs.pi.dev/latest/security) |
| Hermes Agent 1.0.2 | Guided setup, background delegation with restart delivery, optional worktrees, and persistent Kanban dependencies and worker fencing. Record the gateway and dispatch configuration. [Release](https://github.com/NousResearch/hermes-agent/releases/tag/v1.0.2) · [Delegation](https://hermesagent.com/docs/user-guide/features/delegation) · [Worker lanes](https://hermesagent.com/docs/user-guide/features/kanban-worker-lanes) |
| Codex CLI 0.177.3 | Interactive and unattended operation, resume/fork, sandbox approvals, subagents and App Server integrations. Use its public loop and lifecycle APIs to identify equivalent Borril behaviors. [Release](https://github.com/openai/codex/releases/tag/rust-v0.177.3) · [Agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/) · [App Server](https://learn.chatgpt.com/docs/app-server) |
| Borril | Current local runtime plus the planned packaged developer CLI. Begin with one agent and add width 2, 4 and 8 variants under the same aggregate token, wall-clock, tool and spend caps. [Implementation roadmap](roadmap.md) |

## Experimental design

1. **Matched model.** Pin the same model snapshots, effort, tool capabilities, task image and repo commit, test permissions, network and limits. Include at least two shared model families where supported. Keep each harness's native execution mechanisms. Record unsupported cells, exact tool/schema differences, timeouts, and retries. Report matched combinations with enough coverage for inference.
2. **Native configurations.** Run supported defaults and label every model, permission profile, integration and extension. Measure the whole developer experience from fresh install through the verified result. Keep native results separate from matched-model attribution.
3. **Task selection.** Use a pinned Terminal-Bench 4.1 release, public SWE-bench Pro v2 with a documented task audit, and sealed Borril holdouts for cumulative edits, approval and resume, duplicate delivery, handoffs and repository maintenance. Keep an untuned holdout set and preregister any exclusions. Publish public full-set and audited-subset results separately. Start with benign tasks and isolated fixtures. [Terminal-Bench](https://www.tbench.ai/) · [SWE-bench Pro v2](https://labs.scale.com/blog/swe-bench-pro-v2) · [Public task audit](https://openai.com/index/separating-signal-from-noise-coding-evaluations/)
4. **Independent grading.** Grade final state and required artifacts in a grader the agent cannot edit. Verify the grader on a known passing and deliberately incorrect solution. Randomize run order and repeat tasks with fresh state. Size repetitions and task count in a pilot based on observed variance, then freeze the protocol. Publish paired task-level bootstrap intervals and report model interactions.
5. **Delegation ablations.** Stratify by sequential and decomposable tasks. Compare single agent, independent workers and coordinator with verification under the same total budget. Record wait time, integration conflicts, coordination tokens, verification outcomes and failed children. Retain the simplest mode which meets targets per workload.
6. **Operational and fault runs.** Measure install time, approval/operator minutes, policy denials, reconnect behavior and bounded resource use. In deterministic integration fixtures, inject process loss before claim, around effect dispatch and receipt, around durable commit, during approval, and while replaying to reconnecting clients. Score the resulting state, number of external effects and number of terminal outcomes by accepted request. Include controlled duplicate delivery and overload.

Report verified solve rate, repeated-pass reliability (`pass^k` with `k` and estimator), total attempted cost divided by verified completions, p50/p95/p99 latency, human interventions, token and cache usage, duplicate and ambiguous outcomes, and recovery time. A cell with zero verified completions has undefined cost per completion. Keep failure categories and denominators visible. Ship an immutable run manifest containing model snapshots, provider settings, binary IDs, environment digest, task and grader versions, limits, prices, seeds where valid, raw state needed to reproduce the outcome and redacted traces.

## Comparative claim rule

Freeze a minimum worthwhile improvement after the pilot and before the held-out runs. An initial proposed bar is either a five-percentage-point gain in verified completion at comparable cost, or at least a 15% decrease in cost per verified completion with completion noninferior within two percentage points. Use paired 95% confidence intervals to check the chosen comparison against the practical margin and to check noninferiority. Predeclare how multi-suite and multi-baseline comparisons are handled. Claim a win only for the eligible workload and comparator. Also require the stated recovery and authorization gates. Publish null, inconclusive and unfavorable results with the same protocol. The existing scripted evaluator and the capacity probe establish engineering baselines. Live comparative scores are pending. [Borril eval implementation](../../borril/crates/borril-eval/src)

## Local capacity probe

The probe runs a configurable number of distinct, single-turn sessions on a fresh SQLite file at bounded caller concurrency. It checks each scripted terminal reply, shuts down the runtime and reopens the file to inspect every instance and verify its queue is drained. Timed turn latency begins when each request enters the active concurrency window. Setup, shutdown and reopen are excluded from throughput. The probe uses a scripted provider and no tools or daemon transport. [Probe source](../../borril/crates/borril-eval/examples/capacity_probe.rs)

```sh
cargo build --locked --manifest-path borril/Cargo.toml -p borril-eval --example capacity_probe
probe_root=$(mktemp -d)
borril/target/debug/examples/capacity_probe 1000 1 "$probe_root/serial"
borril/target/debug/examples/capacity_probe 1000 32 "$probe_root/width32"
```

Pass a fresh output directory for each run. The probe leaves each SQLite database available for inspection. Record build profile, CPU/affinity, filesystem, configuration and raw JSON. Repeat and alternate conditions before interpreting small differences. For future scale runs, independently sweep idle persisted IDs, queued work, active model and tool requests and child jobs. Measure completed jobs/s and provider quotas alongside saturation, queue latency, memory growth, fairness and recovery.

### Recorded baseline

Three runs per width, 1,000 verified turns and reopened instances per run. Linux 7.3.6, Intel i7-14700F, affinity CPUs 0–27, Rust 1.100.1 debug build, SQLite default `synchronous=FULL`, databases under `/tmp` on tmpfs. Medians across the three reported runs are rounded below. These measurements describe local runtime and SQLite overhead during clean reopen. Production disk latency, hard-crash recovery and provider or tool latency require separate runs.

| Caller concurrency | Turns/s | Turn p95 | Turn p99 | Reopen and inspect 1,000 |
| --- | --- | --- | --- | --- |
| 1 | 504 | 2.48 ms | 2.77 ms | 192 ms |
| 32 | 1,292 | 30.97 ms | 33.78 ms | 189 ms |
