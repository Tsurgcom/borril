# Borril — Main Agent Core Cycle (`borril-kernel` & `borril-runtime`)

This document specifies the **exact execution cycle, state machine, Rust types, and invariants** of a Borril `Instance`.

*(Pi-style append-only compaction is active inside this cycle; the 4-stage `Seal` cascade & Recoverable Context Bookmarking remain **Planned** in [`compression.md`](compression.md).)*

---

## 1. The Split: Pure Sync Kernel vs. Thin Async Driver

Borril cleanly separates **decisions** from **I/O**:

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ borril-runtime (Tokio async shell — I/O, locks, timers, UDS, SQLite)    │
│                                                                         │
│   Mailbox Envelope ──► feed KernelEvent ──► borril_kernel::step()       │
│         ▲                                          │                    │
│         │              Vec<Effect> ◄───────────────┘                    │
│         └── execute Effects (DB, LLM, Tools, Hooks, Gates, Subagents)   │
└─────────────────────────────────────────────────────────────────────────┘
```

- **`borril-kernel` (100% pure, synchronous, zero `tokio`, zero DB, zero I/O):**
  ```rust
  pub fn step(state: &mut InstanceState, event: KernelEvent) -> Vec<Effect>
  ```
  Every invariant — persist-before-execute, pre-output steering, truncated-call quarantine, append-only compaction, `ModelPolicy.fallback` failover, refusal (`ContentFiltered`), tool-loop guardrails, non-blind Verifier Gate retries, mid-batch suspension, and persistent cross-turn taint + mutating tool gating — is verified deterministically in microseconds with zero mocks.
- **`borril-runtime` (thin Tokio actor driver):**
  Owns hydration, CAS fencing, `residency_gate` passivation, LLM streaming, tool execution (`Arc<RwLock<()>>` + `FuturesOrdered`), built-in tools, UDS lifecycle hooks, Eve-style auto-recall, Hermes-style background review `WarmFork`, artifact spilling, OpenTelemetry GenAI export, and SQLite WAL persistence.
- **Zero ambient state:** Every runtime helper, tool invocation, and telemetry exporter receives explicit immutable context (`&ActorContext` / explicit handles) — **no `tokio::task_local!`, no `OnceLock` globals**.

---

## 2. Exact Turn & Instance State Machine

### 2.1 Complete Phase Diagram

```text
  [HIBERNATED] (0 B RAM)
       │
       │ Mailbox message arrives (or HostResume for a Suspended instance)
       ▼
  Hydrate(CAS fence + load snapshot) ──► [Idle]
                                            │
                       MailboxPop(envelope) │ (or HostResume ─► restore SuspendedSnapshot)
                                            ▼
                                       [Preparing] ◄────────────────────────────┐
                                            │                                   │
   tokens > threshold (soft/hard) ► [Compacting] ─(Completed / soft Fail)───────┤
                                            │                                   │
                                            │ (budget ok; Frame projected)      │
                                            ▼                                   │
                                   [CallingModel]                               │
                                   stream_state: BeforeOutput | StreamingOutput │
                                     │   │   │   │                              │
     Steering && BeforeOutput ───────┘   │   │   ├── ContextOverflow (1-shot) ─►│ [Compacting]
       └─► CancelStream (refunds step) ──┼───┼───┘                              │
     Transient / Overloaded (retry<max) ─┘   │   ├── Exhausted / ContentFilter  │
       └─► [BackoffWait] ─► [CallingModel]   │   │     └─► fallback (if set) ───┘
                                             │   └── Fatal / Auth / Budget ────► [CommittingTurn(Failed)]
     ModelDone:                              │
       • stop == Aborted ──────────────────► [CommittingTurn(Cancelled)]
       • stop == ContentFilter (no tools) ─► fallback (if set) or [CommittingTurn(ContentFiltered)]
       • stop == Length (tools or text) ───► Retry once w/ notice ──────────────┘ (or TruncatedToolCalls / TruncatedOutput)
       • tool_calls non-empty ─────────────► [PersistingToolCalls]
       • final output (no tool_calls) ─────► [CheckingPortGate] (or [CommittingTurn(Completed)])

  [PersistingToolCalls]  (MANDATORY persist-before-execute!)
       │ ToolCallsPersisted (same fence)
       ▼
  [ExecutingTools] { batch_id, slots: Vec<ToolCallSlot> }
       ├── Malformed args (`args_error`) ──────► Settled error result (never executed)
       ├── Tainted mutating call (unapproved) ─► AwaitingResume(tainted_tool_approval)
       ├── Any slot AwaitingResume (no Running)► [PersistingSuspension { snapshot }] ──► [SUSPENDED] (0 B RAM)
       ├── Cancelled (incl. PersistingSuspension / Suspended) ► SynthesizeAborted + ClearSuspension ► [CommittingTurn(Cancelled)]
       └── All slots settled ──────────────────► Persist ToolResults, then buffered advisories + cycle check
                                                   ├── Continue ────────────────► [Preparing]
                                                   └── Halt(reason) ────────────► [CommittingTurn(GuardrailHalted)]

  [CheckingPortGate]  (Port output_schema + optional host VerifierGate)
       ├── GatePassed(verified_output) ──────────────────► [CommittingTurn(Completed)] ──► [Idle]
       ├── GateFailed { retryable: true } && retries<max ─► append draft + GateFeedback ──► [Preparing]
       └── GateFailed (non-retryable or exhausted) ──────► [CommittingTurn(GateFailed)] ──► [Idle]

  [Idle]
       ├── Root TurnCommitted ───────────────► reset per-root-turn ExecutionTreeBudget
       ├── More messages in Mailbox ─────────► [Preparing]
       └── Mailbox empty + idle timeout ─────► try_write_owned(residency_gate) ──► [HIBERNATED] (0 B RAM)
