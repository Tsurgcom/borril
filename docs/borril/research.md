# Cross-Framework Agent Engineering Research (For Borril)

> **Status: Historical Reference.** This document records the pre-implementation source-code survey that informed Borril's architecture. For the exact `v0.1` implementation (including `rusqlite` SQLite WAL + FTS5 with Postgres **Planned**, strictly append-only Pi-style compaction replacing cache-busting old-tool collapse, and native MCP pool marked **Planned**), see [`README.md`](README.md) and the individual specifications.

Deep source-code comparison of five production agent runtimes cloned in `.scratch/`:
- **Hermes Agent** (`NousResearch/hermes-agent`, Python)
- **Eve** (`vercel/eve`, TypeScript)
- **Pi** (`earendil-works/pi`, TypeScript)
- **Codex** (`openai/codex` / `codex-rs`, Rust)
- **ZeroClaw** (`zeroclaw-labs/zeroclaw`, Rust)

*Scope: strictly core agentic engineering and runtime internals (excluding chat connectors, CLI/TUI cosmetics, and provider HTTP wire adapters).*

---

## 1. Executive Comparison Matrix

| Dimension | Hermes (Python) | Eve (TS) | Pi (TS) | Codex (Rust) | ZeroClaw (Rust) |
| --- | --- | --- | --- | --- | --- |
| **Core Loop & State** | Sync phase-table loop (`conversation_loop.py`) + mixin facade | **Pure sync zero-I/O kernel** (`decideNext -> NextEffect`) + middleware onion | Tiny 2-level async loop (`pi-agent-core`) + heavy `AgentSession` orchestrator | `Submission`/`Event` channels + `tokio::select! { biased }` + single `ActiveTurn` | Single `run_tool_call_loop_impl` + trait microkernel + `RuntimeCapabilities` |
| **Skills** | `SKILL.md` dirs; Tier-1 index + full `skill_view` + runtime `skill_manage` + background `Curator` | `skills/` dirs/files; SHA-256 rev tracking + mid-session hot-reload staleness notice | `SKILL.md` XML index; model reads via `read` or `/skill:<name>` user-msg expansion | `AGENTS.md` walk + `SKILL.md` 2%-window budgeted catalog + implicit shell-usage detection | `SKILL.md` (5 origins, symlink-free `cap-std` audit) + `Compact`/`Full` + auto-review fork |
| **Tools & Parallelism** | Ordered conflict-aware batch segments (path R/W locks) + BM25 `tool_search` bridge | `Promise.allSettled` + `search`/`call` deferred catalog + intent-before-effect checkpoint | Preflight serial → `Promise.all` + per-file `realpath` queue + 5-tier `ToolExposure` + QuickJS codemode | **Single `Arc<RwLock<()>>` barrier** (`read`=parallel, `write`=exclusive) + `FuturesOrdered` + V8 codemode | `join_all` unless `file_edit`/approval/`tool_search` + **compile-time `ScopedToolRegistry`** |
| **Tool Output Hygiene** | 3-tier: redact-before-slice → window-scaled disk spill → per-turn aggregate cap | `offloadContent` (>20KB → disk + `jsonShape()` preview) + FIFO 100MB eviction | `OutputAccumulator` (2× rolling ring + `.log` spill) + head/tail UTF-8 safe | Middle truncation (20% serialization allowance) + `HookOutputSpiller` | 2/3 head + 1/3 tail (`nudge_around_image_marker`) + optional HMAC-SHA256 receipts |
| **MCP Strategy** | Dedicated asyncio loop + per-profile `MCPManager` + idle stdio recycling | `McpClientPool` (ref-counted lease, 60s idle eviction, LRU 128) + principal-keyed catalog cache | Default `"codemode"` exposure + lazy connect via `reachesTools(input)` | `McpConnectionPool` sharing stdio processes via `codex/connectionLease` | `DeferredMcpToolStub` + `tool_search` + **`McpRecoveryGate`** (outcome-unknown barrier) |
| **Memory** | 4 tiers: frozen `MEMORY.md`/`USER.md` + Skills + **0-LLM SQLite FTS5** + external plugin | Slot-based providers + CAS flat file + **`supersede: "append"`** + cross-principal block | Deliberately none (`AGENTS.md` + branch-scoped JSONL `CustomEntry`) | 2-phase async pipeline + git-diff short-circuit + citation feedback + **`Polluted` taint** | SQLite WAL+FTS5+vector + time decay/MMR + `ScannedMemory` + `AgentScoped`/`PrincipalPlane` |
| **Prompt-Cache Tricks** | 4 breakpoints, adaptive `5m→1h` TTL, economic warmer, `PrefixCacheGate`, side-channels | 3 breakpoints, turn-anchored append-only memory, deferred catalog, calibrated delta tokens | **Delta `SystemMessage` sections & tool deltas**, `cacheRetention: "none"` on aux, sleep-guarded warmer | **Diff-only `WorldState`**, incremental tools, **UUIDv5 synthetic repair IDs**, non-mutating projection | Clock excluded from system prompt, frozen `IdentitySnapshot`, user-attached memory preamble |
| **Compaction** | **0-LLM dedup/prune first** → structured LLM summary → local template fallback + speculative prep | Blocking memory flush → OpenAI native OR **3-stage text fallback** (`tail`→`text-tail`→`summary`) + `assertFixpoint` | Cut-point walk (split-turn aware) + deterministic `<read-files>`/`<modified-files>` + `ContextEditEntry` | Pre-prune → local or Remote V2 → **speculative background compaction** keyed by `history_version` | **No LLM summary** — non-destructive old-tool collapse + drop whole oldest turns + owner-tracked breadcrumb |
| **Sessions & Hibernation** | SQLite WAL + fenced `DurableTurnLease` + resident Python `AIAgent`s + `malloc_trim(0)` reaper | **CAS-fenced virtual actor** + 16-msg SHA-256 chunks (2-gen GC) + transactional outbox + `wakeAt` | Append-only v3 JSONL **tree** (`id`/`parentId`, branching/forking) + `ContextEditEntry` tombstones | Append-only JSONL (`.jsonl.zst` cold compression) + rollback tombstones + **residency-gated eviction** | `SessionActorQueue` (`Semaphore(1)` + generations) + SQLite `AcpSessionStore` + `(pid, boot_id)` reaper |
| **Subagents** | Isolated `AIAgent` + `PrefixCacheGate` + sync/background + git worktrees + depth/concurrency caps | Fresh fenced actors + **HITL proxying up parent tree** + recursive teardown + usage rollup | Not in core; reference extension spawns `pi --mode json` subprocesses | Full V2/V3 virtual-actor tree + `OwnedRwLockReadGuard` passivation + **`PendingSpawn` RAII rollback** | 3 mechanisms (depth-1 subagent, named delegate, peer) + **root-reserved `ExecutionTreeBudget`** |
| **Auxiliary LLM Calls** | 15+ task slots (8.1k-line `auxiliary_client.py`!) | Centralized `decideFor(purpose)` on fast model (`model-selection`, `tool-approval`, `agent-routing`) | Minimal: compaction, branch summary, cache warm, virtual router | Guardian reviewer pool (delta cache!), code review, compaction, memory P1/P2, startup prewarm | Memory consolidation, skill review/creator, auto-title, graceful summary; **0-LLM query classifier** |

