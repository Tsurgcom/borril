# Borril — Embeddable Bidirectional Protocol, Hooks & Host SDK (`v0.2`)

Borril is an embeddable agent core developers drop directly into their codebase — lightweight, durable, and transport-agnostic. Non-Rust hosts speak a single bidirectional length-prefixed JSON-RPC 2.0 protocol with `borrild` over either:

- **`--stdio` child mode (default for embedded SDKs):** One host per child process, `stdout` reserved strictly for wire frames, diagnostics on `stderr`, clean drain on `stdin` EOF, and Linux `PR_SET_PDEATHSIG` parent-death cleanup. Zero socket permissions or multi-tenant routing surface.
- **Private UDS daemon mode (`--socket PATH`).** The daemon supports `$BORRIL_SOCKET`, `$XDG_RUNTIME_DIR/borril.sock`, and `/run/user/$UID/borril.sock`. New parent directories are `0o700`. The bind mask `0o077` removes group and other access without stripping the owner's search bit from directories created concurrently. The daemon sets the socket to `0o600` before listening for clients, checks peer UID via `SO_PEERCRED`, and locks the socket path and SQLite database.

End-user clients **never** connect to `borrild` — your host application is the sole peer.

---

## 1. Transport, Framing & Security Invariants

- **Unix process and socket setup.** The effective UID and parent PID calls take no arguments. On Linux, the daemon installs `PR_SET_PDEATHSIG` with `SIGTERM` and checks the expected parent PID afterward to cover a parent exit before signal registration. The daemon serializes its process-wide `umask` changes while binding listeners and restores the previous mask before handling the bind result. Socket parents must belong to the effective UID or be root-owned sticky directories. Socket permission failures close the listener and remove the newly bound socket.
- **Transports:** Bidirectional `AsyncRead + AsyncWrite` (`borrild --stdio`, Unix Domain Socket `SOCK_STREAM`, or in-memory duplex streams for tests).
- **Wire Framing:** Length-prefixed frames (`[u32 big-endian length][UTF-8 JSON payload]`, max frame size `16 MiB`).
  - Frames are read incrementally (never preallocating `16 MiB` from an untrusted length header) with a body read timeout once the header arrives.
  - Malformed JSON or invalid envelopes return `-32700` (Parse error) / `-32600` (Invalid Request) while keeping the connection open when framing is intact.
  - Oversized outbound responses (`> 16 MiB`) are replaced with `-32003` (`response_too_large`) instead of closing the connection; oversized notifications are truncated with `truncated: true`.
- **Multiplexed Bidirectional JSON-RPC 2.0 Envelopes:**
  - Either side can initiate requests (`id`, `method`, `params`), send replies (`id`, `result` | `error`), or push one-way notifications (`method`, `params`, no `id`).
  - Per-connection request concurrency is bounded by a semaphore (`64` in-flight requests by default; `128` max UDS connections). Clients may opt into strict FIFO execution via `capabilities.ordered_requests: true`.
  - Sequence-ordered writer per connection: control frames (`seq == 0`) jump ahead of backlogged deltas, while sequenced reliable notifications (`turn.completed`, `stream.flush_barrier`, `stream.reset`, `stream.gap`) drain all earlier ephemeral deltas before flushing.
- **Ownership Routing & Anti-Forgery:**
  - Every `host.hello` must complete before mutating or session-scoped methods are accepted (`-32004` otherwise).
  - Connections default to `role: "observer"` in the SDK unless tools, gates, hooks, templates, or providers are registered.
  - A second live `role: "host"` connection is refused (`-32005`) unless it explicitly passes `takeover: true`.
  - Tools, templates, gates, and hooks record their owning `(conn_id, host_id)` and route callbacks strictly to their owner (falling back only to a reconnected connection with the same `host_id`). Disconnecting one host fails only its own callbacks, never another client's.
  - Outbound callback IDs are random UUIDv4s (`cb_<32 hex>`), and `complete_callback` rejects replies from any connection other than the one the callback was sent to.