```

---

## 3. Core Rust Data Types (`borril-kernel`)

### 3.1 Explicit Context & Identifiers
```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId {
    pub template_id: String,
    pub key: String, // strictly 1 scope/user = 1 Instance
}

/// Passed explicitly everywhere in borril-runtime. Zero task_local!.
#[derive(Clone, Debug)]
pub struct ActorContext {
    pub instance_id: InstanceId,
    pub fence: u64,
    pub turn_id: String,
    pub root_turn_id: String,
    pub depth: u8,
    pub tree_budget: Arc<ExecutionTreeBudget>,
    pub cancel: CancellationToken,
}
```

### 3.2 Instance & Turn State
```rust
pub struct InstanceState {
    pub id: InstanceId,
    pub template: Arc<TemplateSpec>,
    pub fence: u64,
    pub lifecycle: LifecycleState,          // Active | Suspended | Evicted
    pub frame: FrameLog,                    // Copy-on-Write Arc<Vec<FrameEntry>> (O(1) WarmFork!)
    pub history_version: u64,               // monotonic cache/version counter
    pub checkpoint_seq: u64,                // append-only compaction watermark
    pub compaction_summary: Option<String>, // Layer 2 summary for seq <= checkpoint_seq
    pub recalled_context: Vec<ContextFragment>, // Eve-style auto-recall outside FrameLog
    pub host_truth_baseline: Value,         // Layer 2 read-only snapshot (advanced on compaction)
    pub host_truth_current: Option<Value>,  // latest truth reflected in context (prevents duplicate diffs)
    pub core_profile: CoreProfile,          // Layer 2 bounded living dossier
    pub active_turn: Option<TurnState>,     // at most 1 active turn per Instance
    pub suspended: Option<SuspendedSnapshot>, // set ONLY after SuspensionPersisted ack
    pub pending_steers: VecDeque<SteerMessage>,
    pub idle_since_ms: Option<u64>,
    pub tainted: bool,                      // persistent anti-poisoning flag (cleared only via clear_taint())
    pub summary_tainted: bool,              // true when compaction_summary inherits tainted content
    pub taint_cleared_through_seq: u64,     // watermark set by explicit clear_taint()
    pub model_context_window: Option<u32>,  // serving model window from catalog (clamps max_context_tokens)
}

