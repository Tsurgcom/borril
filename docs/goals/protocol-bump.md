# Protocol bump 0.16

## Goal

One wire-protocol bump closes every gap the reference gateway in [`sdk/python/examples/gateway/`](../../sdk/python/examples/gateway/) found (G-01 to G-18), so a web backend can serve many end users through one daemon connection without matching error text, keeping its own audit log or reordering events. When this goal is done the gateway has no workarounds left.

### Open findings

- **G-01** Approvals and messages record only the connection label, never the end user.
- **G-02** Who answered is not stored; `events_since` and history lose it.
- **G-03** Any client connection reads and drives every user's session.
- **G-04** No way to list one key's pending interactions.
- **G-05** Stale, duplicate, wrong-session and role-refused answers are all `-32002` with no data.
- **G-06** A cursor past the head is echoed back, not refused.
- **G-07** Sequence numbers restart after erasure, so an old cursor silently skips events; pruned cursors are not detected.
- **G-08** An idle client connection does not reconnect after a daemon restart, and the error is a raw OS exception.
- **G-09** A reused idempotency key with a different payload is a generic store error.
- **G-10** Overload is `-32603` like any internal fault; the per-connection limit is hard-coded.
- **G-11** Replayed and live events interleave out of order (root cause G-16).
- **G-12** A stream opened mid-turn has no live state; durable events use a different vocabulary in `events_since` than in streams.
- **G-13** Client methods return untyped dicts; streams need a `cast` to `aclose()`.
- **G-14** `connect_uds` takes no label or reconnect budget.
- **G-15** Cancel takes no turn id and does not say whether it cancelled anything.
- **G-16** A dispatch without a stream fans its turn out to every subscriber on the connection.
- **G-17** Live events carry a durable-looking `event_seq`.
- **G-18** An answer has no idempotency key, so a lost reply cannot be retried safely.

### Decided contract

**Versions.** `PROTOCOL_VERSION` is `0.16` ([wire.rs](../../crates/borrild/src/wire.rs), [wire.py](../../sdk/python/borril/wire.py)). `MIN_PROTOCOL_VERSION` rises to `0.15`: a hello below it is refused with the existing version error. A `0.15` client still connects and gets today's shapes and error codes; everything below is negotiated per connection, so a `0.15` client sees none of it. New codes are returned only to `0.16` connections; a `0.15` connection gets the code it gets today.

**Error codes**, constants in `wire.rs` and `wire.py`, checked by `check-versions.sh`:

| name | code | `data` | retry? |
|------|------|--------|--------|
| `OVERLOADED_CODE` | -32009 | `{retry_after_ms, max_inflight, max_queued}` | yes, after `retry_after_ms` |
| `IDEMPOTENCY_CONFLICT_CODE` | -32010 | `{idempotency_key, turn_id}` (the original turn) | no |
| `ALREADY_ANSWERED_CODE` | -32011 | `{interaction_id, by, principal, approved, decision, turn_id}` | no; show the winner |
| `INTERACTION_NOT_PENDING_CODE` | -32012 | `{interaction_id, pending_interaction_id}` (null when none) | no; refresh |
| `ROLE_FORBIDDEN_CODE` | -32013 | `{method, role}` | no |
| `OUT_OF_SCOPE_CODE` | -32014 | `{method, instance_id or key}` | no |
| `CURSOR_INVALID_CODE` | -32015 | `{after_seq, latest_seq, oldest_seq}` | no; restart from `oldest_seq - 1` or `0` |
| `CURSOR_EXPIRED_CODE` | -32016 | `{after_seq, latest_seq, oldest_seq}` | no; resync from history |

`-32006` timeout stays retryable as before. `-32002` keeps meaning a validation failure.

**Field names.**

