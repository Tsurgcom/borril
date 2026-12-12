# Borril — Context Projection, Compaction & Bookmarking

> **Status:**
> - **Active (`v0.1`):** 3-layer cache-invariant `Frame` projection, typed `ProjectedBlock` + `ContextFragment`, calibrated usage-anchored token counting, and **Pi-style append-only compaction** (`window - reserve` threshold + 1-shot reactive overflow compact-and-retry).
> - **Planned:** 4-stage `Seal` cascade, cache-warm idle `Seal`, speculative background `Seal`, and **Recoverable Context Bookmarking** (`arXiv:2612.12493`).

*This spec separates **lossless/recoverable trajectory compression** from semantic cross-session memory ([`memory-spec.md`](memory-spec.md)).*

---

## 1. Immutable Linear `Frame` & 3-Layer Cache-Invariant Projection (`Active v0.1`)

Historical `FrameEntry` rows are **never mutated in place**. Every Frame entry is append-only (`UserInput`, `AssistantText`, `AssistantToolCalls`, `ToolResult`, `HostTruthDiff`, `ProfilePatchNotice`, `SystemNotice`, `ContextEdit`). Forking clones a projected snapshot into a new `Instance`.

```text
┌──────────────────────────────────────────────────────────────────────┐
│ LAYER 1 · STATIC PREFIX (stable per Template version)              │
│   Persona · pinned_skills · 1-line available_skills · direct tools   │
│   deferred tool catalog · Port Output Contract (NO wall-clock time!) │
├──────────────────────────────────────────────────────────────────────┤
│ LAYER 2 · EPOCH SNAPSHOT (frozen at Hydration / Compaction)          │
│   CoreProfile snapshot · compaction_summary · HostTruth baseline     │
│   + ephemeral recalled_context (kept OUTSIDE FrameLog!)              │
├──────────────────────────────────────────────────────────────────────┤
│ LAYER 3 · HOT TAIL (strictly append-only where entry.seq > ckpt)     │
│   User turns · Assistant + Thinking · Tool calls/results · skills    │
│   HostTruth diffs · profile patches · TurnAborted / GateFeedback     │
└──────────────────────────────────────────────────────────────────────┘
```

### Projection Rules (`borril_kernel::project_request`)
- **Strictly Append-Only Window (`entry.seq > checkpoint_seq`):** Projection reads only entries after `checkpoint_seq` and never rewrites earlier messages in place.
- **No Cache-Busting Old-Tool Collapse:** `BudgetPolicy.collapse_tools_older_than_turns` is **deprecated and ignored**. Mutating or collapsing older tool outputs inside a live prompt window busts provider KV prompt caches; Borril keeps the active prefix immutable and manages long histories strictly via append-only compaction.
- **Typed `ProjectedBlock` & `ContextFragment` (Codex Pattern):** Each `ProjectedMessage` carries structured `Vec<ProjectedBlock>` (`Text`, `Image`, `Document`, `Thinking`, `ToolUse`, `ToolResult`, `Fragment(ContextFragment)`), eliminating ad-hoc JSON string notices. Interrupted `AssistantText` entries automatically project a typed `FragmentKind::TurnAborted` developer fragment.
- **Recalled Memory Outside History (Eve Pattern):** Auto-recalled `Vault` memories enter `ProjectedRequest.recalled_context: Vec<ContextFragment>` rather than `FrameLog`, ensuring compaction never summarizes or ossifies ephemeral memory snippets.
- **Deterministic UUIDv5 Repair IDs (Codex Pattern):** Crash-repaired dangling `AssistantToolCalls` receive deterministic UUIDv5 IDs (`uuid5(NS, "repair:{call_id}")`) so repeated projections stay byte-identical for KV-cache hits.
- **Calibrated Usage-Anchored Token Counter (Pi + Eve + Hermes Pattern):** `FrameLog::estimated_tokens_since(checkpoint_seq, compaction_summary)` anchors on the last provider-reported `input_tokens + output_tokens` (invalidated on `ContextEdit` or compaction via `invalidate_usage_anchor`), scaling only appended delta entries by the observed clamped `actual / rough` ratio (`[0.5, 1.6]`).

---

## 2. Pi-Style Append-Only Compaction (`Active v0.1`)

Borril implements Pi-style append-only compaction directly inside the pure kernel (`borril-kernel`) and runtime (`borril-runtime`):

### Triggers & Configuration (`BudgetPolicy`)
| Field | Default | Role |
| --- | --- | --- |
| `compaction_enabled` | `true` | Enables/disables automatic append-only compaction. |
| `max_context_tokens` | `128_000` | Configured context window ceiling. |
| `compact_reserve_tokens` | `16_384` | Headroom reserved for output + next step (`threshold = max_context_tokens - compact_reserve_tokens`). |
| `compact_keep_recent_tokens` | `20_000` | Minimum recent verbatim tail retained across a compaction cut. |