pub struct TurnState {
    pub turn_id: String,
    pub port_id: String,
    pub sender: SenderRef,                  // Host | Instance(InstanceId)
    pub step_index: u32,
    pub gate_retries: u8,
    pub model_retries: u8,
    pub truncation_retries: u8,
    pub activity_generation: u64,           // monotonic CAS guard for stale watchdogs
    pub tainted: bool,                      // mirrors InstanceState::tainted; persists across turns & compaction
    pub pending_advisories: Vec<String>,    // buffered until tool batch settles (never interleaved)
    pub compactions_this_turn: u8,          // bounded multi-compaction per turn
    pub overflow_compacted_this_turn: bool, // guards 1-shot overflow compact-and-retry
    pub compaction_stalled: bool,           // stops automatic compaction loops on zero progress
    pub using_fallback: bool,               // latched true on ModelPolicy.fallback failover
    pub guardrails: GuardrailState,         // serializable BTreeMap loop/replay/cycle tracker
    pub phase: TurnPhase,
    pub usage: TokenUsage,
}

pub enum TurnPhase {
    Preparing,
    Compacting {
        reason: CompactionReason,           // Threshold | Overflow | Manual
        new_checkpoint_seq: u64,
        estimated_before: u32,
        slice_tokens: u32,
        attempt: u8,
    },
    CallingModel {
        request_id: u64,
        stream_state: StreamState,          // BeforeOutput | StreamingOutput
        is_final_completion: bool,          // true when ExecutionTreeBudget slot #1 claimed
        streamed_visible_text: String,
    },
    BackoffWait {
        retry_at_ms: u64,
    },
    PersistingToolCalls {
        batch_id: u64,
        assistant_text: Option<String>,
        calls: Vec<PendingToolCall>,
    },
    ExecutingTools {
        batch_id: u64,
        slots: Vec<ToolCallSlot>,           // preserves exact assistant call order
    },
    PersistingSuspension {
        snapshot: SuspendedSnapshot,        // single source of truth until SuspensionPersisted
    },
    CheckingPortGate {
        draft_output: Value,
        reasoning_blocks: Vec<ReasoningBlock>,
    },
    CommittingTurn {
        outcome: TurnOutcome,
    },
}
```

### 3.3 Typed Projection (`ProjectedBlock` & `ContextFragment`)
```rust
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectedBlock {
    Text { text: String },
    Image { media_type: String, data_or_url: String },
    Document { media_type: String, data_or_url: String, filename: Option<String> },
    Thinking(ReasoningBlock),
    ToolUse { call_id: String, tool_name: String, args: Value },
    ToolResult {
        call_id: String,
        tool_name: String,
        content: Value,
        is_error: bool,
        denial_source: Option<DenialSource>,
    },
    Fragment(ContextFragment),
}

pub struct ContextFragment {
    pub kind: FragmentKind,             // TurnAborted | GateFeedback | HostTruthDiff | ProfileUpdate | VaultRecall | CompactionSummary | CurrentTime | Custom(String)
    pub role: FragmentRole,             // System | Developer | User
    pub provenance: FragmentProvenance, // Harness | Host | Tool | User
    pub text: String,
}
```
When an interrupted `AssistantText` entry (`metadata.interrupted == true`) is projected, the kernel automatically appends a typed `FragmentKind::TurnAborted` (`FragmentRole::Developer`) block so the model sees an explicit interruption signal rather than an ambiguous partial reply.

### 3.4 Kernel Events (Inputs) & Effects (Outputs)
```rust
pub enum KernelEvent {
    // Inbound work
    MailboxPop(Envelope),
    SteeringArrived(SteerMessage),
    HostResume { interaction_id: String, decision: ResumeDecision, now_ms: u64 },
    CancelRequested { reason: CancelReason },

    // Persistence acks
    ToolCallsPersisted { batch_id: u64 },
    SuspensionPersisted { interaction_id: String },
    TurnCommitted { turn_id: String, now_ms: u64 },
    FenceLost { expected: u64, observed: u64 },

    // Model streaming lifecycle
    ModelOutputStarted { request_id: u64 },
    ModelPartialText { request_id: u64, accumulated_text: String },
    ModelCompleted { request_id: u64, response: ModelResponse },
    ModelFailed { request_id: u64, error: ModelError, now_ms: u64 },
    BackoffElapsed { turn_id: String, generation: u64 },

