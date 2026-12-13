# Delegation

## Goal

Agents split work across subagents only when that helps, and nested work never deadlocks.

- Admit runnable work in bounded stages, release capacity while a parent waits, and account for reservations across the whole tree.
- Make parent and child links durable, with typed task inputs and result artifacts, and propagate join and cancel.
- Give parallel edits isolated workspaces with deterministic integration, and check eligible results with an independent verifier.

## Why

Children currently hold permits while waiting, so a saturated root can leave every descendant waiting forever. Failed handoffs are the most common way multi-agent systems fail ([Cemri et al.](https://arxiv.org/abs/2503.13657v3)), so task contracts need to be persisted and checked.

## Done when

- Nested work progresses at width 1 and when every slot is occupied.
- A failed child is still visible after a restart.
- Widths of 2 to 8 ship for a workload only where they improve verified outcomes or time to result at the same total budget.