- **Principal:** an optional top-level member `"principal": "<string>"` of the JSON-RPC request object, beside `method` and `params`, not inside `params`. It applies to every method, so none can omit it. It must be a non-empty string of at most 256 characters, or the request fails with `-32602`. The daemon trusts it on client and host connections (the socket is uid-checked), stores it with each answer and message, and shows it in events and history. In Python it is carried by `client.acting_as(principal)`, a view that shares the connection and sets the member on every request.
- **Events and history carrying the principal:** `interaction_answered` and `user_message` in `agent.event`/`watch` gain `principal`, and `user_message.source` gains `principal`. `source.kind` is `"client"` for a client connection instead of `"host"`. `by` stays the connection label. History entries (`UserMessage`, `ToolResult`) gain a `principal` field.
- **Durable answer:** a new stored event, `interaction.answered`, with data `{interaction_id, approved, decision, by, principal, idempotency_key, turn_id}`. It is in `events_since` and replays on subscribe.
- **Scope:** an optional hello param `scope`, either `{"keys": ["k1", ...]}` or `{"key_prefix": "u-"}`. The hello reply echoes `scope`. The dispatcher enforces it once for every method, refusing out of scope with `OUT_OF_SCOPE_CODE`. A subagent's instance resolves to its root session's key. `instance.list` is filtered to the scope instead of refused. Scope-neutral methods are `host.hello`, `daemon.health`, `daemon.stats`, `registry.list` and `instance.list` (filtered); every other method must name an in-scope instance or key, or is refused. Unscoped connections keep today's access to every key, and the docs say so plainly. Scope never downgrades silently: the daemon refuses `scope` with `-32602` when the negotiated version is below `0.16`, and the SDK refuses to connect when it asked for a scope the hello reply does not echo. `acting_as` raises below `0.16`.
- **Scope target per method:** most methods name `instance_id`, or `template_id` with `key` (`schedule.list`, `subagent.*`), and are checked against it. `user.daily_spend` is checked by `key`. `artifact.get` is checked by the artifact's owning instance. `trace.query` and `metrics.summary` need an `instance_id` on a scoped connection. `command.list` is neutral with `template_id` alone and checked when it names an instance. `instance.unsubscribe` acts on the connection's own subscription and is neutral. Stream A records this as a column in the `METHODS` table, and `a_scoped_client_is_refused_every_method_outside_its_scope` follows it.
- **Pending list:** `instance.list` takes `key` (exact key filter) beside `template_id` and `lifecycle`.
- **Cursors:** `events_since` and `instance.subscribe` keep `after_seq`. Replies gain `oldest_seq`, the oldest durable seq still stored (or `latest_seq + 1` when none), and `latest_seq` is the real head, never an echo of the caller's cursor. Seqs per instance id stay monotonic across erasure: a recreated instance continues above every seq its id had before, so no epoch field is needed. The daemon checks expiry first: a non-zero `after_seq` below `first_event_seq - 1` (a cursor from an erased incarnation of the id) or below `oldest_seq - 1` (pruned) is `CURSOR_EXPIRED_CODE`. Only then is `after_seq > latest_seq` `CURSOR_INVALID_CODE`. So a recreated instance with no events yet reports an old cursor as expired, not invalid, whatever other instances wrote meanwhile.
- **Durable marker:** every event record and notification sent to a `0.16` connection carries `durable: true|false`. Only durable ones carry `event_seq`; live ones keep `stream_seq` and have no `event_seq`.
- **Durable event shape:** `events_since` records and replays use the notification vocabulary: `{type: "turn.completed", event_seq, turn_id, durable: true, data: {...}}`, replacing the externally tagged `{"event": {"TurnFinished": {...}}}` for `0.16`. See the vocabulary decision below.
- **Snapshot:** the `instance.subscribe` reply gains `active_turn`: `{turn_id, state, tool: {call_id, name} | null, text}`, or `null` when idle.
- **Delivery (G-16):** `instance.dispatch`, `instance.resume`, `instance.steer`, `instance.edit` and `command.invoke` take `deliver: "none" | "caller"`. For `0.16` the default is `"caller"` when `stream_id` is given and `"none"` otherwise; the untargeted broadcast copy is gone. `0.15` keeps today's broadcast.
- **Resume idempotency:** `instance.resume` takes `idempotency_key`. A retry with the same key returns the original result with `replayed: true`; a different key after the answer gets `ALREADY_ANSWERED_CODE`. The reply is `{turn_id, replayed}`.
- **Cancel:** `instance.cancel` takes an optional `turn_id`. The reply for `0.16` is `{cancelled: bool, turn_id: string | null}`; a `turn_id` that is not running, suspended or queued gives `cancelled: false`. A queued turn named by `turn_id` is removed. `0.15` keeps `{status}`.
- **In-flight limit:** `borrild --max-inflight-requests N` (and the config file key `max_inflight_requests`) sets the per-connection limit; the queue holds as many again. The hello reply and `daemon.stats` report `max_inflight_requests`.
- **Python SDK:** `BorrilClient(scope=...)`, `client.acting_as(principal)`, `resume(..., idempotency_key=)`, `cancel(..., turn_id=)`, `list_instances(..., key=)`, `BorrilClient.connect_uds(..., label=, max_reconnect_attempts=, reconnect_timeout=)`, `Agent(..., reconnect_timeout=)`, and a `BorrilConnectionLost` exception raised when a connection drops and `auto_reconnect` is off. With `auto_reconnect` on, every connection reconnects lazily on its next request.