    // Tool & Verifier Gate results
    ToolCallFinished { batch_id: u64, call_id: String, outcome: ToolExecutionOutcome },
    PortGateResult { turn_id: String, generation: u64, verdict: GateVerdict },

    // Context compaction
    CompactionCompleted { summary: String, new_checkpoint_seq: u64 },
    CompactionFailed { detail: String },

    // Lifecycle timers
    IdleTimerFired { now_ms: u64 },
}

pub enum Effect {
    // Fenced persistence
    PersistFrameAppend { fence: u64, entries: Vec<FrameEntry> },
    PersistToolCalls { fence: u64, batch_id: u64, assistant_entry: FrameEntry },
    PersistSuspension { fence: u64, snapshot: SuspendedSnapshot },
    ClearSuspension { fence: u64 },
    CommitTurn { fence: u64, turn_id: String, outcome: TurnOutcome, profile_patches: Vec<ProfilePatch> },

    // Execution & Compaction
    CallModel { request_id: u64, request: ProjectedRequest, use_fallback: bool },
    CompactContext {
        fence: u64,
        reason: CompactionReason,
        new_checkpoint_seq: u64,
        entries_to_summarize: Vec<FrameEntry>,
        previous_summary: Option<String>,
    },
    CancelModelStream { request_id: u64 },
    ScheduleBackoff { turn_id: String, generation: u64, retry_at_ms: u64 },
    ExecuteToolBatch { batch_id: u64, calls: Vec<ExecutableToolCall> },
    CancelToolBatch { batch_id: u64 },
    RunPortGate { turn_id: String, generation: u64, port_id: String, draft: Value, attempt: u8 },

    // Host & Actor outputs
    EmitHostEvent(HostEvent),
    SendBusMessage { target: InstanceId, port_id: String, payload: Value },

