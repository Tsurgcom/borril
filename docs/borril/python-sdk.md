# Python SDK reference

The SDK connects to a managed `borrild --stdio` process or a shared Unix socket. See [the wire protocol](protocol.md) for daemon behavior.

## Agent

### `TurnStream`

Async iterator and context manager over typed `AgentEvent` values for a single turn.

Use `async with session.stream(...)` when stopping iteration early. Exiting the context sends `instance.cancel` if the turn is still running.

### `TurnStream.steer`

Soft mid-turn redirect for this running turn.

### `TurnStream.cancel`

Cancels the in-flight turn on `borrild` (idempotent).

### `TurnStream.aclose`

Unsubscribes locally and cancels the turn remotely if still in flight.

### `Session`

Durable, resumable agent session identified by `(template_id, key)`.

### `Session.stream`

Streams typed `AgentEvent` values for a turn.

### `Session.run`

Executes a turn to completion and returns a typed `TurnReply`.

### `Session.resume_stream`

Resumes a suspended turn and yields typed `AgentEvent` values.

### `Session.resume`

Resumes a suspended turn to completion and returns `TurnReply`.

### `Agent`

High-level ergonomic Borril agent backed by `borrild --stdio` (default) or local UDS.

See the [runnable Python examples](../../borril/sdk/python/examples/README.md) for streaming, typed tools, and multi-turn sessions.

### `Agent.session`

Returns a durable, resumable [`Session`] handle for `key`.

### `Session.print` and `Agent.print`

Runs a turn and streams it to the terminal, then returns the `TurnReply`.

```python
await session.print("Paris or Tokyo for a picnic?")
```

Reasoning is shown dimmed, tool calls as `→ name(args)` with their results as `← result`, and the answer text as it streams. Pass `reasoning=False` or `tools=False` to hide those, `usage=True` to add a token and cost line, and `out=` to write somewhere other than `sys.stdout`. Colour is used only when the output is a TTY. Set `NO_COLOR` to turn it off, or `FORCE_COLOR` to keep it on. Like `run`, it raises `BorrilTurnError` on failure and `BorrilSuspendedError` on suspension.

### `Agent.ask`

Runs a turn synchronously and returns the answer text, for scripts and notebooks that do not want `asyncio`:

```python
print(agent.ask("Paris or Tokyo for a picnic?"))
agent.ask("What should I wear there?", stream=True)
```

The first call starts the agent. Later calls reuse it, and calls with the same `session=` (default `"default"`) share history. `stream=True` prints the turn the way `print()` does. The agent runs on a private event loop that `ask()` and `repl()` share. It closes at interpreter exit, or earlier when you use the agent as a sync context manager (`with Agent(...) as agent:`). Calling `ask()` from async code raises `RuntimeError`; use `await agent.run(...)` there. The sync API is not thread-safe.

### `Session.switch_model`

`await session.switch_model("provider/model")` returns a new `Session` that uses another model and carries this session's history. It registers a template for that model (`<template>--<model>`) and forks the conversation into it under the key `<key>-<4 hex>`, or `key=` if you pass one. A session that has not run a turn yet switches without history. The fork is needed because a running session keeps the template it was loaded with, so changing the agent's template does not reach a session that is already resident.

### `Agent.repl`

Opens an interactive REPL for trying the agent out. It is one line:

```python
agent.repl()
```

`repl()` runs on the same private event loop as `ask()`. If the agent is not running yet, `repl()` starts it and stops it on exit. Inside async code, use `await agent.arepl()`, which starts the agent only if it is not already running. Each REPL begins with a fresh session key unless you pass `session=`.

In the REPL:

