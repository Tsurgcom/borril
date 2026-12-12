# Borril — Core Agent & Microkernel Specification (`v0.1`)

*Pure agentic engineering for `borril-kernel` and `borril-runtime`. Memory lives in [`memory-spec.md`](memory-spec.md); context projection & compaction live in [`compression.md`](compression.md).*

---

## 1. Mission, Design Principles & Embeddable API

Borril is an **ambitious, flexible, lightweight embeddable Rust agent core** developers drop directly into their own codebase — with zero-RAM idle durability, strict fencing, schema-validated typed tools, and rich item-lifecycle streaming out of the box.

### High-Level Rust Embedder API (`borril_runtime::prelude::*`)
- **`BorrilRuntime::builder()`**: defaults to in-memory SQLite (`.sqlite_file(path)` for durable WAL with `PRAGMA synchronous = FULL`), explicit `.provider(...)`, `.tool(T)`, `.agent(AgentDef)`, `.hooks(...)`, and `.build().await` (automatically reaps expired leases and wakes queued mail).
- **Typed `Tool` trait**: binds `name()`, `description()`, `type Args: DeserializeOwned + JsonSchema`, `effect() -> ToolEffect` (`ReadOnly | Mutating | Keyed(String)`), `approval() -> ApprovalPolicy` (`Never | OnRequest | Always`), and `call(args, cx: ToolCx) -> Result<ToolOutput, ToolError>` (`Model` | `Fatal` | `Suspend`). Arguments are validated against the generated JSON Schema before execution.
- **`AgentDef`**: concise builder (`AgentDef::new("tutor").model("anthropic/claude-sonnet-5").instructions("...").tools([...])`) generating a `TemplateSpec` with sane defaults (including a default `"ask"` port).
- **`Session` & `TurnStream`**: `rt.session("tutor", "user-42").send("hi")` returns a per-turn `Stream<Item = AgentEvent>` (message start/delta/end, reasoning delta, tool started/progress/finished, usage, retry, compaction, suspended, gap) terminating after its own turn; `.run("hi")` collects a `TurnResult { turn_id, text, output, outcome, usage, cost }`.

### Architectural Principles
1. **Code-First, Host-Driven:** Host code registers `AgentDef`/`Template`s, `Skill`s, `Tool`s, `Port`s, and lifecycle hooks programmatically. Zero filesystem-magic directory scanning, zero public client gateway/auth, and zero business-logic cron scheduler inside Borril.
2. **Pure Synchronous Kernel (`borril-kernel`):** Turn transitions, prompt projection, tool guardrails, compaction cut selection, verifier-gate loops, failover, and taint policies are pure synchronous Rust functions (`step(&mut InstanceState, KernelEvent) -> Vec<Effect>`) with **zero `async`, zero `tokio`, zero DB traits, and zero I/O**.
3. **Zero Ambient State & Explicit Opt-In Telemetry:** No `tokio::task_local!`, no thread-locals, no process-global `OnceLock` factories, and no implicit `OTEL_*` env-var sniffing in `BorrilRuntime::new`. Structured spans/events emit through the `tracing` crate; OTLP/HTTP export is gated behind the opt-in `otel` Cargo feature.
4. **Two Model Roles + Failover (`ModelPolicy`):** Each Template defines `primary` (reasoning/action), an optional `utility` model (used by append-only compaction / background review), and an optional `fallback` model.
5. **1 Scope/User = 1 Instance:** Multi-user shared single-agent sessions are explicitly out of scope. Need a separate session or user? Instantiate a separate `Instance` / `Session`.

---

## 2. Core Primitives