    // Hibernation / Teardown
    SuspendAndEvict { interaction: PendingInteraction },
    EvictToHibernation,
    AbortOnFenceLost,
}
```

---

## 4. The Eight Non-Negotiable Kernel Invariants

Every transition in `borril_kernel::step()` preserves all eight invariants:

1. **Persist-Before-Execute (Crash Durability):**
   - `ModelCompleted` with `tool_calls` **never** emits `Effect::ExecuteToolBatch` directly.
   - It emits `Effect::PersistToolCalls` and enters `TurnPhase::PersistingToolCalls`. Only upon `KernelEvent::ToolCallsPersisted` does the kernel emit `Effect::ExecuteToolBatch`.
   - If persistence fails or `FenceLost` fires, **zero side-effecting tools run**.

2. **Call/Result Pairing Atomicity (Zero Provider 400s):**
   - Every persisted assistant `tool_call` MUST be paired with a matching `ToolResult` before the next `CallModel` — whether real, malformed-args (`args_error`), guardrail-stubbed, quarantined, cancelled (`"Cancelled by user"`), or crash-repaired on hydration via deterministic **UUIDv5** (`uuid5(NS, "repair:{call_id}")`).
   - Steering messages, `HostTruth` diffs, and **guardrail advisories** (`pending_advisories`) are **never** inserted between `assistant(tool_calls)` and its `tool_result`s; they append strictly *after* the entire batch settles.
   - Append-only compaction (`select_compaction_cut`) likewise never splits a `tool_call` / `tool_result` group across `checkpoint_seq`. Compaction trigger estimates include Layer 1/2/recall overhead (`estimate_static_overhead_tokens`) and support an optional soft usable-context budget (`BudgetPolicy.usable_context_percent`); failed threshold compaction proceeds with the model call whenever the estimate still fits under the hard context window.

3. **Truncated-Response & Aborted-Output Quarantine (Pi Rule):**
   - If `ModelResponse.stop_reason == StopReason::Length` and `tool_calls` is non-empty, the kernel **refuses to execute any tool call** in that batch and injects a structured truncation notice (or fails cleanly with `FailureCode::TruncatedToolCalls`).
   - If `ModelResponse.stop_reason == StopReason::Length` with no tool calls, the kernel retries once with a conciseness notice and on repeat fails with `FailureCode::TruncatedOutput` (never silently committing truncated output as `Completed`).
   - If `ModelResponse.stop_reason == StopReason::Aborted`, the kernel never executes tool calls and never commits as `Completed` (fails cleanly with `FailureCode::Cancelled`, preserving non-empty partial text with `interrupted = true`).
   - Any tool call carrying `PendingToolCall.args_error` (or legacy `_truncated_raw`) is never executed and immediately settles as an error `ToolCallResult` so the model can re-issue valid JSON.

4. **Pre-Output Steering Cutoff (Eve Rule):**
   - `SteeringArrived` aborts an in-flight `CallModel` (`Effect::CancelModelStream`) **only** when `stream_state == StreamState::BeforeOutput`, refunding the cancelled call's step and tree-budget slot (`ExecutionTreeBudget::refund()`) so rapid pre-output steers never burn budget steps.
   - Once `ModelOutputStarted` fires, `stream_state` latches to `StreamingOutput`, and incoming steers queue into `pending_steers` for injection at the next safe boundary.

5. **Safe Streaming Tool Pipelining + Persist-Before-Execute + Declarative Concurrency (Codex + Hermes + ZeroClaw Rule):**
   - Tools declare `ConcurrencyClass`: `ReadOnlyParallel`, `Exclusive`, or `ResourceKeyed(String)`.
   - **Overlapped Pipelining for `ReadOnlyParallel` tools:** As soon as a `ReadOnlyParallel` tool call finishes streaming (`ProviderEvent::ToolCallReady`), the runtime may speculatively execute it in `FuturesOrdered`; if the stream truncates or cancels, the read-only future drops harmlessly.
   - **Strict Persist-Before-Execute for mutating tools:** `Exclusive` and `ResourceKeyed` calls **always** wait for `ModelCompleted` → `ToolCallsPersisted` before executing.
   - The batch executor uses one `Arc<RwLock<()>>` (`read()` for parallel/keyed, `write()` for exclusive) + per-key mutexes, collecting outcomes in **exact assistant `tool_call` index order**.
   - *(Note: Shared runtime `McpConnectionPool` for external MCP mounts is **Planned**.)*

6. **Mid-Batch Suspension & Zero-RAM Wakeup (Single Source of Truth):**
   - If any call in a batch returns `ToolExecutionOutcome::Suspend(interaction)` (or is gated by persistent taint):
     - Already-running siblings settle into `ToolCallSlot::Settled`; the suspended call moves to `ToolCallSlot::AwaitingResume`.
     - Once no `Running` slots remain, the kernel emits `StreamFlushBarrier` + `Effect::PersistSuspension` and holds the full `SuspendedSnapshot` (including `sender`, `guardrails`, `using_fallback`, `pending_profile_patches`, `pending_advisories`, and `pending_steers`) **only** inside `TurnPhase::PersistingSuspension`.
     - Only upon `SuspensionPersisted` does the snapshot move to `InstanceState::suspended` with `lifecycle = LifecycleState::Suspended` and `active_turn = None`, emitting `Effect::SuspendAndEvict` (0 B RAM). Cancelling during `PersistingSuspension` or while `Suspended` synthesizes aborted results, emits `Effect::ClearSuspension`, and commits `FailureCode::Cancelled`.
   - On `HostResume(interaction_id, decision)`:
     - Strictly guarded on `lifecycle == LifecycleState::Suspended && active_turn.is_none()` and matching `interaction_id` (stale resumes are strict no-ops).
     - Restores full `TurnState` from `SuspendedSnapshot` and emits `Effect::ClearSuspension` so crashes cannot replay an already-resumed interaction.
     - `Approve` → re-dispatches only that call with `approved = true`.
     - `Edit { new_args }` → re-dispatches that call with `new_args` and `approved = true`.
     - `Reject { source, reason }` → settles that call as an error `ToolCallResult` tagging `denial_source` (`User` vs `Policy`).

7. **Pure Tool-Loop Guardrails & Per-Root-Turn Reserved Budget (Hermes + ZeroClaw Rule):**
   - `GuardrailState` (fully JSON-serializable via `BTreeMap`s) hashes `(tool_name, canonical_args)` via zero-alloc streaming order-invariant JSON hashing (`hash_value_into`):
     - Exact-arg failure streak (warn at 2 → refuse & steer at 4; resets when a mutating tool succeeds).
     - Period-2..4 ping-pong cycle detection `(A,B,A,B)` recorded in deterministic assistant **source order** per settled batch (ignoring single-tool repeats).
     - Identifier-stripped replay detection (strips volatile `id`/`uuid`/`timestamp`/`created_at` keys) — counts only **consecutive** identical outcomes of **mutating** calls; read-only tools never trip replay halts.
     - Byte-identical repeat result stubbing for repeated outputs ≥ 512 bytes.
   - **`ExecutionTreeBudget` (`Arc<AtomicUsize>` CAS, scoped per root turn):** Children fail at `remaining == 1`; root claims slot #1 with `is_final_completion = true`. Root `TurnCommitted` (and `InstanceState::reset_turn_budget()`) restores full capacity for the next root turn so long-lived resident actors never brick themselves.

8. **Persistent Cross-Turn Taint, Mutating Tool Gating, Failover & Non-Blind Verifier Gates:**
   - **Persistent Cross-Turn Taint:** Every `ToolCallResult` goes through a single kernel helper (`push_tool_result`) that sets `FrameEntry.metadata.tainted = (res.trust == UntrustedExternal)` and monotonically latches `InstanceState::tainted` and `TurnState::tainted` — including across cancel and guardrail-halt paths. Compaction summaries derived from tainted entries set `summary_tainted = true`, so taint survives compaction and rehydration and is cleared **only** through the explicit host API `InstanceState::clear_taint()`.
   - **Two-Layer Taint Enforcement:** While `tainted == true`:
     1. All `CoreProfile` / `Vault` writes are blocked (anti-poisoning).
     2. Any unapproved mutating (`concurrency.is_mutating()`, i.e. `Exclusive` or `ResourceKeyed`) tool call automatically suspends with `kind: "tainted_tool_approval"` (`on_steer: OnSteerPolicy::Cancel`) until explicitly approved by the host/user. Model responses can never forge `approved: true` (the kernel resets `approved = false` on ingest).
   - **Classified Failover & Refusal (`ContentFiltered`):** On exhausted transient/overloaded retries, `StopReason::ContentFilter`, or `ModelError::ContentFiltered`, the kernel fails over once to `ModelPolicy.fallback` (`use_fallback = true`) if configured; `InvalidRequest` and `Auth` errors never retry and never fail over.
   - **Non-Blind Verifier Gate Retries:** `CheckingPortGate` inspects `GateVerdict::Fail { diagnostics, retryable }`. It appends the rejected draft plus `FragmentKind::GateFeedback` and loops **only when `retryable == true && gate_retries < max_gate_retries`**; non-retryable failures or exhausted retries terminate immediately with `TurnOutcome::GateFailed { last_draft, diagnostics }`.

---

## 5. Streaming to the User (Without Breaking Gates, Caches, or Backpressure)

End-user clients never connect directly to Borril — the host app streams `HostEvent`s from `borrild` over UDS and fans them out to its own UI (SSE/WebSocket):

### 5.1 Fast-Path Delta Side-Stream
- Raw LLM token deltas (`stream.delta`, `stream.reasoning_delta`) bypass `borril_kernel::step()` and flow straight to the `HostEvent` sink, sending only one latch event (`KernelEvent::ModelOutputStarted`) back to the kernel on the first visible token or tool-call delta.

### 5.2 Per-Port `StreamMode`
| `StreamMode` | What Streams Live | When to Use |
| --- | --- | --- |
| **`LiveText`** | Token deltas stream immediately through a stateful **Fence Scrubber** that holds back partial internal tags across chunk boundaries. | Interactive chat. |
| **`BufferedGated`** | Raw token deltas are suppressed; only structured progress events stream (`turn.started`, `tool.started`, `tool.finished`, `subagent.progress`, `gate.retrying`). Final payload emits only after `VerifierGate` passes. | Structured/verified outputs. |
| **`LiveWithRollback`** | Text deltas stream tagged with `stream_gen: u64`; gate retries or repetition aborts emit `stream.reset { stream_gen, reason }` so the UI can cleanly replace the draft. | Long-form text with post-checks. |

### 5.3 Flush Barriers, Runaway-Stream Guard & Disconnect Resilience
- **Flush Barrier Before Pauses:** Before emitting `Suspend` or switching from prose to tool execution, Borril emits `stream.flush_barrier` (and `borrild`'s sequence-ordered UDS writer drains all earlier ephemeral deltas before sending any reliable frame).
- **Live Runaway Repetition Guard (Hermes Pattern):** `RunawayStreamWatch` inspects the live text stream; if the model enters a degenerate token loop, the runtime cancels the stream and handles `ModelError::RunawayRepetition`.
- **Non-Blocking Backpressure & Reconnect Replay (Eve Pattern):** Live deltas use bounded non-blocking channels while durable turn events commit transactionally to `durable_events` (`event_seq`) for replay via `instance.events_since`.

### 5.4 Speculative Prewarm & Persistent Provider Sessions
- **Host-triggered `instance.prewarm`:** Hydrates the Instance via `checkpoint_seq` replay and opens/warms the provider session (HTTP/2 keep-alive pool + OpenAI Responses `previous_response_id` state; optional WebSocket continuation transport and `.zst` cold archival remain **Planned**).

---

## 6. Interruptions (Four Distinct Classes)

1. **Soft Interrupt / Mid-Turn Steer (`Steer`):** Preempts `CallingModel { BeforeOutput }` immediately; queues into `pending_steers` during `StreamingOutput` / `ExecutingTools`; obeys `PendingInteraction.on_steer` (`Cancel | Keep`) while `Suspended`.
2. **Hard User Stop (`CancelTurn { scope: Turn | Tree }`):** Fires `CancellationToken`, preserves streamed partial text (`metadata.interrupted = true`, projecting `FragmentKind::TurnAborted` on the next turn; omits empty partials), synthesizes `ToolCallResult::Aborted` for unfinished persisted calls, and cascades to child subagents according to `CancelScope`.
3. **Liveness / Stall Interrupts (CAS-Protected):** Progress-based stream & tool liveness timers tagged with `require_generation: u64` (`CancelReason::WatchdogStall`); stale watchdogs are strict no-ops.
4. **Infrastructure Interrupts (`FenceLost` & Graceful `SIGTERM` Handoff):** `FenceLost` immediately drops the Instance from RAM with zero further writes. On `SIGTERM`, `borrild` drains actors (`CancelReason::DaemonHandoff`) and runs `PRAGMA wal_checkpoint(TRUNCATE)` cleanly.

---

## 7. Verification: Unit Matrix & `borril-eval` CI Regression Gate

Borril enforces invariants at two deterministic layers (run automatically in [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)):

1. **`borril-kernel` Pure Invariant, Regression & Fuzz Suite (`borril-kernel/tests/kernel_invariants.rs`, `fuzz_invariants.rs`):**
   Verifies persist-before-execute, truncated-call and truncated-output quarantine, `StopReason::Aborted` handling, pre-output vs. post-output steering (with step/budget refund), Hard Stop (including while `PersistingSuspension` and `Suspended`) + `TurnAborted` preservation, stale watchdog CAS, single-source-of-truth mid-batch suspension/resume (preserving full turn state), doom-loop guardrails (post-batch advisories, mutating-only consecutive replays, deterministic batch cycle order), Pi-style append-only compaction (L1/L2 overhead estimate, soft usable-context budget, threshold failure fallback, 1-shot overflow retry, config validation), `ModelPolicy.fallback` failover, `ContentFiltered` refusal, non-blind Verifier Gate retries, persistent cross-turn taint + `Exclusive`/`ResourceKeyed` mutating tool gating, per-root-turn `ExecutionTreeBudget`, and seeded randomized state-machine fuzzing across 30,000 transitions.
2. **`borril-eval` Deterministic Replay Regression Suite & CI Gate:**
   Replays full multi-turn agent trajectories deterministically against scripted/recorded provider streams without external network flakiness — recording failures non-panickingly into `N/M` Markdown/JSON reports (plus `pass^k` reliability when repeated trials exist), running a provider-agnostic wire-request validator (tool pairing/adjacency, role alternation, non-empty blocks) and append-only prefix-stability validator on every request, and verifying a no-op baseline scores 0.
