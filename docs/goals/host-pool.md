# Host pools

Target: after the owner decides, before release 0.4.

## Goal

A web backend with several worker processes (`gunicorn -w 4`, `node:cluster`, several pods) can let every worker host the agent's tools, instead of running one tool-owning host process beside workers that connect as `client`.

- **Opt in.** A host joins a pool explicitly, with one option on `Agent` and `BorrilClient` that sends today's `takeover` and a pool name as `host_id`. Without it a second host still fails with `-32005`, so two different apps can't silently share an agent.
- **Routing.** A new tool call goes to a live connection of the pool that registered the tool: round robin or the fewest calls in flight, instead of always the newest member as now.
- **Failover.** When a member disconnects, new calls go to the others. A call already sent to the member that died ends with the existing `host peer disconnected` error and is never sent again: the call was persisted before it ran, the tool may have had its effect, and the model decides what to do next, as it does with one host today.
- **Same definitions.** Members register the same tools, templates, gates and hooks. The daemon records a digest of each member's registration and refuses a member whose digest differs, unless it is a takeover for a rolling deploy, so an old worker can't keep routing calls to tools the new release removed.
- **Callbacks.** Gates, hooks and `on_reply` handlers go to one live member, the same way as tool calls.

## Why

Today a deployment with several workers needs a separate host process, which is one more thing to run and the one place where all tool calls run. The parts are mostly there:

- `host.hello` with `takeover` lets a second host join beside the first (`promote_host_peer` in `crates/borrild/src/bridge.rs`).
- `resolve_owner_peer` falls back to any live connection with the same `host_id` when the owner is gone.
- `detach_peer` moves the default callback peer and the hooks to a survivor.

`TestSeveralHosts` in `sdk/python/tests/test_tcp.py` shows that a call goes to the newest host and falls back to the older one after the newest leaves.

## What is missing

- No `Agent` option sends `takeover`. `BorrilClient` has one, but an `Agent` on a shared client needs that client connected first.
- Every call goes to the newest member, so the pool fails over but does not spread load.
- Nothing checks that members registered the same thing. The last registration wins.
- Hosts with different `host_id`s don't fail over to each other. The `Agent` default `borril-agent` happens to match across workers.

## Guarantees to keep

Persist-before-execute and the lease fence don't change. Only the daemon commits, and a pool changes which connection a persisted call is sent to, never whether it is recorded first or how often it is sent. A call is sent to exactly one member. The member's reply is accepted only from the connection it was sent to, as `complete_callback` already checks by `conn_id`.

## Done when

- Four workers on one daemon each host the agent. Killing any of them mid-turn fails only the calls it held, and the next calls run on the others.
- Tool calls spread across members under load, within 25% of even.
- A member with a different tool set is refused with an error that names the difference.
- The Python and TypeScript SDKs expose the option, and the web-apps guide shows it beside the single-host recipe.
