# Borril — Memory System Specification (`v0.1`)

> **Goal: Personalization without incorrectness.** Separate authoritative application truth from soft agent observations, prevent contradiction pile-ups, preserve KV prompt caches, and block prompt-injection memory poisoning.

*Note: Append-only trajectory compaction and future Recoverable Context Bookmarking live in [`compression.md`](compression.md).*

---

## 1. The Three Memory Lanes

| Lane | Owner | Mutability by LLM | Prompt Placement | Purpose |
| --- | --- | --- | --- | --- |
| **1. `HostTruth`** | Host application DB | **Read-only** (agent may only *propose* changes via tools) | Layer 2 baseline + Layer 3 diff-only updates | Authoritative domain state (e.g., learner mastery map, exam dates, user permissions) |
| **2. `CoreProfile`** | Borril Instance | **Structured `upsert` / `retire` patches only** | Layer 2 snapshot (frozen per epoch) + Layer 3 `supersede: "append"` mid-session | Bounded living dossier: communication style, recurring habits/misconceptions, active focus, open threads |
| **3. `Vault`** | Borril Instance | **Append / distill** (with provenance) | Pull via `borril_vault_recall` into Layer 3, OR opt-in Eve-style **auto-recall outside `FrameLog`** (`ProjectedRequest.recalled_context`) | Cross-session episodic history & long-tail observations |

---

## 2. Lane 1 — Read-Only `HostTruth`

- Passed by the host app on `instance.dispatch(instance_id, port_id, payload, host_truth)`.
- On hydration, `HostTruth` becomes the Layer 2 baseline (`host_truth_baseline`).
- On subsequent turns within an active burst, Borril computes minimal JSON diffs (`compute_host_truth_diff`) against the baseline and appends **only changed fields** as `FragmentKind::HostTruthDiff` to Layer 3 — keeping Layer 1+2 KV-cached.
- Because the LLM never owns ground truth, hallucinated memory entries cannot corrupt authoritative application state.

---

## 3. Lane 2 — Bounded `CoreProfile` (Zero Contradiction Pile-Up)

- Defined statically on the `Template` as a **typed slot schema** (`CoreProfileSchema`) with explicit per-slot (`max_entries`, `max_entry_chars`) and total (`max_total_chars`) character bounds:
  ```text
  CoreProfileSchema {
    max_total_chars: 3200,
    slots: [
      { name: "preferences",        max_entries: 8,  max_entry_chars: 200 },
      { name: "recurring_patterns", max_entries: 12, max_entry_chars: 240 },
      { name: "open_threads",       max_entries: 6,  max_entry_chars: 200 },
    ]
  }
  ```
- **Patch semantics (`ProfilePatch::Upsert` / `ProfilePatch::Retire`):** Updating a keyed observation *replaces* the outdated belief rather than appending a contradictory duplicate.
- **Cache-preserving mid-session updates (Eve `supersede: "append"` pattern):**
  - Mid-session patches commit to durable storage and append a compact `ProfilePatchNotice` (`FragmentKind::ProfileUpdate`) to **Layer 3** without mutating Layer 2 mid-burst.
  - On the next hydration or compaction epoch, Layer 2 loads the freshly collapsed `CoreProfile` cleanly.
- **Schema Bounds Enforcement:** `CoreProfile::apply_patch` rejects unknown slots, oversized entries, full slots, or total character cap violations deterministically before persisting.

---

## 4. Lane 3 — Provenance-Tagged `Vault` & Closed Learning Loop

- **Strict Isolation:** Partitioned strictly by `namespace` (`vault:{instance_id}` across `BorrilRuntime::vault_recall`, `borril_vault_recall`, auto-recall, and background review; custom/shared read-only namespaces can be queried explicitly via `vault_recall_namespace`). No cross-user leakage by construction.
- **Why Vault Exists:** Within a single session, compacted raw history provides the highest factual accuracy; `Vault` is designed for **cross-session persistence and long-horizon token-cost reduction**, not as a replacement for in-session history.
- **Provenance Metadata:** Every `VaultEntry` carries:
  - `id`
  - `namespace`
  - `category` (`evergreen` vs `episodic`)
  - `content`
  - `source_turn_id` (audit link back to the originating turn)
  - `confidence`
  - `citation_count` & `last_cited_at_ms`
  - `created_at_ms`