| Primitive | Role | Status |
| --- | --- | --- |
| **`Template`** | Immutable blueprint: persona, `ModelPolicy`, static `pinned_skills` & `available_skills`, `tools` (direct + deferred), `allowed_subagents`, `max_subagent_depth`, `CoreProfileSchema`, `SealPolicy`, `BudgetPolicy`, `auto_recall_vault` / `background_review`, and typed `Port`s. | Active (`v0.1`) |
| **`Instance`** | Durable Virtual Actor keyed by `(template_id, key)`. Owns a canonical linear `Frame`, a serialized FIFO mailbox, and instance-scoped `CoreProfile` and `Vault`. The runtime evicts the actor after idle. | Active (`v0.1`) |
| **`Subagent`** | Ephemeral supervised worker spawned by an `Instance` for a bounded task (`CleanRoom` or opt-in `WarmFork`), callable from host code or via built-in `spawn_subagent` over UDS. Returns a typed result and is destroyed immediately (zero durable state). | Active (`v0.1`) |
| **`Port`** | Typed entrypoint/contract on a `Template` (`input_schema`, `output_schema`, `stream_mode`, optional `reasoning_effort`, optional host `VerifierGate`, `max_gate_retries`). | Active (`v0.1`) |
| **`Skill`** | Immutable global procedure registered by the host. Attached statically to Templates as `pinned_skills` (always in Layer 1) or `available_skills` (1-line index; pulled into Layer 3 via `borril_load_skill`). Instances **cannot** create, edit, or remove skills. | Active (`v0.1`) |
| **`Tool`** | Stateless host-registered async handler (or Borril built-in) with declarative `ConcurrencyClass` (`ReadOnlyParallel`, `Exclusive`, `ResourceKeyed(key)`) and `TrustLevel` (`Trusted`, `UntrustedExternal`). | Active (`v0.1`) |
| **`Mount` (Native MCP Pool)** | Optional external MCP server registry metadata (`registry.register_mount` is accepted over UDS); lazy-connected pooled MCP runtime execution and `McpRecoveryGate` are not yet implemented. | **Planned** |
| **`Bus`** | Zero-overhead in-process messaging (`bus.send` / `send_to_instance`) backed by durable Mailboxes + `tokio::sync::mpsc` wakeups — zero TCP ports. External A2A is strictly an optional perimeter adapter outside the core. | Active (`v0.1`) |
| **Lifecycle Hooks** | Pi-durable-style host callbacks over UDS (`before_provider_request`, `before_tool`, `after_tool`, `on_yield`, `before_compact`, `after_compact`) for policy, auditing, redaction, and turn orchestration without bloating the kernel. | Active (`v0.1`) |

### Built-In Runtime Tools
`borril-runtime` provides five built-in tools wired automatically when the corresponding Template capabilities are present:
- **`borril_tool_search`** — searches and hydrates deferred tool schemas on demand (enabled when a Template declares `deferred: true` tools).
- **`borril_load_skill`** — loads the full markdown body of an `available_skills` entry into Layer 3 on demand.
- **`borril_read_artifact`** — reads spilled tool output artifacts by `artifact_id` and byte range.
- **`borril_vault_recall`** — performs 0-LLM SQLite FTS5 episodic memory recall against the Instance's isolated `Vault`.
- **`spawn_subagent`** — spawns a supervised `CleanRoom` or `WarmFork` child Subagent (enabled when `allowed_subagents` is non-empty), routed transparently over UDS when invoked by daemon-hosted agents.

---

## 3. Instance Lifecycle & Race-Free 0-RAM Hibernation

```text
                  host dispatch / bus msg
  [HIBERNATED] ─────────────────────────────► [ACTIVE] ◄──┐
   (0 B RAM)                                 (drains      │ more queued
       ▲                                     Mailbox;     │ in Mailbox
       │                                     append-only  │
       │         needs human/host approval   compaction   └───────┘
       │       ┌─────────────────────────────if needed)
       │       ▼                                 │
       │  [SUSPENDED] ──(host resume/edit)──────►│
       │  (0 B RAM,                              │ mailbox empty + idle timeout
       │   waiting)                              ▼
       └──────────(residency gate & evict)───────┘
```
*When the mailbox drains and `idle_evict_ms` elapses, the runtime can evict the actor to `HIBERNATED` without an LLM call. Daemon-wide idle resource use is a separate measurement. Cache-aware idle sealing is planned. [Compression](compression.md)*

### Concurrency, Durability & Passivation Invariants
- **Non-Blocking Actor Loop & Unbounded Control Path:** Compaction, lifecycle hooks (all bounded by `hook_timeout`), vault auto-recall, and prewarm session opening run as spawned tasks posting events back so cancellation and periodic lease renewal never stall. `cancel()` and `shutdown_with_timeout()` deliver control signals over an unbounded control channel without holding the `residents` lock across `.await`, and cancel non-resident `'suspended'` instances directly in the store.
- **Per-Root-Turn Budgets:** Each root `MailboxPop` or `HostResume` allocates a fresh `ExecutionTreeBudget`, so warm instances execute unlimited sequential turns without exhausting a residency-scoped counter.
- **Race-Free Residency-Gated Passivation:** Idle eviction holds the `residency_gate` write guard and per-instance lock across the entire teardown, drains `cmd_rx`, and re-checks the durable mailbox before releasing the SQLite lease so concurrent dispatches are never dropped.
- **Dynamic Scoped Tool Resolution:** `register_template` resolves permitted tool handlers dynamically at turn time (strictly intersected with `template.tools`), so late-registered tools become visible without re-registering templates.
- **Crash Reconciliation & Panic Safety:** Actor panics/aborts release leases via `release_lease_on_crash_fenced` with poison-pill attempt counting; the reaper only reaps expired leases (`lease_expires_at_ms < now`) and wakes queued instances automatically on boot.

