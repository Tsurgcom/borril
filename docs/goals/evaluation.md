# Comparative evaluation

## Goal

Make one honest, reproducible claim: on a named workload, Borril completes verified work faster or cheaper than Pi, Hermes Agent and Codex, and recovers from interruptions.

- Run matched-model comparisons (same model snapshots, effort, tools, task image and limits) separately from each harness's native defaults.
- Use pinned Terminal-Bench and SWE-bench Pro releases, plus held-out Borril tasks for cumulative edits, approval and resume, duplicate delivery and handoffs.
- Grade the final state with a grader the agent can't edit, and inject faults around claims, effect dispatch, commits and reconnection.
- Compare a single agent with delegation at the same total budget.

## Why

Published harness comparisons rarely isolate the harness from the model or the run selection ([Tan et al.](https://arxiv.org/abs/2612.00693), [Bjarnason et al.](https://arxiv.org/abs/2602.07150)). A claim that can't be reproduced is worth nothing, and a protocol frozen before the runs is the only defence against cherry-picking.

## Done when

- The minimum worthwhile improvement is frozen after a pilot, for example five points of verified completion at comparable cost, or 15% lower cost per verified completion with completion within two points, and checked with paired 95% intervals.
- Results report solve rate, `pass^k`, cost per verified completion, latency percentiles, interventions, cache use and recovery, with a manifest that reproduces each run.
- Null and unfavourable results are published under the same protocol.