---

## 2. The 8 Convergent Laws of Modern Agent Engineering

Across all five codebases, the same battle-tested patterns independently converged — and the same antipatterns caused the worst maintenance pain:

### Law 1: Pure Synchronous Decision Kernel + Zero Ambient Context
- **Best pattern (`eve`):** Put the entire state machine (`decideNext`, `decideAfterModel`, `reduceWorkPhase`, `sessionWait`) in **pure, synchronous functions** with zero `async`, zero storage traits, and zero I/O — enforced by CI architecture checks (`guard:invariants`).
- **Biggest universal bug source (`hermes`, `eve`, `zeroclaw`):** Ambient thread/task-local state (`ContextVar`, `AsyncLocalStorage`, `tokio::task_local!`). Hermes accumulated dozens of cross-profile leak bugs; ZeroClaw's ~12 `task_local!` statics silently vanish across `tokio::spawn`.
- **Rule for Borril:** **Zero `task_local!`, zero `OnceLock` global factories.** Pass an explicit immutable `&ActorContext` struct into every turn, tool, and spawned task.

### Law 2: Race-Free Virtual-Actor Hibernation (`0 B` Idle RAM)
- **Codex's Residency Gate (`codex_thread.rs`, `residency.rs`):** Every queued `Submission` carries an `OwnedRwLockReadGuard<()>` against the actor's `residency_gate`. Idle passivation simply calls `try_write_owned()` — returning `Busy` if *any* mail is in flight, or draining unread mail back to storage and evicting cleanly with zero race conditions.
- **Eve's CAS-Fenced Actor + Transactional Outbox (`fenced-actor.ts`):** Single-writer monotonic `fence` + lease heartbeat + atomic `pending_lines` outbox + `wake_at` timer (improved in Borril with a real SQLite/Postgres index on `wake_at` instead of Eve's prefix scan).
- **ZeroClaw's Crash Reaper (`control_plane/reaper.rs`):** Stamp active rows with `(owner_pid, owner_boot_id)` to defeat PID reuse and cleanly reconcile orphaned `Running` tasks on boot.