---

## 4. The Pure Turn State Machine (`borril-kernel`)

Each Mailbox message executes a bounded Turn:

1. **Hydrate & Project:** Assemble the strictly append-only 3-layer `ProjectedRequest` (`ProjectedBlock` + `ContextFragment`) from entries after `checkpoint_seq` plus `HostTruth` baseline, `CoreProfile`, optional `compaction_summary`, and ephemeral `recalled_context`. Mid-session `HostTruth` changes append as diff-only deltas to Layer 3.
2. **Pre-Call Checks & Pi-Style Append-Only Compaction:** Enforce `CancellationToken`, `ExecutionTreeBudget`, and context budget. If calibrated token usage exceeds `max_context_tokens - compact_reserve_tokens` (or once reactively on provider `ContextOverflow`), emit `Effect::CompactContext`, summarize the oldest safe prefix without splitting tool call/result pairs, advance `checkpoint_seq`, and continue without mutating historical entries.
3. **Stream Model Call, Failover & Pre-Output Steering (Eve Pattern):**
   - Run optional `before_provider_request` UDS hook before dispatch.
   - If a steering message arrives mid-stream, abort and absorb it **only while** `!output_started && !tool_input_started && !side_effects_started`. Once visible output or tool input begins, defer the steer until after the current tool batch settles.
   - On exhausted transient retries or provider refusal (`StopReason::ContentFilter` / `ContentFiltered`), deterministically fail over to `ModelPolicy.fallback` (if configured); otherwise fail cleanly with `FailureCode::ContentFiltered` or `FailureCode::ModelFatal`.
4. **Truncated-Call Quarantine (Pi Pattern):**
   - If `stop_reason == Length`, **reject all tool calls** in that message without executing (partial JSON salvage must never trigger corrupt side effects).
5. **Persist-Before-Execute, Schema Validation, Approval Policy & Deterministic Tool Execution:**
   - Durably commit assistant `tool_calls` before executing side effects.
   - Validate arguments against each tool's JSON Schema (and reject provider `_truncated_raw` salvage) BEFORE approval or execution; invalid arguments return a model-readable error without running the handler.
   - Speculative mid-stream execution is **off by default** (`speculative_execution: false`); even when opted in, it runs only for tools explicitly marked `speculative_safe`, never for `spawn_subagent`, never under hooks/approvals/taint, and deduplicated across retries.
   - Source-order `Exclusive` boundaries are enforced BEFORE `before_tool` hooks so hook latency never reorders exclusive calls ahead of earlier reads.
   - Per-call tool timeout (default 30s), per-tool `ApprovalPolicy` (`Never | OnRequest | Always`) + `approve_for_session`, raw-value secret redaction before JSON escaping (including tool args in traces), and error output capping.
   - `FenceScrubber` is **off by default** (opt-in via `scrub_tags`), and an unclosed tag is flushed verbatim on stream end instead of swallowing persisted output.
6. **3-Tier Tool Output Hygiene (Hermes + Pi + Eve Pattern):**
   - **Redact before slice:** Scrub registered secrets *before* any truncation so slicing never leaves half a secret.
   - **Bounded streaming:** `OutputAccumulator` keeps a capped rolling buffer (2× inline cap) to prevent runaway tool OOMs.
   - **Spill to artifact:** Outputs exceeding `max_inline_bytes` spill to a stored artifact; the `Frame` receives a compact structural preview + artifact handle (`borril_read_artifact`).
7. **Pure Tool-Loop Guardrails (Hermes + ZeroClaw Pattern):**
   - Streaming zero-alloc order-invariant JSON hashing (`hash_value_into`) over `(tool_name, canonical_args)`.
   - Detects: (a) exact-arg failure streaks (warn → refuse/steer), (b) period-2..4 cycles `(A,B,A,B)`, (c) **identifier-stripped successful-replay** loops, and (d) byte-identical repeat result stubbing.
   - Enforces hard `max_steps_per_turn` and `max_turn_tokens` ceilings with typed `FailureCode::BudgetExhausted` exits.
