# Recovery

## Goal

Every accepted request ends in exactly one durable outcome, whatever happens to the process.

- **Restart.** Load and validate versioned definitions before declaring readiness. Reconcile pending work continuously in bounded pages, including expired claims and missing tool bindings. Show a clear blocked state when work can't continue.
- **External effects.** Calls are recorded before dispatch, a declared `Rerun` reuses the call ID, and an unknown outcome of an undeclared tool ends as `RecoveryRequired`. Still missing: let a tool attach a receipt, so recovery can reconcile an unknown outcome instead of asking a person.
- **Reattach.** Clients follow committed events from the store by cursor, independently of the request that started the work, and see expired cursors explicitly.

## Why

The fence protects Borril's own state, but not an external service. A process killed between sending an email and recording it must not send it twice, and a client that reconnects must see the result of work recovered without it. Recovery is the core promise of a durable harness, so it gates any production claim.

## Done when

- A kill and restart with unexpired leases and more than 256 pending IDs leaves every accepted ID terminal, suspended or explicitly blocked.
- An interrupted call with an unknown outcome is reconciled from its receipt when the tool left one.
- Cursor replay works across suspend and resume, and on reconnect during and after a turn.
