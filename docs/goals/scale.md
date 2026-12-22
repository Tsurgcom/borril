# Fleet scale

Target: release 0.4.

## Goal

Several `borrild` processes serve one Postgres store, on one machine or many, and adding a process adds capacity.

- **Shared store.** Replace the advisory lock that gives a schema to one daemon with per-instance ownership under the store leases, which already fence every write. A daemon claims an instance when work arrives for it and lets go when it hibernates.
- **Routing.** A request may reach any daemon. The daemon that doesn't own the instance forwards it or hands over the claim, so a client never needs to know which one does.
- **Failure and rollout.** When a daemon dies, the others take over its instances once the leases expire. One that is asked to stop drains first, so a rolling update moves work instead of cutting it off.
- **Kubernetes.** Add a manifest or Helm chart with readiness that means "can claim work", a drain on `SIGTERM`, and metrics a pod autoscaler can use, such as queue delay and resident agents.
- **Performance.** Bound per-instance caches so memory stays flat after idle eviction, archive old compacted history off the critical path, and consider one heartbeat per process instead of one lease write per resident agent.
- **Fairness.** Bounded queues and quotas per tenant, so one busy tenant can't starve the rest.

## Why

One daemon per store limits a deployment to one machine and makes every deploy a short outage. Idle agents, queued work, active model calls and child jobs load a system in different ways, so a single throughput number hides the dimension that breaks first.

## Done when

- Three daemons on one Postgres schema run a fleet, and killing any of them at any point leaves every accepted turn with exactly one outcome.
- Throughput with four daemons is at least three times that of one, on a workload where the model is not the limit.
- A rolling restart under load loses no turn and shows clients no error they have to handle.
- A synthetic sweep records 100, 1,000 and 10,000 runnable turns and 100,000 persisted idle agents, each measured separately from model time, with queue delay, throughput, memory and recovery time published for each tier.
