# Token efficiency follow-ups

## Goal

Keep long-running multi-agent and repository-scale sessions lean on input tokens without losing detail.

- **Subagent-to-notebook handoff (`output_path` on `spawn_subagent`).** Allow a parent agent to pass an optional `output_path` (such as `%/research/auth.md`) when spawning a subagent. Borril writes the subagent's full final reply into the shared session notebook and returns only a short preview, path, revision (`rev`), and byte length to the parent, so the coordinator inspects only the sections it needs via `read(outline=true)` or `read(ranges=...)` instead of keeping every subagent essay in Layer 3 forever.
- **Per-file match caps on `grep` (`max_per_file`).** Allow capping matches per file in `content` mode in [`crates/borril-plugins/src/coding/search.rs`](../../crates/borril-plugins/src/coding/search.rs) and [`crates/borril-runtime/src/notebook.rs`](../../crates/borril-runtime/src/notebook.rs), so one noisy generated or test file with hundreds of hits cannot exhaust `max_results` and hide matches in every other file.
- **Consecutive duplicate-line collapsing in `bash` output.** Collapse consecutive identical lines (`[repeated N times]`) inside the streaming `TerminalNoiseFilter` in [`crates/borril-plugins/src/output.rs`](../../crates/borril-plugins/src/output.rs) before the head/tail byte cap, preventing runaway log loops from evicting real errors.

## Why

Subagent reports, one-file grep floods, and repetitive shell output are the main remaining sources of avoidable context growth after multi-range reads, structural outlines, streaming ANSI/CR cleanup, zero-read appends, and notebook-aware compaction.

## Done when

- `spawn_subagent` accepts optional `output_path` when the session enables `notebook`, persists the full reply under the root session's notebook (enforcing limits and masking), and returns a compact summary handle to the parent.
- `grep` supports `max_per_file` across `coding` and `notebook`, with tests proving matches from later files remain visible when an earlier file has many hits.
- `collect_output` collapses consecutive identical lines before the byte cap without breaking existing secret-masking or truncation-boundary invariants.
