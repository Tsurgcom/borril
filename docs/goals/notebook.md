# Notebook

## Goal

Give each agent session an opt-in, store-backed tree of durable UTF-8 text documents (`notebook`) that works with zero host filesystem or sandbox dependency, and composes cleanly with proactivity, `coding`, and `sandbox`.

- **Core store-backed documents.** Persist per-instance UTF-8 text documents in `BorrilStore` (SQLite and PostgreSQL) with path, content, revision, provenance (`user` or `model`), pinned flag, and per-file / per-instance byte and count limits. Delete documents atomically on instance erasure and export them with instance state.
- **Shared pure text-editing core.** Drive `notebook`, `coding`, and `sandbox` from one pure text-editing engine (`read` with `offset`/`limit`/`rev`, single-pass exact `edit`/`multi_edit` with CRLF fallback and near-match hints, revision-guarded `edit_lines`/`multi_edit_lines`, `write`, `grep`, `glob`, `list`).
- **Independently toggleable per agent.** Off by default on `AgentDef` / `Agent`. Agents that enable only `notebook` get the standard file tool names directly without a path prefix; agents that also enable `coding` or `sandbox` route `%/...` paths to the notebook via `ToolCx` and get a cross-root `copy(from, to)` tool so moving large files between `%/` and `/workspace` or the host project avoids re-emitting them in output tokens.
- **Cache-preserving pinned documents and proactive heartbeats.** Freeze pinned notebook documents (such as `%/heartbeat.md`) into the Layer 2 epoch baseline at epoch start and compaction. Mid-epoch model edits stay visible through Layer 3 tool calls without touching Layer 1 or Layer 2; mid-epoch host edits append compact unified diffs to Layer 3 like `HostTruthDiff`. Proactive checks stay independent of `notebook`, and compose with a pinned heartbeat document when both are enabled.
- **Inbound upload routing.** Let hosts opt in to routing large uploaded UTF-8 text files into `%/uploads/...` and placing a short pointer in the user message so the model inspects them with `grep` and `read` instead of paying context tokens for unread lines.
- **User message macros.** Expand saved notebook documents into incoming user messages via a macro (such as `%name`), tracking provenance so model-written text never silently elevates into trusted system or user authority.
- **Outbound file delivery.** Provide a `send_file` tool that snapshots a file from `notebook` (`%/...`) or `sandbox` as a durable turn artifact, runs it through output hygiene, and emits a typed delivery event to the host in ~15 output tokens.

## Why

Agents need a place for evolving long-form text—proactive heartbeats, working notes, reusable prompt instructions, and large user-uploaded files—that is cheaper than rewriting a whole document on every turn and more flexible than rigid itemised todo lists. Keeping `notebook` in core (`borril-kernel`, `borril-runtime`, `BorrilStore`) gives it SQLite/PostgreSQL durability, atomic erasure, Layer 2 baseline + Layer 3 append-only diff projection without breaking the prompt cache, and clean composition with proactivity and `ToolCx`, while keeping it opt-in so agents that do not need it pay zero tokens or queries.

## Done when

- `BorrilStore` (SQLite and PostgreSQL, with schema upgrade fixtures) persists, lists, updates, exports, and erases per-instance notebook documents, passing conformance and upgrade tests.
- An agent with `notebook` enabled can `read`, `write`, `edit`, `edit_lines`, `multi_edit`, `multi_edit_lines`, `grep`, `glob`, and `list` documents across restarts without `coding` or `sandbox`.
- Pinned notebook files project into Layer 2 per epoch and append compact diffs on external edits without invalidating the Layer 1/Layer 2 prompt cache; proactive checks compose cleanly with a pinned heartbeat document while remaining usable without `notebook`.
- Large text uploads route to `%/uploads/...` when enabled, macros expand with provenance tracking, `%/` + `copy` bridge `notebook` with `sandbox`/`coding`, and `send_file` delivers files from either root through output hygiene.