**Event vocabularies (G-12).** The three shapes are not equally deliberate. `turn.*`/`tool.*` notifications are the coarse lifecycle a host has had since 0.8. `agent.event` (what `watch` yields, `turn_finished`, `interaction_answered`) is the rich `AgentEvent` stream that 0.13 added for terminals, live only by design ("Live events are ephemeral; outcomes replay" in [protocol.md](../design/protocol.md)). The `events_since` record is the stored `HostEvent` in serde's external tagging. That is the Rust type's own form rather than a designed wire shape, but it has consumers: the CLI's attach client deserializes it as `HostEvent` (`crates/borril-cli/src/link.rs`), `BorrilClient.wait_turn` polls it (`sdk/python/borril/client.py`, the `"TurnFinished" in ev` check), and `types.py` documents it. Stream B moves all three when it changes the shape for `0.16`. Decision: keep the two live layers and document them as different audiences, and make durable events speak the notification vocabulary, with one JSON Schema for the durable set. `watch` stays the rich, live-only stream. Stream B records this in `docs/design/protocol.md`.

**Store schema.** One step, `SCHEMA_VERSION` 19 to 20, owned by stream B. It adds `instances.first_event_seq`. A new instance starts `next_event_seq` and `first_event_seq` above the highest durable-event cursor ever issued (SQLite `sqlite_sequence` for `durable_events`; Postgres `durable_events_cursor_seq`), which keeps seqs per instance id monotonic across erasure without keeping a tombstone of the erased id. Existing rows get `first_event_seq = 1`. `oldest_seq` is `MIN(event_seq)` for the instance. The principal, the answer record and the resume idempotency key live in stored JSON (`durable_events.event_json`, `frame_entries.metadata_json`), which needs no column. If stream B adds an index to look an answer up by `interaction_id`, it goes in the same step. Before the bump, commit the `v19.sqlite.sql` and `v19.postgres.sql` fixtures as AGENTS.md describes. The colon ban needs no upgrade step; existing colon-named data is not migrated.

### Ownership

