# Context and compaction

## Goal

Long-running agents keep exact facts and stay cheap, on whichever model is actually serving them.

- **Budget per model.** Recompute the usable context whenever the model changes, including failover to a smaller fallback and resuming a suspended turn.

## Why

Summaries lose the details users later ask about, and recomputing a cold prefix is the largest cost for agents that come back after a pause. Compacting for the wrong model's window fails exactly when a fallback kicks in.

## Done when

- Fake-clock tests cover early and missed deadlines, overlapping turns, restarts, policy changes and fallback to a smaller model.
- An evaluation across model families compares no compaction, mechanical elision, summarization and idle compaction on task success, fact retention, cached input, maintenance spend and resume latency.
- Billable idle compaction is on by default only where it shows a cost or latency gain at equal quality.