8. **Persistent Cross-Turn Taint & First-Class `Suspend`:**
   - Any output from an `UntrustedExternal` tool latches `tainted = true` in durable entry metadata, persisting across turns and hydrations. While tainted, `CoreProfile`/`Vault` writes are blocked and mutating (`Exclusive` / `ResourceKeyed`) tools suspend for explicit approval (`kind: "tainted_tool_approval"`).
   - A tool, hook, or policy may emit `Suspend(PendingInteraction)`. State persists, `on_yield` runs if registered, and the actor can evict in `SUSPENDED` and resume on `Resume(interaction_id, Approve | Reject | Edit(new_args))`.
9. **Port Verifier Gate at Exit (Non-Blind Retries):**
   - Validate output against `Port.output_schema` + optional host `VerifierGate`.
   - `GateVerdict::Fail { diagnostics, retryable }` appends structured `FragmentKind::GateFeedback` and retries up to `max_gate_retries` **only when `retryable == true`**. Non-retryable failures or exhausted retries emit typed `TurnOutcome::GateFailed { last_draft, diagnostics }` — never unverified output.

---

## 5. Closed Learning Loop & Observability

- **Eve-Style Auto-Recall Outside History:** Templates may enable `auto_recall_vault: true` (`auto_recall_limit`, default `5`). Before each turn's model call, `borril-runtime` queries SQLite FTS5 and injects relevant memories into `ProjectedRequest.recalled_context` (outside `FrameLog`), keeping recalled snippets fresh and preventing compaction from re-summarizing ephemeral recall.
- **Hermes-Style Background Review (`WarmFork`):** Templates may enable `background_review: true` to spawn a non-blocking ephemeral `WarmFork` review subagent after turn completion, inspecting the warm prefix to distill lessons into `Vault` / `CoreProfile` without delaying the user response.
- **OpenTelemetry GenAI Semantic Conventions Export:** `TelemetryExporter` emits OTLP/HTTP JSON (`OTEL_EXPORTER_OTLP_ENDPOINT`) and/or local JSONL (`BORRIL_OTEL_FILE`) spans using standard `gen_ai.*` attributes (`gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.request.model`, token/cache usage, tool metadata, deterministic `trace_id` per `root_turn_id`) with zero ambient globals.

---

## 6. Supervised Subagents & Inter-Agent `Bus`

### 6.1 Spawn Modes
- **`SpawnMode::CleanRoom { brief }` (Default):** Fresh disposable `Frame` built strictly from the Subagent Template + explicit typed brief. Quarantines messy iteration out of the parent's `Frame`.
- **`SpawnMode::WarmFork { brief }` (Opt-In):** O(1) Copy-on-Write read-only fork of the parent's cached Layer 1+2+3 prefix, enabling critics/reviewers to inspect the parent's context at cache-read discount before exiting.

### 6.2 Supervision, Budgets & Safety
- **Root-Reserved `ExecutionTreeBudget` (ZeroClaw Pattern):** Shared `Arc<AtomicUsize>` CAS counter across root + descendants. Children fail at `remaining == 1`; only root claims slot #1 for `FinalCompletion`, guaranteeing the root always gets a final summary turn.
- **Monotonic Privilege Narrowing:** Children can only tighten tools, skills, permissions, and depth (`max_subagent_depth`). Never escalate.
- **Batch `PrefixCacheGate` (Hermes Pattern):** When spawning parallel sibling Subagents sharing a prefix, sibling #0 leads while siblings #1..N stagger by one TTFT to hit warm cache.
- **Async-Safe RAII Rollback (Codex Pattern):** `AbortOnDropHandle` + `TaskTracker` + drop cleanup ensure cancelled spawns never leak tasks, slots, or active subagent entries.
- **Taint Inheritance, Fan-Out Cap & HITL Timeout:** `spawn_subagent` is `Exclusive` (gated by the parent's taint gate), children inherit parent taint, concurrent children per root instance are bounded by `max_subagent_fanout` (default `8`), and proxied HITL waits are bounded by `hitl_proxy_timeout` (default `300s`). `CancelScope::Tree` cascades cancellation across all descendants; `CancelScope::Turn` cancels only the active turn.
- **Local `Bus` (`bus.send` / `send_to_instance`):** Appends directly to the target Instance's durable Mailbox and pokes its `tokio::sync::mpsc` wakeup — transparently hydrating `HIBERNATED` targets with zero TCP ports.
