# Recovery

## Goal

Every accepted request ends in exactly one durable outcome, whatever happens to the process.

- **Restart.** Load and validate versioned definitions before declaring readiness. Reconcile pending work continuously in bounded pages, including expired claims and missing tool bindings. Show a clear blocked state when work can't continue.
- **External effects.** Record each tool's intended effect and the policy decision before dispatch. Reuse a stable effect ID on retry. When the outcome is unknown, require a receipt or reconciliation instead of repeating the call.
- **Reattach.** Clients follow committed events from the store by cursor, independently of the request that started the work, and see expired cursors explicitly.

## Why

The fence protects Borril's own state, but not an external service. A process killed between sending an email and recording it must not send it twice, and a client that reconnects must see the result of work recovered without it. Recovery is the core promise of a durable harness, so it gates any production claim.

## Done when

- A kill and restart with unexpired leases and more than 256 pending IDs leaves every accepted ID terminal, suspended or explicitly blocked.
- Fixture effects are never duplicated, ambiguous external effects are never repeated automatically, and each request has one durable terminal result.
- Cursor replay works across suspend and resume, and on reconnect during and after a turn.
