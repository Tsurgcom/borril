# Context and compaction

## Goal

Long-running agents keep exact facts and stay cheap, on whichever model is actually serving them.

- **Budget per model.** Recompute the usable context whenever the model changes, including failover to a smaller fallback and resuming a suspended turn.
- **Recoverable compaction.** Before an observation is summarized away, store it verbatim under a stable bookmark, so one `load(id)` tool can bring it back exactly ([Kim et al.](https://arxiv.org/abs/2612.12493)).
- **Staged compaction.** Remove duplicates and stub old tool output before paying for a summary, then fall back through a deterministic ladder if the summary fails. Run compaction in the background near the threshold and adopt it only if history hasn't changed.
- **Cache-aware idle compaction.** For an idle personal agent, compact shortly before the provider's cache would expire, within an explicit budget. Never send a request only to keep a cache warm.

## Why

Summaries lose the details users later ask about, and recomputing a cold prefix is the largest cost for agents that come back after a pause. Compacting for the wrong model's window fails exactly when a fallback kicks in.

## Done when

- Fake-clock tests cover early and missed deadlines, overlapping turns, restarts, policy changes and fallback to a smaller model.
- An evaluation across model families compares no compaction, mechanical elision, summarization and idle compaction on task success, fact retention, cached input, maintenance spend and resume latency.
- Billable idle compaction is on by default only where it shows a cost or latency gain at equal quality.