1. **Proactive Threshold Trigger:** In `TurnPhase::Preparing`, before reserving a step or calling the model, if `compaction_enabled && !compacted_this_turn && estimated_tokens > max_context_tokens - compact_reserve_tokens`, the kernel emits `Effect::CompactContext { reason: CompactionReason::Threshold, .. }` and enters `TurnPhase::Compacting`.
2. **1-Shot Reactive Overflow Compact-and-Retry:** If the provider returns `ModelError::ContextOverflow` and `!compacted_this_turn`, the kernel emits `Effect::CompactContext { reason: CompactionReason::Overflow, .. }`, advances `checkpoint_seq`, and retries the model call once cleanly (preventing infinite compaction loops).
3. **Smaller fallback models.** When the runtime knows the fallback model's limit, the kernel evaluates compaction against the smaller of that limit and the template ceiling. The turn uses this budget immediately after failover and after resuming on the fallback. If the projected input still exceeds the fallback's effective limit, the kernel finishes the turn with a context error before opening the fallback model session.

### Safe Cut Selection (`select_compaction_cut`)
A pure function in `borril-kernel` scans active entries (`entry.seq > checkpoint_seq`) and guarantees:
1. Retains at least `compact_keep_recent_tokens` of the newest tail (and always at least 1 trailing entry).
2. **Never splits an `AssistantToolCalls` / `ToolResult` pair** across the cut boundary.
3. **Never leaves a `ToolResult`** as the first entry of the retained tail.

### Execution, Hooks & Durability
- Runs optional **`before_compact`** UDS lifecycle hook before summarizing.
- Summarizes `entries_to_summarize` (plus any `previous_summary`) using `ModelPolicy.utility` (falling back to `primary`) without polluting session prompt caches.
- Advances `instances.checkpoint_seq = new_checkpoint_seq` and persists `instances.compaction_summary` atomically under the active `fence` — leaving all prior `frame_entries` intact for audit and replay.
- Invalidates the `FrameLog` usage anchor, runs optional **`after_compact`** UDS hook, and resumes `TurnPhase::Preparing`.

---

## 3. Recoverable Context Bookmarking (`arXiv:2612.12493` — `Planned`)

Standard summarization is **irrecoverable** — once an ephemeral observation (a SymPy trace, Playwright DOM log, search hit, or transcribed image) is summarized away, verbatim details are no longer directly addressable by pointer.

**Planned Bookmark Model:**
- Before removing observations, closing a `Subagent` transcript, or sealing a main-context epoch, persist verbatim content in `artifacts` indexed by deterministic `bookmark_key` (the column & unique index already exist in `storage.md`):
  - `s{k}.r{j}` / `s{k}.s{j}` / `s{k}.t{j}` / `s{k}.e{j}` / `s{k}.x{j}` — typed Subagent observations (read, search, test, edit, other)
  - `s{k}` — full Stage-0 masked transcript of Subagent `k`
  - `m{k}.*` — masked main-context observation from epoch `k`
  - `m{k}` — full pre-summary main-context turns before Stage 3 fired
- **One Compositional Recovery Tool (`load(id)`):** Loads exact single observations (`load("s1.t2")`), masked Subagent transcripts (`load("s1")`), or pre-summary main-context slices (`load("m1")`) verbatim into Layer 3 without busting Layer 1/2 caches.

---

## 4. Cache-Safe 4-Stage `Seal` Cascade & Speculative Background `Seal` (`Planned`)

Planned future extension behind `SealPolicy::PruneThenSeal`:
- **Cache-Warm Idle Seal.** Eligible personal agents may seal shortly before an estimated provider-specific cache deadline. Use the applicable request timing, dirty context threshold, maintenance budget, and current history version. Cache reuse and cost depend on the provider and observed hits. [Preset compaction plan](agent-profiles.md#cache-aware-compaction)
- **Blocking Pre-Seal Memory Flush:** Runs template-registered `on_pre_seal` extraction before folding turns; aborts `Seal` on failure so unsaved personal context is never dropped.
- **4-Stage Progressive Cascade:**
  - *Stage 0 (0-LLM):* Lossless dedup + typed bookmark pointers on Subagent close.
  - *Stage 1 (`utility`):* Rolling summary of oldest closed Subagents citing pointer IDs.
  - *Stage 2 (0-LLM):* Lossless dedup + typed bookmark pointers on older main-Frame tool outputs.
  - *Stage 3 (`utility`):* Structured checkpoint summary with deterministic fallback ladder (`verbatim_tail` → `text_only_tail` → `summary_only` → structural template) verified by `check_history()` and `assert_fixpoint()`.
- **Speculative Background `Seal`:** Spawns compaction asynchronously near threshold against an `Arc`-cloned `FrameLog` keyed by `history_version`, adopting in O(1) if unchanged or discarding cleanly if the Frame diverged.

---

## 5. Reference
- Kim, S., Cheang, K., Ramanathan, M. K., & Deoras, A. (2026). *Recoverable Context Compression for Long-Horizon LLM Agents*. [arXiv:2612.12493](https://arxiv.org/abs/2612.12493).
