# Borril production roadmap

Borril is an industrial harness that developers embed to build and operate agent products. The first complete journey is installing Borril, selecting a personal or work preset, attaching a typed tool and inspecting a verified result. The first application integration is one persistent personal agent per Superstudy learner. A repository task and a CLI are integration fixtures for work agents, tooling, and recovery. Expand delegation and fleet capacity when measured results justify it. [Developer presets and context lifecycle](agent-profiles.md)

## What exists today

Borril has a deterministic Rust kernel, streaming provider adapters, an embeddable actor runtime, a SQLite store, a local Unix socket and stdio daemon, a Python SDK, and scripted regression tests. The daemon executable accepts server options. It still needs a developer-facing CLI and a packaged, reproducible path from install to running and resuming a repository task. The current SQLite backend uses a single mutex-protected connection and the daemon uses a local DB lock. Treat it as one local trust domain. [Daemon entry point](../../borril/crates/borrild/src/main.rs) · [SQLite store](../../borril/crates/borril-runtime/src/store/sqlite.rs) · [Protocol](protocol.md)

| Boundary | Observed limitation | Required behavior |
| --- | --- | --- |
| Process restart | Definitions live in runtime registries. Startup does one bounded wake pass. Pending instances can be skipped when their definitions are missing or their leases have yet to expire. | Load and validate versioned definitions before declaring readiness. Reconcile continuously in bounded pages, including expired claims and missing bindings. Surface an actionable blocked state. |
| External tool effects | The mailbox can requeue an envelope. A DB fence guards state writes but cannot fence an external service by itself. | Record the logical effect and policy decision before dispatch. Reuse a stable effect ID for retries and require a tool receipt or reconciliation for ambiguous outcomes. |
| Reconnection | The daemon starts live fanout from dispatch and resume requests. A recovered worker can commit events without the original connection. | Read committed transitions from the outbox by cursor and attach independently of dispatch. Deliver one terminal result through replay and expose expired cursors explicitly. |
| Tool permissions | UDS peer checks and host/observer roles are local daemon controls. They currently share access to data within the daemon. | Bind resource reads, tool calls, artifacts, approvals and cancellation to a workspace identity. Enforce worker file and network permissions at the execution boundary. |
| Nested delegation | Children hold per-root permits while waiting. A saturated root can leave every descendant waiting for a permit. | Admit runnable work in bounded stages, release capacity while waiting, and account for reservations across the tree. |
| Context failover | Root and child initialize the compaction threshold from the primary provider's context window. | Recompute usable context for the provider actually selected. Cover switching to a smaller model and restoring a suspended turn. |
| Fleet accounting | Per-instance subscription state and per-root throttle maps can outlive activity. Provider concurrency, dormant identity count, and completed work are different load dimensions. | Bound cached state and track memory slope after idle eviction. Publish distinct capacity measurements with workload and configuration. |

[Runtime and recovery](../../borril/crates/borril-runtime/src/runtime.rs) · [Mailbox and commits](../../borril/crates/borril-runtime/src/store/sqlite.rs) · [Event routing and connection roles](../../borril/crates/borrild/src/server.rs) · [Kernel model dispatch](../../borril/crates/borril-kernel/src/step.rs)

## Target architecture

| Component | Owns |
| --- | --- |
| CLI, Python SDK and host UI | A shared versioned protocol for creating and listing sessions, streaming, steering, canceling, approving, reattaching and exporting a result. The CLI serves humans and automation through interactive and JSON modes. |
| Daemon and workspace configuration | Versioned definitions and provider bindings, OS identity and workspace scope, protocol capabilities, readiness, migration and retention. Store secret references separately from saved session data. |
| Runtime and kernel | Deterministic transitions, run and parent-child IDs, step and budget accounting, provider-neutral prompt projection, lifecycle and retry classification. Persist task state and artifact references independently of projected model context. |
| Store and scheduler | Claim leases and fences, mailbox and effect ledger, atomic state and outbox commits, reconciliation and queue admission. Keep SQLite for local use. Add a second store only after the recovery contract and conformance tests exist. |
| Model adapters and tool workers | Report provider capabilities and usage by model. Run tools with scoped workspace permissions, bounded IO and explicit external effects. Store large outputs as authorized artifacts. |
| Independent verification and evaluation | Grade the resulting workspace or application state. Keep acceptance checks outside the editing agent's control and attach evidence to completed work. Publish pinned results with costs, uncertainty and failure counts. |

A turn records its template, policy and graph versions. Authorization checks the current grant before executing, so revocation remains effective for an older turn. A request ID plus payload fingerprint distinguishes an exact retry from a conflicting reuse. Stream deltas provide responsive output. Committed cursor events provide the recoverable view of state.

