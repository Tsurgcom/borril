# Fleet scale

## Goal

One deployment holds many idle agents and many active turns, with known limits.

- Add authenticated workspace principals, per-tenant quotas, worker leases and bounded queues.
- Add a Postgres store that passes the store conformance suite, first for a single daemon and then for several workers sharing it under store leases.
- Bound per-instance caches so memory stays flat after idle eviction.
- Archive old compacted history off the critical path.
- Add backup and restore, audit events and operations runbooks.

## Why

Idle agents, queued work, active model calls and child jobs load a system in different ways. A single throughput number hides the dimension that actually breaks first.

## Done when

- A synthetic sweep records 100, 1,000 and 10,000 runnable turns, and 100,000 persisted idle IDs, each measured separately from active provider work.
- Each tier publishes queue delay, throughput, memory, restart recovery, cross-tenant denial and provider quota behaviour, and a tier advances only while its stated limits hold.
