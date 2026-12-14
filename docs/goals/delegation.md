# Delegation

## Goal

Agents split work across subagents only when that helps, and nested work never deadlocks.

- Admit runnable work in bounded stages and account for reservations across the whole tree.
- Hand child results to the parent as typed result artifacts.
- Give parallel edits isolated workspaces with deterministic integration, and check eligible results with an independent verifier.

## Why

A tree that admits more work than it can run, or reserves budget per child without seeing the whole tree, can stall or overspend however carefully each child is bounded. Failed handoffs are the most common way multi-agent systems fail ([Cemri et al.](https://arxiv.org/abs/2503.13657v3)), so task contracts need to be persisted and checked.

## Done when

- Widths of 2 to 8 ship for a workload only where they improve verified outcomes or time to result at the same total budget.