### Law 3: Prompt-Cache Invariance Is a Hard Kernel Invariant
All five converged on **never mutating message 0 or earlier transcript entries mid-session**:
- **Mid-transcript deltas (`pi`, `codex`):** Represent changing system sections (`WorldState`) and tool additions/removals as appended delta messages inside the transcript.
- **Frozen epoch snapshots (`hermes`, `zeroclaw`, `eve`):** Exclude live clocks from the system prompt (stamp user turns instead). Freeze persona + Core Profile per epoch. Use Eve's **`supersede: "append"`** for mid-session memory updates, collapsing superseded versions only on compaction.
- **Deterministic repair IDs (`codex`):** Generate crash-repaired synthetic tool-output IDs via **UUIDv5** so prompt projections remain byte-identical across retries.
- **Cache-safe auxiliary calls & batching (`pi`, `hermes`):** Set `cacheRetention: "none"` on compaction calls so they don't pollute session caches. Use Hermes's **`PrefixCacheGate`** (1-TTFT leader stagger) when spawning parallel subagents that share a prefix.

### Law 4: Immutable Append-Only Transcript ≠ Outbound LLM Projection
- **Separate storage from wire view (`pi`, `hermes`, `codex`, `zeroclaw`):** Never mutate history rows in place. Store immutable append-only events (with `ContextEdit` / `RolledBack` tombstones and Hermes's dual `content` vs `api_content` payload), and build the outbound provider request through a pure projection function (`collapse_old_tools`, strip stale media, apply tombstones).
- **Owner-tracked provenance (`zeroclaw`):** Track trim breadcrumbs, memory preambles, tool attachments, and approval sources in structured runtime metadata — **never** by regex-scanning text (prevents prompt-injection spoofing).
- **Calibrated usage-anchored token counting (`pi`, `eve`, `hermes`, `codex`, `zeroclaw`):** Anchor on the last provider-reported `input_tokens` (invalidated on structural edits/compaction by prefix hash/version), and scale only newly appended messages (`actual / estimated` ratio).

### Law 5: Compaction = Deterministic Prune First → Structured Multi-Stage Fallback
1. **Blocking pre-compaction memory flush (`eve`):** Run `on_pre_seal` before dropping turns; abort compaction if the flush fails so unsaved knowledge isn't lost.
2. **Zero-LLM deterministic prune (`hermes`, `zeroclaw`):** Lossless dedup of byte-identical tool results + spill-to-disk stubbing of old tool outputs *before* ever invoking an LLM summarizer (completely free on cold cache!).
3. **Structured summary + hard invariants (`pi`, `eve`, `hermes`):** Never split `tool_call`/`tool_result` pairs; reject `stop_reason == "length"` or tool calls from the summarizer; fall back cleanly (`tail` → `text-tail` → `summary-only` → deterministic local template); enforce `check_history()` + `assert_fixpoint()` (idempotence) in tests.
4. **Optional speculative prep (`codex`, `hermes`):** Start background compaction near threshold keyed by `history_version`, adopting in O(1) if the version still matches.

### Law 6: Tool Execution Safety, Durability & Loop Guardrails
- **Persist-before-execute (`hermes`, `eve`):** Durably persist `tool_calls` / `CallStarted` *before* running side effects; synthesize deterministic crash-repair errors for dangling calls on restart.
- **Truncated-call quarantine (`pi`):** If `stop_reason == "length"`, reject **all** tool calls in that message without executing (partial JSON salvage can trigger corrupt side effects).
- **10-line parallel/exclusive scheduler (`codex` + `zeroclaw`):** Declare `ConcurrencyClass` (`ReadOnlyParallel`, `Exclusive`, `ResourceKeyed(key)`) directly on the `Tool` trait (never hardcode tool names), execute with a single `Arc<RwLock<()>>` barrier + per-resource queues + `FuturesOrdered` for deterministic ordering.
- **3-tier output hygiene (`pi`, `eve`, `hermes`):** Redact secrets *before* slicing (Hermes) → bounded rolling ring + spill >20–50KB outputs to disk with structural JSON/text preview (Pi `OutputAccumulator` + Eve `offloadContent`) → UTF-8-safe head/tail truncation.
- **Pure tool-loop guardrail (`hermes`, `zeroclaw`):** Zero-allocation order-invariant JSON hashing (`hash_value_into`), exact-arg failure streaks, period-2..4 cycle detection (`A-B-A-B`), *identifier-stripped successful-replay* detection (catches repeated side-effecting writes), and byte-identical result stubbing.
- **Type-level capability sealing (`zeroclaw`) & lazy MCP (`pi`, `zeroclaw`, `codex`):** Mint per-instance `ScopedToolRegistry` at one sealed constructor; keep large MCP catalogs deferred behind `tool_search`/`tool_call`; protect outcome-unknown MCP writes with ZeroClaw's `McpRecoveryGate`.

### Law 7: Memory Isolation & Anti-Poisoning
- **Taint tracking (`codex`):** Flag sessions that ingest untrusted external content (`Polluted`) so prompt injections cannot poison persistent memory.
- **Cross-principal guard (`eve`) & scoped memory planes (`zeroclaw`):** Physically isolate per-instance/per-principal memory namespaces; block caller-scoped memory if another principal steered the turn.
- **Bounded curated profile + zero-LLM episodic search (`hermes`, `codex`):** Combine a small, patchable Core Profile with **0-LLM SQLite FTS5** episodic search and Codex's **citation usage feedback** (boosting memories the model actually cites).

### Law 8: Supervised Subagents & Tree Budgets
- **Root-reserved `ExecutionTreeBudget` (`zeroclaw`):** Shared `Arc<AtomicUsize>` CAS counter where children fail at `remaining == 1`, guaranteeing the root actor always retains one final summary turn.
- **Monotonic privilege narrowing (`hermes`, `codex`, `zeroclaw`):** Children can only narrow parent capabilities, tools, and depth (`min(parent, target)`).
- **Async-safe RAII rollback (`codex`):** `PendingSpawn` drop guards + `AbortOnDropHandle` + `TaskTracker` ensure task cancellation never leaks child actors, reservations, or DB edges.
- **HITL proxying (`eve`):** When a child subagent transitions to `Suspended(interaction)`, mirror the request up to the parent actor and route the human response cleanly back down.

---

## 3. Complexity Traps to Deliberately Avoid in Borril

| Trap Observed in the Wild | Where It Hurt | Borril Rule |
| --- | --- | --- |
| **God-files & mixin/monkeypatch chains** | Hermes (`auxiliary_client.py` 8.1k LOC, `context_compressor.py` 5k LOC), Pi (`agent-session.ts` 4.6k LOC), ZeroClaw (`agent.rs` 25k LOC, 30-arg fns) | Strict pure kernel (`borril-kernel`) + small orthogonal crates + CI architecture/size gates from Day 1 |
| **Ambient `ContextVar` / `task_local!` state** | Hermes (profile/secret leaks), Eve (`AsyncLocalStorage` snapshots), ZeroClaw (12 `task_local!`s dropped on `tokio::spawn`) | Explicit `&ActorContext` parameter everywhere; zero ambient state |
| **15+ hidden auxiliary LLM slots** | Hermes (massive router, fallback/quarantine tables), ZeroClaw (background skill forks coupled into runtime) | Core kernel uses at most **2 model roles** (`primary` + optional `utility` for `Seal`); everything else is an external actor subscribing to events |
| **Dual execution engines / multi-gen compat** | Eve (fenced actors + Vercel Workflows), Codex (MAv1+V2+V3, Memories V1+V2, 120 crates), ZeroClaw (blocking chat approvals + separate 19k-LOC SOP engine) | **One** unified virtual-actor + `Suspended` hibernation primitive for chats, tools, approvals, and subagents |
| **Embedded JS CodeMode / V8 / QuickJS in core** | Pi (`QuickJS`), Eve (resumable JS continuations), Codex (V8/gRPC broker) | Skip from Borril v0.1; parallel tools + clean-room subagents cover 95% of needs at 5% of complexity |
| **Unindexed full-table alarm scans** | Eve (`scanDueAlarms` reads every `session:` key) | Indexed `(wake_at)` and `(seal_at)` columns in SQLite/Postgres so wakeups are `O(due)` |

---

## 4. Concrete Blueprint for Borril's Microkernel (Synthesized)

Combining the sharpest primitives from all five repos directly into **Borril**:

1. **`borril-kernel` (100% Pure, Zero-I/O, Zero-`tokio` Rust Crate):**
   - Pure state machine (`decide_next(ActorSnapshot) -> NextEffect`) covering `Active`, `Suspended`, `Sealing`, `Hibernated`.
   - Pure **Tool Guardrail Engine** (streaming order-invariant JSON hash, repeat-failure streak, period-2..4 cycles, identifier-stripped replay detection).
   - Pure **Prompt Projection** (immutable Layer 1/2/3 layout, mid-transcript deltas, `ContextEdit` tombstones, non-destructive old-tool collapse, UUIDv5 deterministic repair IDs, usage-anchored calibrated token counter).
   - Pure **0-LLM Deterministic Pruner** (exact-result dedup + spill stubbing) & **Compaction Invariant Checker** (`check_history` + `assert_fixpoint`).
2. **`borril-runtime` (Tokio Virtual-Actor Host + `sqlx`):**
   - **Codex-style `OwnedRwLockReadGuard` Residency Gate** + **Eve-style CAS-fenced leases** + **ZeroClaw `(pid, boot_id)` crash reaper** → race-free **0 B RAM hibernation**.
   - **Sealed `ScopedToolRegistry`** + **10-line `Arc<RwLock<()>>` parallel/exclusive barrier** + `FuturesOrdered` + persist-before-execute + truncated-call quarantine.
   - **Bounded `OutputAccumulator`** (redact-before-slice + spill to artifact with structural preview).
   - **Supervised Subagents** (`ExecutionTreeBudget` reserving slot #1 for root, monotonic privilege narrowing, `PrefixCacheGate`, `PendingSpawn` RAII rollback, HITL proxying).
   - **Memory Engine**: Read-only host truth + bounded patchable Core Profile (`supersede: "append"`) + provenance-tagged pull-only SQLite FTS5 `Vault` + `Polluted` taint flag + blocking `on_pre_seal` flush.
3. **`borrild` (Bidirectional UDS Daemon) + Thin Host SDK:**
   - Single binary daemon talking to host apps (like Superstudy's FastAPI) over Unix Domain Socket — zero TCP ports, stateless host-registered tools, optional lazy MCP/A2A adapters outside the core.