- **`api_key_env` Allowlist:** Clients referencing `api_key_env` on `registry.register_provider` are restricted to daemon-allowlisted provider key variables (e.g., `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, etc.) and allowlisted/default provider origins (`--allow-api-key-env`, `--allow-api-key-base-url`, `BORRIL_ALLOWED_API_KEY_ENVS`, `BORRIL_ALLOWED_API_KEY_BASE_URLS`).

```text
Host Application (Python / Rust / TS)                    borrild (Rust Microkernel)
─────────────────────────────────────                    ──────────────────────────
  1. host.hello + template.upsert / register_*           ──►
  2. instance.prewarm(instance_id) [optional]            ──►
  3. instance.dispatch(instance_id, port, payload)       ──►  hydrate + step()
                                              ◄──  host.invoke_hook (before_provider_request / ...)
                                              ◄──  stream.delta / stream.reasoning_delta (with event_seq)
                                              ◄──  host.invoke_tool(call_id, model_call_id, tool, args)
  4. tool_result(ok | error | suspend)                   ──►
                                              ◄──  host.invoke_gate(gate_id, port, draft)
  5. gate_result(pass | fail(diagnostics, retryable))    ──►
                                              ◄──  turn.completed | turn.suspended | turn.failed (with event_seq)
```

---

## 2. Host → Borril Methods (Control, Registration & Observability)

### 2.1 Bootstrap & Registration (Idempotent on Reconnect)
All registrations are **code-first and explicit** (zero directory scanning). Cross-references are validated at registration time.

| Method | Parameters | Purpose |
| --- | --- | --- |
| `host.hello` | `{ protocol_version, min_protocol_version?, max_protocol_version?, host_id, role?: "host" \| "observer", observer?: bool, takeover?: bool, capabilities?: { ordered_requests?, opt_out_notifications?, supports_host_cancel? } }` | Negotiate compatible minor protocol version (`0.1`..=`0.2`), exchange server capabilities, and attach a `host` or read-only `observer` connection. Required before mutating calls. |
| `daemon.health` / `daemon.stats` | `{}` | Daemon uptime, reaped orphans, resident instance counts, active hooks, and health diagnostics. |
| `registry.register_provider` | `{ id, kind, base_url?, api_key? \| api_key_env?, max_tokens?, extra_headers?, extra_body?, pricing? }` | Register an LLM provider adapter dynamically (`api_key_env` is constrained by the daemon's env & base-URL allowlist). |
| `registry.register_pricing` | `{ model_pattern, pricing }` | Register/override per-model microdollar cost accounting. |
| `registry.register_skill` | `{ id, version, summary, body_md, sha256? }` | Register an immutable global Skill (pulled lazily via `borril_load_skill` or pinned in Layer 1). |
| `registry.register_tool` | `{ name, description, params_schema, concurrency, trust, deferred?, timeout_ms?, max_wall_ms? }` | Register an ownership-bound stateless host-executed Tool (`read_only_parallel \| exclusive \| resource_keyed`; `trusted \| untrusted_external`). |
| `registry.register_mount` | `{ id, transport, command_or_url, trust }` | Registers mount metadata. Rust embedders can bind executable MCP tools separately. [Local MCP tools](mcp-stdio.md) |
| `registry.register_template` | `{ id, version, persona, model_policy, pinned_skills, available_skills, allowed_tools, allowed_subagents?, max_subagent_depth?, core_profile_schema, seal_policy, budget_policy, auto_recall_vault?, auto_recall_limit?, background_review?, gate_timeout_ms?, ports }` | Register a full `Template` blueprint including typed `Port`s and verifier gates. |
| `template.upsert` | `{ id, model: "provider/model", instructions?, tools?, fallback_model?, reasoning_effort?, port_id?, stream_mode?, output_schema?, max_steps_per_turn?, max_context_tokens?, idle_evict_ms?, version? }` | Convenience RPC creating/updating a template with sane defaults for high-level SDKs (`Agent`). |
| `registry.register_hooks` | `{ hooks, timeout_ms?, hook_timeouts_ms?, on_error?: { [hook]: "deny" \| "allow" } }` | Register per-owner lifecycle hooks with per-hook timeouts and failure policies (`before_tool` defaults to fail-closed `"deny"`). |
| `registry.list` | `{ include? }` | List registered providers, skills, tools, mounts, templates, pricing, and active hooks. |

### 2.2 Instance, Subscribe, Bus, Memory & Diagnostics Control
List/query limits are clamped server-side to `1..=1000` (`artifact.get` raw chunks clamped to `4 B..=4 MiB`).

| Method | Parameters | Purpose |
| --- | --- | --- |
| `instance.prewarm` | `{ instance_id }` | Hydrates Instance (checkpoint-jump) & warms provider session while user types. |
| `instance.dispatch` | `{ instance_id, port_id, payload, attachments?, host_truth?, idempotency_key?, subscribe_deltas? }` | Enqueues message into durable FIFO Mailbox (atomic idempotency); wakes `HIBERNATED` Instance. Deduplicated retries of completed turns replay the terminal event regardless of history length. |
| `instance.subscribe` | `{ instance_id, after_seq?, turn_id?, subscribe_deltas?, until_terminal? }` | Replays durable events strictly after `after_seq` and seamlessly attaches to the live/in-flight stream (allowed for both `host` and `observer`). Returns `subscription_id`, `latest_seq`, `active_turn_id`. |
| `instance.unsubscribe` | `{ subscription_id }` | Cancels an active `instance.subscribe` stream cleanly. |
| `instance.steer` | `{ instance_id, content }` | Soft mid-turn redirect (pre-output cancel or post-batch inject). |
| `instance.cancel` | `{ instance_id, scope?: "turn" \| "tree" }` | Hard user Stop; cancels active tools, gates, AND in-flight lifecycle hooks immediately, preserving partial text (`TurnAborted`). |
| `instance.resume` | `{ instance_id, interaction_id, decision: { kind: "approve" \| "reject" \| "edit", source?, reason?, edited_args? }, subscribe_deltas? }` | Wakes a `SUSPENDED` Instance (0 B RAM) and resumes from exact `ResumePoint`. |
| `instance.fork` | `{ source_instance_id, target_instance_id }` | Clones projected snapshot into a new `Instance`. |
| `instance.events_since` | `{ instance_id, after_seq?, limit? }` | Reconnect replay from monotonic durable outbox (`event_seq`). |
| `instance.inspect` / `instance.list` / `instance.history` | `{ instance_id?, ... }` | Read-only diagnostics, instance enumeration, and `Frame` inspection. |
| `bus.send` | `{ from_instance_id, target_instance_id, port_id, payload }` | In-process Actor Bus delivery to another Instance's durable Mailbox. |
| `vault.insert` / `vault.recall` / `vault.record_citation` | `{ ... }` | Insert, FTS5-search, or boost cited `Vault` episodic memories. |
| `artifact.get` / `artifact.list` | `{ artifact_id \| instance_id, ... }` | Inspect spilled tool output artifacts. |
| `trace.query` / `metrics.summary` | `{ instance_id?, root_turn_id?, ... }` | Query SQLite `traces` and aggregated token/cache/cost metrics. |

### 2.3 Built-In Tools Available Over the Protocol
Templates automatically receive Borril's built-in tools without needing host callback round-trips:
- `borril_tool_search` — discovers and hydrates `deferred: true` tools on demand.
- `borril_load_skill` — loads full markdown bodies of `available_skills`.
- `borril_read_artifact` — reads spilled tool artifacts by ID and byte range.
- `borril_vault_recall` — queries the Instance's SQLite FTS5 `Vault`.
- `spawn_subagent` — spawns supervised `CleanRoom` or `WarmFork` subagents declared in `allowed_subagents`.

---

## 3. Borril → Host Callbacks, Lifecycle Hooks & Events

### 3.1 Host Tool, Gate & Generic Cancellation Callbacks
1. **`host.invoke_tool`** (Request expecting reply)
   - *Params:* `{ call_id, model_call_id?, instance_id, turn_id, root_turn_id, depth, tool_name, args, approved, timeout_ms }`
     - `call_id` is namespaced per instance and turn (`"{instance_id}::{turn_id}::{model_call_id}"`) so non-unique LLM tool IDs (e.g. `call_0`) never collide across concurrent instances.
   - *Reply:* `{ kind: "ok", content, profile_patch? }` | `{ kind: "error", message }` | `{ kind: "suspend", interaction }`
   - *Progress heartbeat (Host → Borril notification):* `host.tool_heartbeat { call_id, progress_text? }` resets liveness timers (verified against the owning `conn_id`).
   - *Cancellation (Borril → Host notifications):* `host.cancel { rpc_id }` and `host.cancel_tool { call_id, rpc_id }` fire immediately on Hard Stop, timeout, or daemon shutdown.

2. **`host.invoke_gate`** (for Ports with `has_verifier_gate: true`)
   - *Params:* `{ gate_id, instance_id, turn_id, port_id, draft_output, attempt }`
   - *Reply:* `{ verdict: "pass", normalized_output? }` | `{ verdict: "fail", diagnostics, retryable: true | false }`
   - *Cancellation / Timeout:* Fires `host.cancel { rpc_id }` so host gate tasks stop promptly. Hosts must never answer `"pass"` for an unregistered gate.

### 3.2 Ownership-Routed, Fail-Closed Lifecycle Hooks (`host.invoke_hook`)
Hooks are scoped per owner connection/`host_id` and route strictly to the owner of the instance's template:

| Hook Point | Default `on_error` | When Fired | Typical Host Use |
| --- | --- | --- | --- |
| **`before_provider_request`** | `allow` | Before dispatching `ProjectedRequest` to a provider | Request auditing, extra body/headers, reasoning overrides. |
| **`before_tool`** | **`deny` (fail-closed)** | After tool batch persistence, before tool execution | Policy gates, argument rewriting (`edit_args`), or forcing human approval (`suspend`). Errors, timeouts, malformed JSON, or owner disconnect deny execution unless `on_error: { before_tool: "allow" }` is configured. |
| **`after_tool`** | `allow` | Immediately after tool returns, before settling slot | Post-processing, custom PII scrubbing, metadata enrichment. |
| **`on_yield`** | `allow` | When a turn yields text without tool calls | Same-turn continuation (`continue`) or final acceptance (`finish`). |
| **`before_compact`** | `allow` | Before append-only compaction summarizes history | Extracting domain facts, custom summaries, or vetoing compaction. |
| **`after_compact`** | `allow` | After `checkpoint_seq` commits | Auditing compaction ratios or syncing external indices. |

Hooks honor `instance.cancel` immediately and emit `host.cancel { rpc_id }` on cancel or timeout.

### 3.3 Outbound Event Stream (Borril → Host Notifications)
Every live notification carries `event_seq` (the monotonic durable outbox watermark, matching `durable_events.event_seq` on committed durable events) and `stream_seq`:

- **Live Ephemeral Deltas** (bounded non-blocking channels; drops emit `stream.gap`):
  - `stream.delta { instance_id, turn_id, stream_gen, text_delta, event_seq, stream_seq }` *(fence-scrubbed)*
  - `stream.reasoning_delta { instance_id, turn_id, stream_gen, reasoning_delta, event_seq, stream_seq }`
  - `stream.flush_barrier { instance_id, turn_id, stream_gen, event_seq, stream_seq }`
  - `stream.reset { instance_id, turn_id, stream_gen, reason, event_seq, stream_seq }` *(in `LiveWithRollback`)*
  - `stream.gap { instance_id, turn_id, kind, skipped, event_seq }` *(explicit gap marker on delta drops or broadcast lag; clients can call `instance.events_since(after_seq=event_seq)`)*
- **Durable Outbox Events** (persisted transactionally with monotonic `event_seq`; replayable via `instance.events_since` / `instance.subscribe`):
  - `turn.started`, `tool.started`, `tool.finished` *(includes `status` and `is_error`)*, `subagent.progress`, `gate.retrying`, `turn.suspended`, `turn.completed`, `turn.gate_failed`, `turn.failed` *(including synthetic `code: "stream_lost", reason: "stream_lost", resume_from_seq` if a live subscription terminates unexpectedly)*.

### 3.4 OpenTelemetry GenAI Semantic Conventions Export
`borril-runtime` includes an explicit, zero-global `TelemetryExporter` configured via standard environment variables or explicit `TelemetryConfig`:
- `OTEL_EXPORTER_OTLP_ENDPOINT` + `OTEL_EXPORTER_OTLP_HEADERS`
- `BORRIL_OTEL_FILE` / `--otel-file PATH` (append-only local OTLP JSONL export)
- `OTEL_SERVICE_NAME` (default `"borril"`)

---

## 4. Host SDK Ergonomics (`borril/sdk/python`)

### 4.1 High-Level `Agent` + `@tool` API (Default `--stdio` Embedded Mode)
Zero third-party dependencies, full PEP 561 typing (`py.typed`), Python >= 3.10. `@tool` derives JSON Schema from type hints (including `Optional`, `Literal`, `list`, `dict`, `Enum`, dataclasses, and Pydantic models if installed) plus docstrings, validates arguments, and feeds handler exceptions back to the model as tool errors. Breaking out of `session.stream(...)` automatically sends `instance.cancel`.

```python
import asyncio
from borril import Agent, TextDelta, ToolCall, TurnCompleted, tool

@tool
async def get_weather(city: str) -> dict:
    """Get current weather for a city."""
    return {"city": city, "temp_c": 21}

async def main() -> None:
    async with Agent(
        model="anthropic/claude-sonnet-5",
        instructions="Be concise.",
        tools=[get_weather],
    ) as agent:
        session = agent.session("user-1")
        async for ev in session.stream("Weather in Paris?"):
            match ev:
                case TextDelta(text=t):
                    print(t, end="")
                case ToolCall(name=n, args=a):
                    print(f"\n[tool {n}({a})]")
                case TurnCompleted(text=txt, usage=u):
                    print(f"\nDone ({u.input_tokens} in / {u.output_tokens} out)")

        reply = await session.run("And Berlin?")
        print(reply.text, reply.usage, reply.cost)

asyncio.run(main())
```

### 4.2 Low-Level `BorrilClient` API (Templates, Ports, Gates, Hooks & UDS Daemon Mode)
For multi-port templates, verifier gates, lifecycle hooks, or connecting to a shared UDS daemon (`BorrilClient.connect_uds(socket_path)`):

```python
from borril import BorrilClient, Template, Port, Concurrency, Trust, StreamMode, GateContext, GateResult, ToolContext

borril = BorrilClient.connect_uds("/run/user/1000/borril.sock", role="host")

@borril.tool(concurrency=Concurrency.READ_ONLY_PARALLEL, trust=Trust.TRUSTED)
async def check_working_sympy(ctx: ToolContext, expression: str, expected: str) -> dict:
    return sympy_verify(expression, expected)

@borril.tool(concurrency=Concurrency.EXCLUSIVE, trust=Trust.TRUSTED)
async def propose_plan_change(ctx: ToolContext, shift_weeks: int, reason: str):
    if not ctx.approved:
        return ctx.suspend(kind="plan_approval", payload={"shift_weeks": shift_weeks, "reason": reason})
    return await apply_plan_change(ctx.instance_id, shift_weeks)

@borril.gate("subject_tutor", "ask")
async def verify_tutor(ctx: GateContext, draft: dict) -> GateResult:
    return GateResult.pass_(draft) if draft.get("ok") else GateResult.fail("missing ok=true")

async def setup() -> None:
    async with borril:
        await borril.register_template(Template(
            id="subject_tutor",
            persona=TUTOR_SYSTEM_PROMPT,
            model_policy=...,
            pinned_skills=["socratic_ladder"],
            allowed_tools=[check_working_sympy, propose_plan_change],
            ports=[
                Port(id="ask", stream_mode=StreamMode.LIVE_TEXT, has_verifier_gate=True, max_gate_retries=2),
            ],
        ))
```

---

## 5. Failure, Reconnect & Backpressure Guarantees

1. **Host Disconnect & Reattach (`instance.subscribe`):** If a host disconnects mid-turn, in-flight callbacks belonging to that connection fail cleanly (`host_disconnected`) without affecting other clients or losing durable `Frame` state. Reconnecting clients call `instance.subscribe { instance_id, after_seq, turn_id? }` (automatically handled by `BorrilClient.connect_uds(..., auto_reconnect=True)`) to replay missed durable events and seamlessly resume live streaming.
2. **Lag & Gap Recovery (No Hanging Turns):** If a slow consumer lags on the live broadcast channel or drops ephemeral deltas, `borrild` emits an explicit `stream.gap { kind, skipped, event_seq }` marker and recovers missed durable/terminal events from SQLite. If a stream terminates unexpectedly before a terminal event, `borrild` emits a synthetic `turn.failed { code: "stream_lost", reason: "stream_lost", resume_from_seq }`.
3. **Daemon Restart (`SIGTERM`) & Child Cleanup:** `borrild` drains resident actors cleanly (`DaemonHandoff`), sends `host.cancel` / `host.cancel_tool` to open peers, and runs `PRAGMA wal_checkpoint(TRUNCATE)`. In `--stdio` mode, `borrild` also exits automatically on stdin EOF or parent death (`PR_SET_PDEATHSIG`).
4. **Idempotent Dispatch & Terminal Replay:** Passing `idempotency_key` on `instance.dispatch` prevents duplicate enqueues atomically; if the deduplicated turn already finished (regardless of how many events exist in history), `borrild` replays its committed terminal event immediately with its exact `event_seq`.