- **Stream A:** hello, dispatch, resume and answers, principal, scope, the pending list and the colon ban. Findings G-01, G-02, G-03, G-04, G-05, G-09, G-15 and G-18 (the durable answer event belongs to A; its storage path is B's).
  - Raise `MIN_PROTOCOL_VERSION` to `0.15` in `wire.rs`, `wire.py` (checked by `check-versions.sh`), and move the pre-0.15 hellos in `crates/borrild/tests/it` (`"0.1"` to `"0.14"`, about 50 sites) to `0.15` or delete them. Remove `instance.clear_taint` and its no-op handler (`server.rs`, `methods.rs`, the SDK), the `LEGACY_TOOL_PERMISSIONS_PROTOCOL` paths, the pre-0.15 `tainted_tool_approval` kind in `sdk/python/borril/dialogs.py`, the `"pre-0.15 clients review mutating calls"` case in `registry_e2e.rs`, every version gate below `0.15` in `methods.rs` (`RICH_EVENTS_PROTOCOL`, `STRUCTURED_NOTIFICATIONS_PROTOCOL`), and the version list in `crates/borril-runtime/src/profile.rs` and `crates/borril-eval/examples/scale_sweep.rs`. Then un-ignore `a_hello_below_0_15_is_refused`. This sweep touches the same test files stream B edits, so stream A does it first and alone, before B starts on `crates/borrild/tests/it`.
  - Colon ban: forbid `:` in agent and template ids and agent names at one kernel validator, called by `InstanceId` construction from untrusted input, `register_template` (it already refuses, in `runtime.rs`), `template.upsert`, `schedule_instance` (`server.rs`), the store's mailbox and instance writes, `Agent(name=...)` in Python, and CLI agent files. Instance ids are parsed by the first colon; keys keep colons.
  - **Dead code once the ban lands**, to delete:
    - `crates/borril-runtime/src/erasure.rs`: `owner_of`, `RuntimeInner::all_known_templates`, `owned_by` (including its `matches(':').count() == 1` test), the ambiguous branch of `resolve_template_instances`, the "may belong to another agent whose name extends this one" skip in `delete_key`, and the doc text about colon-extended names in `delete_agent`.
    - `AgentDeletion::skipped_ambiguous` in `crates/borril-runtime/src/store/mod.rs`, its wire field in `server.rs` (`handle_agent_delete`), the CLI's `skipped_ambiguous` handling in `crates/borril-cli/src/main.rs`, and the Python docs in `agent.py` and `client.py`.
    - `BorrilStore::known_templates` and the `KNOWN_TEMPLATES` queries in `store/sqlite/erasure.rs` and `store/postgres/erasure.rs`, plus the `instances_with_template` lookup `owned_by` uses only for disambiguation.
    - `TEMPLATES_WITH_COLON_FOR_KEY` and its loop in `instances_with_key` (both backends).
    - The `assistant:pro` ambiguity cases in `crates/borril-runtime/src/store/conformance.rs` (from line 1038), and the matching docs: the ambiguous-names entry in [stores.md](../design/stores.md), `docs/goals/recovery.md`, and the website pages that mention `skipped_ambiguous` (`cli/(commands)/agents.mdx`, `guides/(production)/data-and-privacy.mdx`, `reference/rust/runtime.mdx`, `reference/python/agent.mdx`, `reference/python/client.mdx`, `reference/(spec)/(daemon)/protocol.mdx`).
  - **Places that join or split ids on `:`**, which are correct after the ban and need no change beyond the validator: `InstanceId::canonical` (`crates/borril-kernel/src/types.rs`); `parse_instance_id` (`crates/borrild/src/wire.rs`); `split_canonical` (`store/shared.rs`); `parse_ids` and `remove_unrecorded_subagent_rows` (`store/sqlite/erasure.rs`, `store/postgres/erasure.rs`); `INSTANCE_IDS_WITH_KEY` and `INSTANCES_OF_TEMPLATE` (both erasure modules); the idle-compaction split in `store/sqlite.rs` (`due_idle_compactions`) and the instance-key split at `store/sqlite.rs` near line 2625; the `substr(instance_id, length(template_id) + 2)` key index and query (`store/sqlite.rs`, `store/postgres/schema.rs`, `store/postgres.rs`); the template prefix filters (`substr(instance_id, 1, length(?) + 1) = ? || ':'` in `store/sqlite.rs`, `starts_with(instance_id, $n || ':')` in `store/postgres.rs`); `list_instances` and `decorate_rows` (`runtime.rs`); the canonical split in `runtime.rs` near line 3855; `proactive.rs` near line 431; `subagent.rs` near line 1227; `server.rs` near line 6602; `crates/borril-cli/src/agents.rs` near line 259. Port gate keys (`format!("{template}:{port}")` in `actor.rs`, `subagent.rs`, `runtime.rs`, `bridge.rs`, `server.rs`) also join on `:` and stay unambiguous once template ids have no colon.
  - Tests stream A still adds: a scoped connection reaching a subagent of an in-scope session (its instance resolves to the root session's key) and refused one of an out-of-scope session; and `artifact.get` refused for another key's artifact.
- **Stream B:** events, subscribe, cursors and the store schema step. Findings G-06, G-07, G-10, G-12, G-16 and G-17.
- **Stream C:** the SDK connection layer. Findings G-08, G-14 and G-11 (the SDK side of G-16: no untargeted copy to a slot that has its own subscription), and the host reconnect budget (`reconnect_timeout`).
- **Last, after A and B:** typed returns, G-13: dataclasses for `inspect`, `events_since`, `resume`, `cancel`, `list_instances`, `instance_history` and `watch`, and streams typed as `AsyncGenerator`.

### Gateway workarounds to delete

Each one goes when its finding closes; none may be left.

- `_Link` reconnect-and-retry wrapper, `reconnects` and `Gateway.reconnects` (`core.py`): G-08.
- `_translate` matching message text (`"too many requests waiting"`, `"is not suspended on interaction"`, `"idempotency key"`): G-05, G-09, G-10. It maps codes instead.
- `_NO_STREAM` passed as `stream_id` on `send` and `answer`: G-16 (and G-11).
- `check_cursor` and `latest_seq` (an extra `inspect` round trip before each read): G-06, G-07.
- The hold-back and dedup loop in `follow` (`expected`, `held`): G-11, G-16, G-17.
- `_event` treating only `is_terminal` events as durable: G-17.
- `events` parsing the Rust enum tag (`next(iter(raw))`): G-12.
- `AnswerRecord`, `_answers`, `answers()` and `GET /v1/answers` kept in process memory: G-01, G-02. They read the stored `interaction.answered` events instead.
- `answer(..., retry=False)` and `ConnectionLost` on a lost reply: G-18.
- The hashed key in `instance_for` as the only isolation: G-03. The gateway connects scoped (`key_prefix` `"u-"`) and passes each request's principal.
- `pending` reading `inspect` of one instance: G-04, via `list_instances(key=...)`.
- `cancel` returning the raw `status` string: G-15.
- The bare `BorrilClient(...)` constructor in `_new_client`: G-14.
- `cast(AsyncGenerator, ...)` in `follow` and dict parsing throughout: G-13.
- The `label` docstring claiming the daemon records it as every approval's answerer: G-01.

## Why

A backend that serves end users through one daemon connection needs to know who did what, to keep users apart, and to retry and resume safely. Today it rebuilds all three outside Borril, which works only as long as its own process lives. Doing it in one bump means one version for clients to gate on, and one store step.

## Done when

- Every test named below passes without `@unittest.expectedFailure` or `#[ignore]`, and every pin of today's behaviour it replaced is gone.
- The gateway has none of the workarounds listed above, and its contract tests still pass.
- `docs/design/protocol.md` records the principal, scope, durable-event and cursor decisions, and the web-apps guide says plainly that an unscoped client connection sees every key.

Target tests: `sdk/python/tests/test_gateway_contract.py` (`test_g03_*`, `test_g04_*`, `test_g05_*`, `test_g06_*`, `test_g07_*`, `test_g08_*`, `test_g09_*`, `test_g10_*`, `test_g12_*`, `test_g13_*`, `test_g14_*`, `test_g15_*`, `test_g16_*`, `test_g17_*`, `test_g18_*`, `test_g01_*`, `test_g02_*`, `test_what_a_client_and_an_observer_may_call`, `test_colon_agent_names_are_refused`) and `crates/borrild/tests/it/protocol_bump.rs`.