- **Zero-LLM SQLite FTS5 Retrieval (`Active v0.1`):**
  - Built-in SQLite **FTS5** (`porter unicode61` tokenizer kept in sync via triggers) powers sub-millisecond, zero-LLM retrieval via the `borril_vault_recall` built-in tool and `vault.recall` UDS RPC.
  - **Citation Feedback Loop (Codex Pattern):** `vault.record_citation` increments `citation_count` and `last_cited_at_ms` so proven useful memories rank above stale noise.
  - *(Optional vector hybrid `embedding_blob` cosine + BM25 fusion and automatic `expires_at_ms` TTL decay remain **Planned**.)*

### Closed Learning Loop (`Active v0.1`)
Templates can opt into a complete closed learning loop without polluting conversation history or blocking user responses:
1. **Auto-Recall Outside History (`auto_recall_vault: true`, `auto_recall_limit: 5`):**
   - Runs asynchronously off the actor loop before invoking the model, querying SQLite FTS5 over `vault:{instance_id}` and attaching results as `FragmentKind::VaultRecall` in **`ProjectedRequest.recalled_context`** — strictly **outside `FrameLog`**.
   - **Untrusted provenance.** The runtime tags recall as `FragmentRole::User` / `FragmentProvenance::User` and includes the source turn, creation date in epoch milliseconds, and recorded confidence. Provider adapters place recalled notes and derived compaction summaries in user content. Tool authorization remains a runtime decision.
2. **Hermes-Style Background Review `WarmFork` (`background_review: true`):**
   - After a turn completes cleanly (and is untainted), the runtime spawns an asynchronous, non-blocking ephemeral **`WarmFork`** reviewer subagent against the O(1) Copy-on-Write cached prefix.
   - The reviewer distills durable learnings into `Vault` / `CoreProfile` out of band with zero added latency to the user's turn.

---

## 5. Anti-Poisoning & Security Invariants

1. **Persistent Cross-Turn & Cross-Compaction Untrusted Taint + Mutating Tool Gating (`Active v0.1`):**
   - Tools declare `TrustLevel::Trusted` or `TrustLevel::UntrustedExternal`.
   - When an `UntrustedExternal` tool output enters a turn, `FrameEntry.metadata.tainted` and `instances.tainted` are recorded durably and `turn.tainted` latches `true`.
   - **Cross-Turn, Cross-Compaction & Subagent Inheritance:** Taint persists across turns, hibernation, and compaction (`instances.tainted`). `spawn_subagent` is classified `Exclusive` (so tainted parents require explicit approval before spawning), and child subagents inherit parent taint so they cannot launder untrusted content into unrestricted `Exclusive` tool calls.
   - **Dual Enforcement:** While tainted:
     - All writes to `CoreProfile` and `Vault` are **blocked** (preventing indirect prompt injections from becoming permanent memory).
     - Any unapproved mutating (`Exclusive`) tool call **automatically suspends** with `PendingInteraction { kind: "tainted_tool_approval", .. }`, requiring explicit host/user approval before side effects execute.
2. **Owner-Tracked Provenance (ZeroClaw Pattern):**
   - Memory blocks, host truth diffs, gate feedback, and interruption notices travel as typed `ProjectedBlock::Fragment(ContextFragment)` with explicit `FragmentKind`, `FragmentRole`, and `FragmentProvenance` — never inferred by regex-scanning raw message text.
3. **Compaction Lifecycle Hooks & Future Pre-Seal Flush:**
   - Hosts can hook `before_compact` / `after_compact` over UDS to inspect or flush memory before append-only compaction advances `checkpoint_seq`.
   - A blocking `on_pre_seal` flush for cache-warm idle `Seal` remains **Planned** alongside `Seal` in [`compression.md`](compression.md).