- Ctrl-C interrupts a running turn and cancels it in `borrild`. At the prompt, Ctrl-C or Ctrl-D exits.
- When a turn suspends (an `approval=True` tool, a `tainted_tool_approval`, or a tool that returns `ctx.suspend(...)`), the REPL shows the request and asks `approve? [y]es / [n]o / [e]dit args`. A rejection can carry a reason, which reaches the model as the tool error. An edit takes new arguments as JSON.
- A line that ends with `\` continues on the next line.
- Commands: `/new` (fresh session), `/session [key]`, `/model [provider/model]` (show the model, or switch with `switch_model` and keep the history), `/history [n]` (the conversation so far, or its last `n` entries), `/reasoning`, `/tools`, `/usage` (tokens and cost so far), `/help` and `/exit`. `/new` and `/session` keep the current model.

### `python -m borril repl`

Opens the same REPL for a module-level `Agent` in a file, without changing the file:

```sh
python -m borril repl examples/00_minimal_agent.py
python -m borril repl app.py:support_agent --session demo
```

The file runs with `__name__` set to `"__borril_repl__"`, so its `if __name__ == "__main__":` block does not run. If the file defines more than one `Agent`, name one after a colon. `--no-reasoning`, `--no-tools` and `--no-usage` hide those parts of the output.

### `Repl` and `TerminalPrinter`

The building blocks behind `repl()` and `print()`. `TerminalPrinter(out).handle(event)` renders any `AgentEvent`, so a custom stream loop can print the default way and handle a few events itself. `Repl(agent, input_fn=..., out=...)` takes its input function and output stream as arguments, which makes it testable without a terminal.

## Client

### `ToolGroup`

Namespaced sub-tool group (`calendar = borril.tool_group('calendar')`).

Sub-tools registered with `@calendar.tool()` automatically get namespaced as
`calendar_<fn_name>` (valid across every LLM provider) and can be passed as a group
directly to `Template(..., allowed_tools=[calendar])`.

### `BorrilClient`

Async Python host SDK for `borrild` over `--stdio` (embedded default) or local UDS.

Role defaults safely to `"observer"` unless the client registers tools, gates, hooks,
providers, skills, or templates (or passes `role="host"` explicitly), preventing accidental
callback hijacking in shared UDS daemon mode.

### `BorrilClient.local`

Zero-boilerplate embedded mode: spawns `borrild --stdio` as a child process by default.

The child's lifetime is tied to this process (stdin EOF + Linux `PR_SET_PDEATHSIG`),
with zero socket files and background stderr draining. Pass `socket=...` explicitly
to spawn a managed UDS daemon instead.

### `BorrilClient.connect_uds`

Connects to an existing shared `borrild` Unix Domain Socket daemon (with auto-reconnect).

### `BorrilClient.tool_group`

Creates a namespaced sub-tool group (`calendar = borril.tool_group('calendar')`).

### `BorrilClient.add_tool`

Registers a standalone `@tool` descriptor (or plain callable) on this client.

### `BorrilClient.tool`

Decorator registering a stateless async (or sync, offloaded to threadpool) host tool handler.

### `BorrilClient.gate`

Decorator registering a template-scoped Port VerifierGate callback.

### `BorrilClient.hook`

Decorator registering a lifecycle hook callback (`before_provider_request`,
`before_tool`, `after_tool`, `on_yield`, `before_compact`, `after_compact`).

`timeout_ms` applies strictly to `hook_name` (never clobbering other hooks).
`on_error` may be `"deny"` or `"allow"` (daemon defaults `before_tool` to `"deny"`).

### `BorrilClient.connect`

Connects to `borrild` (spawning `--stdio` if created via `BorrilClient.local()`),
sends `host.hello`, and syncs declared registries.

### `BorrilClient.close`

Cleanly drains active tool/gate/hook tasks, closes transport, and reaps managed child.

### `BorrilClient.upsert_template`

Convenience RPC (`template.upsert`) creating/updating a template from `(model, instructions, tools)`.

### `BorrilClient.register_hooks`

Registers (or clears, if `hooks=[]`) active lifecycle hooks with `borrild`.

### `BorrilClient.subscribe_stream`

Replays durable events after `after_seq` and yields live events for `instance_id`.

### `BorrilClient.dispatch_stream`

Dispatches a Turn and yields live `BorrilEvent`s until completion, suspension, or failure.

### `BorrilClient.wait_turn`

Polls durable `events_since` until `turn_id` commits a terminal event (fallback for lost streams).

### `BorrilClient.resume_stream`

Resumes a `SUSPENDED` Instance (or proxied Subagent) and yields events for that turn.

## Events

### `Usage`

Normalized token usage reported on turn completion or failure.

### `Cost`

Cost breakdown computed by `borrild`'s pricing registry.

### `TextDelta`

Live assistant text token delta (`stream.delta`).

### `ReasoningDelta`

Live model reasoning/thinking delta (`stream.reasoning_delta`).

### `ToolCall`

Model initiated a tool execution (`tool.started`).

### `ToolResult`

Dual-purpose tool result:

1. Typed event yielded on `tool.finished` (`case ToolResult(name=n, is_error=err): ...`).
2. Return wrapper from a `@tool` handler when attaching a `CoreProfile` `profile_patch`
   (`return ToolResult(content=..., profile_patch=...)`).

### `Retrying`

Turn or verifier-gate retry event (`gate.retrying` / `turn.retrying`).

### `Suspended`

Turn suspended to 0 B RAM awaiting host/human approval (`turn.suspended`).

### `TurnCompleted`

Terminal turn completion event (`turn.completed`).

### `TurnFailed`

Terminal turn failure event (`turn.failed` or `turn.gate_failed`).

### `Gap`

Explicit gap marker emitted when deltas drop or broadcast lags (`stream.gap`).

### `RawEvent`

Fallback event dataclass for unknown or low-level wire notifications.

### `TurnReply`

Final result returned by `await session.run(...)`.

### `parse_wire_event`

Converts a wire notification into a `match`-friendly typed event dataclass.

## Tools

### `ToolArgumentError`

Raised when LLM-supplied tool arguments fail schema validation.

### `python_type_to_json_schema`

Derives a JSON Schema snippet from a Python type annotation (stdlib + optional Pydantic).

### `infer_tool_params_schema`

Derives an object JSON Schema from `fn`'s signature, type annotations, and docstring.

### `Tool`

Standalone tool descriptor produced by `@tool`, usable with both `Agent` and `BorrilClient`.

### `Tool.validate_and_coerce`

Validates and coerces LLM-supplied `args` dict against type hints & signature.

### `tool`

Top-level decorator turning any async or sync Python function into a Borril [`Tool`].

Pass `approval=True` to ask before every call. The SDK suspends the turn with `kind="tool_approval"` and a payload of `{"tool": name, "args": args}`, and runs the tool only after a `ResumeDecision.approve()` or `ResumeDecision.edit(...)`. `agent.repl()` asks for the decision in the terminal. In your own code, catch `BorrilSuspendedError` from `run()` or the `Suspended` event from `stream()`, then call `session.resume(...)`.

Derives JSON Schema automatically from type annotations (including `Optional`, `Literal`,
`list`, `dict`, `Enum`, dataclasses, and Pydantic models if installed) plus docstrings,
and validates arguments before invoking the function.

## Types

### `BorrilTurnError`

Raised by `session.run()` when a turn terminates with `TurnFailed`.

### `BorrilSuspendedError`

Raised by `session.run()` when a turn suspends awaiting human/host approval.

### `ContentPart`

First-class multimodal attachment (image, PDF/document, or text).

### `SuspendResult`

Returned by a `@borril.tool` handler to suspend an Instance to 0 B RAM awaiting approval.

### `ToolContext`

Explicit immutable execution context passed into every `@tool` / `@borril.tool` callback.

### `ToolContext.heartbeat`

Resets borrild's progress-based liveness timer for long-running tools.

### `ToolContext.suspend`

Signals Borril to suspend this Instance to 0 B RAM awaiting host/human Resume.

### `BorrilEvent`

Normalized live or durable event yielded by `dispatch_stream()` / `resume_stream()`.

## Wire

### `read_frame`

Reads one `[u32 BE len][UTF-8 JSON]` frame; returns `None` on clean EOF.