## Delivery order and release gates

The numbers below are proposed acceptance targets or load-test points. They should be revised using a documented baseline before becoming service commitments.

| Milestone | Deliverable | Exit evidence |
| --- | --- | --- |
| 0. First embeddable agent | Package the daemon and SDK. Ship Rust and Python presets, typed-tool examples, offline and live-provider quickstarts, and a small `doctor`/`run` CLI. Add a Superstudy-shaped host fixture and a work fixture with isolated file read, search, patch and test execution. | On clean supported machines, p90 install-to-offline-turn ≤5 minutes. The same preset resolves consistently across Rust, Python and the daemon. CI verifies a stored learner turn and a separately graded work artifact from installed builds. |
| 1. Safe local recovery | Persist workspace definitions, implement paginated periodic reconciliation, use the store outbox for reattachment, and add effect intents and receipts. Track outstanding approvals by turn, effect ID, principal, policy and argument digest. | Kill/restart with unexpired leases and more than 256 pending IDs. Every accepted ID reaches terminal, suspended, or explicitly blocked reconciliation state. Observe zero duplicated local fixture effects, no automatic repeat of ambiguous external effects, one durable terminal result and cursor replay across suspend/resume. |
| 2. Personal continuity | Use model-specific compaction, versioned prompts, and scoped memory with deletion/export. Pilot cache-aware idle sealing on a supported provider with an explicit budget. Integrate the learner lifecycle in Superstudy. | Learner state survives restart, host truth overrides obsolete memory, and memory stays scoped to its owner. Fake-clock and live cache tests establish correctness. Billable idle work needs a measured cost or latency gain at equivalent quality. |
| 3. Team execution | Add durable parent/child edges, typed task inputs and result artifacts, bounded stage admission, join/cancel propagation, isolated workspaces for parallel edits and deterministic integration. Use independent verifiers on eligible tasks. | Nested work progresses with width 1 and when all slots are occupied. A failed child is visible after restart. Width 2–8 ships per workload only where it improves verified outcomes or time-to-result at the same total budget. |
| 4. Managed fleet pilot | Introduce authenticated workspace principals, per-tenant quotas, worker leases and bounded queues. Implement a multi-worker store if SQLite is the measured bottleneck. Add backup/restore, audit events, workload isolation checks and operations runbooks. | Record 100/1,000/10,000 runnable-turn load points in a synthetic sweep, and separate 100,000 persisted idle IDs from simultaneously active provider work. Publish queue delays, throughput, memory, restart recovery, cross-tenant denial results and provider quota behavior. Advance a load tier only while the declared workload SLOs hold. |
| 5. Proven competitive release | Replay pinned comparisons of Pi, Hermes and Codex. Ship supported deployment matrices, compatibility gates, migration rollback drills, a changelog and independent eval results. | Apply the comparative claim rules in the benchmark plan. Publish the hardware, workload, model snapshots, release IDs and observed limits for every performance claim. |

Milestones 0 and 1 can proceed in parallel. The install and CLI flow can ship as a preview with recovery limitations documented. General availability requires the recovery and isolation gates relevant to that deployment. Cross-workspace worker sharing depends on identity-aware policy checks and store conformance. Marketplace extensions, broad connector support, rich UI, learned routing and autonomous memory updates wait until the relevant execution, cost or product baseline exists.

## First implementation queue

1. Extend the Rust presets into Python and the daemon contract. Package the runtime interfaces and implement `doctor` and `run` with explicit config, database path, model selection, durable ID and stable exit status. Test a clean install with a typed tool and independent fixture grader.
2. Implement a reusable `attach` path using a durable cursor. Cover reconnect during a live turn, reconnect after completion, and suspend→resume→complete replay from cursor zero.
3. Persist the definition and policy binding used by an accepted turn. Add readiness after loading definitions and repeat the bounded reconciliation pass; distinguish locally recoverable work from unavailable external callbacks.
4. Add a persistent effect intent and receipt for one mutating fixture tool. Simulate process loss after dispatch and before receipt and surface an operator-visible reconciliation state.
5. Add the read/search/patch/test profile with scoped file and process permissions. Verify a successful path, denied writes outside the fixture workspace and restart behavior through the CLI.
6. Fix nested fanout admission. Measure relevant direct-path latency and keep the single-worker case as the regression baseline. Model-specific fallback compaction is covered in the [compaction specification](compression.md).

The durable, versioned identities and structured artifacts are what allow additional workers to take over safely. The first comparative target is faster or cheaper externally verified repository work with reliable interruption recovery. See the [evaluation protocol and capacity baseline](evaluation-plan.md) and [research behind the release gates](production-research.md).
