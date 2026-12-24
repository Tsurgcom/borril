# Borril Python SDK

The `borril` package (Python 3.10+, standard library only) defines agents and tools in your process and talks to `borrild`. By default each started `Agent` launches a private `borrild` over stdio; with `socket=` it connects to a daemon you run.

Later examples reuse `look_up_order` and `refund_order` from the Tools section.

Contents: install · tools · agent and sessions · streaming · approvals and resume · host truth · schedules and replies · skills, plugins, commands · shared daemon · testing · API map.

## Install

```sh
uv add borril                  # brings borrild and the borril CLI
export OPENAI_API_KEY=sk-...   # the SDK and borrild read the environment
```

The `borril` CLI (`borril run app.py`, `borril repl app.py`) ignores key variables; store keys for it with `borril connect openai`. See [cli.md](cli.md).

The SDK picks `borrild` in this order: `Agent(borrild_bin=...)`, `BORRILD_BIN`, the daemon bundled in the package (`borril/_bin/borrild`), `borrild` on `PATH`, then `target/{release,debug}/borrild` inside a Borril checkout. The bundled daemon wins over `PATH`, so an old `~/.local/bin/borrild` cannot affect a project; a separately installed `borril` offers its sibling `borrild` only as a fallback below the bundled one (only a user-set `BORRILD_BIN` outranks it). Packages exist for Linux x86-64 and ARM64 (glibc); elsewhere `uv add borril` finds no distribution. A source or release-download install without a bundled daemon and none on `PATH` raises ``FileNotFoundError: this borril package has no bundled `borrild` ...`` naming the installer command. Protocol mismatches with a `BORRILD_BIN` or `socket=` daemon raise `BorrilRpcError` saying which side is too old and the command that fixes it (`uv add --upgrade borril` when the SDK is behind).

Runnable starting points: https://github.com/Tsurgcom/borril/tree/master/sdk/python/examples (minimal agent, release notes, personal assistant, coding agent, custom plugin, shared daemon, gateway).

## Tools

```python
from typing import Annotated, Literal

from borril import Concurrency, Permission, ToolArgumentError, ToolContext, ToolResult, Trust, tool

ORDERS = {"A-1042": {"owner": "user-42", "status": "shipped", "eta": "Thursday"}}


@tool
def look_up_order(
    ctx: ToolContext,
    order_id: Annotated[str, 'Order number, such as "A-1042".'],
) -> dict:
    """Look up the status of one of the customer's orders."""
    order = ORDERS.get(order_id.upper())
    if order is None or order["owner"] != ctx.session_key:
        raise ToolArgumentError(f"no order {order_id!r} for this customer")
    return {"order_id": order_id.upper(), "status": order["status"], "eta": order["eta"]}


@tool(permission=Permission.ASK, concurrency=Concurrency.EXCLUSIVE)
def refund_order(order_id: str, amount_eur: float) -> str:
    """Refund part or all of an order to the customer's card.

    Args:
        order_id: Order number, such as "A-1042".
        amount_eur: Amount to refund, in euros.
    """
    return f"Refunded {amount_eur:.2f} EUR on {order_id}."


@tool(timeout_ms=120_000)
async def export_history(ctx: ToolContext, year: int, fmt: Literal["csv", "pdf"] = "csv") -> ToolResult:
    """Export the customer's orders for one year."""
    for month in range(1, 13):
        await ctx.heartbeat(f"exported month {month} of 12")   # resets the timeout, shows progress
    url = f"https://shop.example/exports/{ctx.session_key}-{year}.{fmt}"
    return ToolResult(content=url, details={"type": "file", "path": url})  # details never reach the model


@tool(trust=Trust.UNTRUSTED_EXTERNAL)
def read_review(url: str) -> str:
    """Fetch a product review page."""
    return "..."
```

- Name = function name (`name=` overrides). Description = docstring up to its first section. Parameter descriptions come from `Annotated[T, "..."]`, else the Google-style `Args:` section.
- Supported annotations: `str`, `int`, `float`, `bool`, `list[T]`, `tuple`, `set`, `dict[str, T]`, `Optional`, unions, `Literal`, `Enum`, dataclasses, Pydantic models. Parameters without defaults are required; a required `Optional[T]` lets the model pass `null`. `params_schema=` supplies your own schema; `tool.params_schema` shows the generated one.
- `ctx`/`context` must be the first parameter. `ToolContext` has `session_key`, `call_id`, `turn_id`, `depth`, `approved`, `heartbeat()` and `receipt(value)`. Await `ctx.receipt(...)` right after an effect that must not repeat (a payment, an email). It is durable when it returns, and if the call is then cut off by a crash, timeout, lost connection or cancel, the model gets the receipt as the result instead of `RecoveryRequired` or an error.
- Sync tools run in a worker thread; async tools on the event loop. Return any JSON-serializable value, a dataclass, Pydantic model, enum or date, or `ToolResult(content=..., details=...)`.
- Options: `concurrency` (`READ_ONLY_PARALLEL` default, `EXCLUSIVE`, `Concurrency.resource_keyed("orders")`; the last two are mutating), `permission` (`ASK_IF_MUTATING` default, `ALLOW`, `ASK`), `timeout_ms` (60 000, measured from the last heartbeat), `recovery` (what a restart does with a call whose result was never stored: `Recovery.MANUAL` default ends the turn with `RecoveryRequired`, `RERUN` reruns it with the same `call_id`, `REPORT` tells the model it may have run), `trust` (`TRUSTED`, `UNTRUSTED_EXTERNAL`: output is wrapped so the model treats it as data), `deferred=True` (found through `search_tools`).
- Python tools cannot declare rule subjects, `sends_data` or `runs_in_plan_mode`; in plan mode their mutating calls are refused.
- Plain functions in `tools=[...]` are wrapped with `tool` automatically.

## Agent and sessions

```python
import asyncio

from borril import Agent, BorrilSuspendedError, BorrilTurnError

agent = Agent(
    name="support",                       # required with db/socket/client; never rename; [A-Za-z0-9_-] only
    model="openai/gpt-6.3-astra",
    db="support.db",                      # default ":memory:"
    instructions="You are the support assistant of a small online shop.",
    tools=[look_up_order, refund_order],
)


async def main() -> None:
    async with agent:                     # starts borrild, registers tools; once per process
        session = agent.session("user-42")
        try:
            reply = await session.run("Where is order A-1042?")
        except BorrilSuspendedError as err:
            print("waiting for a person:", err.prompt)
            return
        except BorrilTurnError as err:
            print("failed:", err.code, err.detail)
            return
        print(reply.text, reply.cost.total_usd, reply.usage, reply.budget_exhausted)


asyncio.run(main())
```

- `run`/`stream` also take `host_truth=`, `attachments=[...]` (images or PDFs as `ContentPart`s) and `idempotency_key=` (deduplicates a retried request for the same turn).
- Shortcuts: `await agent.run(text, session="user-42")`, `agent.stream(text, session=...)`. Synchronous scripts: `agent.ask(text, session="user-42", stream=True)` returns the text and starts the agent if needed, and calls from several threads run one at a time; `agent.repl()` opens a chat in the terminal.
- `TurnReply`: `text`, `output`, `usage`, `cost`, `turn_id`, `instance_id`, `budget_exhausted` (the turn hit its spend, step or time limit without an answer and ended with Borril's closing message).
- Useful `Agent` options: `fallback_model`, `utility_model`, `switchable_models`, `judge_model`, `reasoning_effort=ReasoningEffort.MEDIUM`, `permission_mode=PermissionMode.ASK`, `max_steps_per_turn`, `max_turn_spend_usd` (dollars; `None` = profile default, `UNLIMITED` = no cap), `max_context_tokens` (400,000: the most context used, even on a larger model), `compact_at_tokens` (128,000: the size at which the history is compacted; `None` = only when the window is almost full), `output_schema` (not validated by Borril), `purpose`, `surface`, `ask_user=True`, `propose_plan=True`, `notebook=True` (or `NotebookConfig(route_uploads_over_bytes=..., expand_macros=True, send_file=True)`), `profile=Profile.PRODUCTION`, `otel_file`.
- Session methods: `run`, `stream`, `resume`, `answer`, `approve_plan`, `approve_always`, `approve_for_session`, `steer`, `cancel`, `undo`, `redo`, `edit`, `history`, `inspect`, `schedule`, `schedules`, `cancel_schedule`, `set_permission_mode`, `add_permission_rule`, `permission_rules`, `switch_model`, `set_reasoning_effort`, `compact`, `fork`, `notebook_get`, `notebook_put` (supports `expected_rev` CAS), `notebook_delete`, `notebook_list`, `notebook_pinned`, `notebook_usage`, `get_artifact`, `delete`, `export`, `client_token`, `client_tokens`, `revoke_client_tokens` (tokens limited to one session; no `borrild` interface accepts one yet, so don't build a browser client on them). Streaming variants: `resume_stream`, `submit_stream`, `edit_stream`. `send_file` delivers text (`encoding="utf-8"`) or binary (`encoding="base64"`) files as `FileSent` events fetched via `session.get_artifact`; `Proactive(heartbeat_doc="heartbeat.md")` skips empty heartbeats at zero cost.
- Connection options on `Agent`: `rpc_timeout` (30 s), `reconnect_timeout` (30 s), `stream_idle_timeout` (120 s). A daemon that goes away for longer raises `BorrilConnectionLost`. So does a private daemon (no `socket=`) that was killed, until `await agent.start()` is called once more.
- Subagents: `Agent(subagents=[researcher])`, with other `Agent`s or their template ids, lets the model delegate to them; `session.subagents()`, `resume_subagent`, `answer_subagent` and `stop_subagent` manage them. A lead with `notebook=True` can pass `output_path` to `spawn_subagent` to save a long reply to its notebook and get back only `path`, `rev`, `bytes` and `preview`. Guide: https://borril.com/docs/guides/subagents.
- Several agents in one process: start the first, pass `client=first.client` to the others. Tools on one client are keyed by name: `start()` raises `ValueError` when another agent there already has a different tool with the same name, so name such tools apart. The same goes for two different tools or skills within one agent, its plugins included. Agents can share a plugin directory.
- Per-user spend: `await agent.daily_spend(key)`, `await agent.set_daily_spend_cap(key, 25.0)`; over the cap, turns raise `BorrilDailyLimitError`. Erasure: `await agent.delete_user(key)`.

## Streaming

```python
from borril import Suspended, TextDelta, ToolCall, ToolResult, TurnCompleted, TurnFailed


async def chat(session, text: str) -> None:
    async with session.stream(text) as stream:      # the turn starts here
        async for event in stream:
            if isinstance(event, TextDelta):
                print(event.text, end="", flush=True)
            elif isinstance(event, ToolCall):
                print(f"\n-> {event.name}({event.args})")
            elif isinstance(event, ToolResult):
                print(f"<- {event.name} {'failed' if event.is_error else 'ok'}")
            elif isinstance(event, Suspended):
                print(f"\nwaiting: {event.prompt} ({event.interaction_id})")
            elif isinstance(event, TurnCompleted):
                print(f"\n[{event.usage.output_tokens} tokens out, ${event.cost.total_usd:.4f}]")
            elif isinstance(event, TurnFailed):
                print(f"\nfailed: {event.code}: {event.detail}")
```

- The stream ends after `TurnCompleted`, `TurnFailed` or `Suspended`. Unknown events arrive as `RawEvent`; ignore them.
- Replace streamed text with `TurnCompleted.text` at the end: a retried model call restarts text (`Retrying` event, `TextDelta.stream_gen` increases).
- Closing the stream (client disconnect) cancels the turn. For turns that must finish unread, use `agent.client.dispatch_stream(session.instance_id, "chat", text)` (closing it only stops reading) or `agent.client.dispatch(...)`.
- To follow a session whatever started its turns: `agent.client.subscribe_stream(session.instance_id, after_seq=cursor, snapshot=True)`. Each `instance.subscribed` event, the first one and one after every automatic reconnect, holds the running turn's text so far in `data["active_turn"]`: replace the text shown with it.
- `await stream.steer(text)` adds a message to the running turn; `await stream.cancel()` cancels it. `TerminalPrinter().handle(event)` renders a stream in a terminal.

## Approvals and resume

```python
from borril import BorrilSuspendedError, DialogAnswer, ResumeDecision


async def refund_flow(agent) -> None:
    session = agent.session("user-7")
    try:
        reply = await session.run("My mug arrived broken, order A-1042. Refund it.")
    except BorrilSuspendedError as err:
        # err.kind == "tool_approval"; store err.interaction_id with the conversation
        print(err.prompt, err.payload["args"])     # Approve tool 'refund_order'? {...}
        if input("Approve? [y/n] ") == "y":
            reply = await session.resume(err.interaction_id, ResumeDecision.approve())
        else:
            reply = await session.resume(err.interaction_id, ResumeDecision.reject("Declined."))
    print(reply.text)


async def resume_later(agent) -> None:
    """After a restart, or from another request: find what the session waits on."""
    session = agent.session("user-7")
    state = (await session.inspect()).instance
    if state is not None and state.lifecycle == "suspended" and state.suspended_interaction:
        waiting = state.suspended_interaction
        print(waiting["kind"], waiting["prompt"], waiting["payload"])
        reply = await session.resume(waiting["interaction_id"], ResumeDecision.approve())
        print(reply.text)
```

- `ResumeDecision.edit({...})` approves with changed arguments; `ResumeDecision.answer([...])` and `ResumeDecision.approve_plan(mode)` answer dialogs and plans through `resume`.
- "Always allow": `rule = await session.suggest_rule(err.suspended)`, then, when it is not `None`, `await session.approve_always(err.interaction_id, rule)` approves and adds the rule (scope `RuleScope.CONVERSATION` by default).
- "Allow for this session" without a rule: `await session.approve_for_session(err.interaction_id)` grants the pending call's tool. The grant is in daemon memory only; a restart or a changed tool definition asks again. Needs protocol 0.17, else `BorrilProtocolError` (same for `utility_model`).
- Dialog form: `err.suspended.dialog` has `title` and `questions` (options `approve`, `always`, `reject`); answer with `session.answer(id, [DialogAnswer(question_id="decision", selected=("reject",), text="reason")])`.
- `Agent(ask_user=True)`: the model asks multiple-choice questions; kind `"ask_user"`; answer with `DialogAnswer.choose(q.id, option_id)`. An answer never approves a tool call.
- `Agent(propose_plan=True, permission_mode=PermissionMode.PLAN)`: kind `"plan_approval"`, plan in `payload["plan"]`; `await session.approve_plan(id, mode=PermissionMode.ASK)`.
- Mode/permission matrix: `allow` always runs; read-only tools always run; mutating `ask_if_mutating` goes to the judge in `auto`, a person in `ask`, runs in `allow_all`; `ask` tools go to a person in every mode except `allow_all`.
- While a turn is suspended, new messages queue behind it. The first valid answer wins.

## Host truth

Facts your app owns go with the turn; the model treats them as true and cannot change them. Borril sends only what changed since the last turn.

```python
reply = await agent.session("user-42").run(
    "Can I still change my delivery address?",
    host_truth={"plan": "standard", "open_orders": ["A-1042"]},
)
```

## Schedules and unsolicited replies

`TimeSettings.timestamps` defaults to `True`. Stamps show local time and update the date or zone when it changes. `idle` measures the gap since the previous finished reply, not the previous input. Gaps under a minute are omitted.

```python
import asyncio
from datetime import datetime, timedelta

from borril import Agent, Proactive, Reply, TimeSettings

assistant = Agent(
    name="assistant",
    model="openai/gpt-6.3-astra",
    db="assistant.db",
    instructions="You are the user's personal assistant. Be brief.",
    time=TimeSettings(
        scheduling=True,              # the agent may schedule its own wake-ups
        timezone="Europe/Berlin",
        proactive=Proactive(
            every=timedelta(hours=2),
            instructions="Act if one of the user's tasks is due within two hours.",
            active_hours=("08:00", "21:00"),
        ),
    ),
)


@assistant.on_reply
async def deliver(reply: Reply) -> None:
    """Replies to turns nobody is waiting on: schedules, proactive wakes."""
    if reply.outcome == "completed" and reply.text:
        print(f"[{reply.source} for {reply.key}] {reply.text}")   # push to the user here
    elif reply.outcome == "suspended":
        print("needs approval:", reply.key, reply.interaction)


async def main() -> None:
    async with assistant:
        session = assistant.session("user-42")
        await session.schedule("Ask whether order A-1042 arrived.", delay=timedelta(days=2))
        await session.schedule("Send the weekly summary.", every=timedelta(days=7))
        await session.schedule("Wish a happy new year.", at=datetime(2027, 1, 1, 9, 0))
        print(await session.schedules())
        await asyncio.Event().wait()          # keep the host alive so schedules fire


asyncio.run(main())
```

Schedules are durable and wake hibernated sessions, but they fire only while a daemon serves the database. A short-lived script that exits stops them; run the daemon as a service (see operations.md). A one-off schedule that comes due while the user is over the daily spend cap waits (rechecked at least hourly) and fires once the cap allows; a repeating one skips that firing.

## Skills, plugins, commands

```python
from borril import Agent, Command, Plugin, Skill

orders = Plugin(
    "orders",
    tools=[look_up_order],
    instructions="Look orders up before you answer questions about them.",
    description="Reads the shop's orders.",
)
tone = Skill(
    name="tone-of-voice",
    description="How the shop talks to customers. Load it before writing to a customer.",
    instructions="Write in plain English. Use the customer's first name once.",
)

agent = Agent(
    name="support",
    model="openai/gpt-6.3-astra",
    skills=["./skills", tone],     # a folder of <skill>/SKILL.md folders, or Skill objects
    plugins=[orders],              # also: Plugin.from_path("./plugins/orders"), "./x.wasm", McpServer(...)
    commands=[Command.prompt("brief", "Answer in one sentence.")],
    db="support.db",
)
```

- A skill folder holds `SKILL.md` with `name` and `description` frontmatter; the model loads it on demand. `pinned_skills=` puts skills in the prompt always.
- `Plugin.from_path(dir)` imports `dir/plugin.py` (module-level tools), `INSTRUCTIONS.md` and `skills/`. It runs as ordinary Python: load only trusted plugins.
- `McpServer("github", url=..., headers=..., tools={"search_issues": "read", "create_issue": "ask"})` adds MCP tools.
- `await session.submit("/brief Can I return A-1042?")` runs slash commands from a typed line.
- Hooks: `@agent.client.hook("before_tool")` returning `{"action": "allow"}`, `{"action": "deny", "reason": ...}`, `{"action": "edit_args", "args": ...}` or `{"action": "suspend", ...}`; `timeout_ms=` and `on_error=` (`before_tool` denies on error and when the handler returns nothing, by default). Register them before the agent starts; they also apply under `borril run` and `borril repl`. The other hooks are `before_provider_request`, `after_tool`, `on_yield`, `before_compact` and `after_compact`.

## Connect to a shared daemon

In production run one `borrild` as a service and point the app at its socket. `db`, `sandbox` and `profile` then belong to the daemon's command line (`db`, `borrild_bin`, `otel_file`, `sandbox`, `profile`, `daemon_args` or `coding_secret_paths` together with `socket=` or `client=` raise `ValueError`), and API keys must be in the daemon's environment.

```python
import os

from borril import Agent, BorrilClient

agent = Agent(
    name="support",
    model="openai/gpt-6.3-astra",
    tools=[look_up_order],
    socket=os.environ.get("BORRIL_SOCKET", "/run/borril/borril.sock"),
)


async def worker() -> None:
    """A second process that sends messages but registers no tools."""
    async with BorrilClient.connect_uds("/run/borril/borril.sock", role="client") as client:
        async for event in client.dispatch_stream("support:user-42", "chat", "Any news on A-1042?"):
            if event.text_delta:
                print(event.text_delta, end="")
```

- The instance ID is `"<name>:<session key>"`. Port `"chat"` is the Python default.
- Only one host connection per daemon unless hosts join a pool; another host fails with RPC `-32005`. Use `role="client"` (send, answer) or `role="observer"` (read, watch). With `gunicorn -w N`, either give every worker the same `Agent(..., socket=... or address=..., pool="web")` (calls go to the member with the fewest in flight; a member with different tools, agents or hooks is refused with `-32005` naming the difference; a rolling deploy passes `client=BorrilClient.connect_uds(..., pool="web", takeover=True)`), or run one tool-host process with the `Agent` and let every worker open one `role="client"` connection. `daemon_stats()["host_pools"]` lists members and their registration digests.
- Across containers or machines, the daemon runs with `--listen 0.0.0.0:7443 --tls-cert … --tls-key … --auth-token-file …`; the app passes `Agent(..., address="borrild:7443", auth_token=..., tls_ca_file=...)` or uses `BorrilClient.connect_tcp("borrild:7443", role="client", tls_ca_file=...)`. The token defaults to `BORRIL_AUTH_TOKEN`; a wrong one fails the handshake with `-32004`. `tcp://HOST:PORT` is plaintext, loopback only.
- The socket and the daemon must belong to the app's own Unix user, or to the one named with `trusted_daemon_uid=`; the SDK refuses others.
- `BorrilClient.connect_uds(...)` returns an unconnected client: use `async with` or `await client.connect()`.
- `attach("support.db", read_only=True)` joins an app that owns a SQLite file (same user, same machine); `observer.watch("support:user-42")` follows its events.

## Testing

```python
import unittest

from borril import Agent, BorrilSuspendedError, ProviderSpec, ResumeDecision, ToolCall, TurnCompleted, tool

refunds: list[str] = []


@tool
async def order_status(order_id: str) -> dict:
    """Look up the shipping status of an order."""
    return {"order_id": order_id, "status": "shipped"}


@tool(permission="ask")
async def refund_order(order_id: str) -> str:
    """Refund an order in full."""
    refunds.append(order_id)
    return f"Refunded {order_id}."


def support_agent(model: ProviderSpec) -> Agent:
    return Agent(
        model="openai/gpt-6.3-astra",
        tools=[order_status, refund_order],
        provider=model,
    )


class SupportTest(unittest.IsolatedAsyncioTestCase):
    async def test_looks_up_before_answering(self):
        model = ProviderSpec.scripted(
            "openai",
            [[("order_status", {"order_id": "A-1042"})], "Order A-1042 has shipped."],
        )
        async with support_agent(model) as agent:
            events = [e async for e in agent.stream("Where is A-1042?", session="user-42")]
        calls = [e for e in events if isinstance(e, ToolCall)]
        self.assertEqual([(c.name, c.args) for c in calls], [("order_status", {"order_id": "A-1042"})])
        self.assertIsInstance(events[-1], TurnCompleted)

    async def test_refund_waits_for_approval(self):
        model = ProviderSpec.scripted(
            "openai",
            [[("refund_order", {"order_id": "A-1042"})], "Your refund is on its way."],
        )
        async with support_agent(model) as agent:
            session = agent.session("user-42")
            with self.assertRaises(BorrilSuspendedError) as caught:
                await session.run("Please refund A-1042.")
            self.assertEqual(caught.exception.kind, "tool_approval")
            self.assertEqual(refunds, [])
            await session.resume(caught.exception.interaction_id, ResumeDecision.approve())
        self.assertEqual(refunds, ["A-1042"])


if __name__ == "__main__":
    unittest.main()
```

- Each script entry is one model call: `"text"` answers, `[("tool", {...}), ...]` calls tools in parallel. A tool call needs two entries (the call, then the answer). When the script runs out the model answers with nothing.
- Use the agent's real provider id (`"openai"` for `openai/gpt-6.3-astra`). Keep the production agent definition and inject `provider=` (or `providers=[...]` with `socket=`).
- Tests need only the installed package (it bundles `borrild`) and no network. Persistence test: use a temp `db`, a `name`, close the agent, open a second `Agent` on the same file, check `await session.history()` or resume a stored suspension. Crash test: end the first agent's script with `ProviderSpec.CRASH` (kills the daemon at that model call; the run raises `ConnectionError`), then run the same message with the same `idempotency_key` on a second agent to get the recovered turn's outcome.

## API map

| Need | Name |
| --- | --- |
| Agent, session, stream | `Agent`, `Session`, `TurnStream`, `TurnReply` |
| Tools | `tool`, `Tool`, `ToolContext`, `ToolResult`, `ToolArgumentError`, `Permission`, `Concurrency`, `Trust` |
| Events | `TextDelta`, `ReasoningDelta`, `ToolCall`, `ToolArgsDelta`, `ToolProgress`, `ToolResult`, `ToolJudged`, `CallUsage`, `Retrying`, `Compaction`, `FileSent`, `Suspended`, `TurnCompleted`, `TurnFailed`, `Gap`, `RawEvent` |
| Answers | `ResumeDecision`, `DialogAnswer`, `PermissionMode`, `Confirmation` |
| Errors | `BorrilSuspendedError`, `BorrilTurnError`, `BorrilRpcError`, `BorrilDailyLimitError`, `BorrilConfirmationRequired`, `BorrilConnectionLost` |
| Models | `ProviderSpec` (`.scripted`), `ReasoningEffort`, `ModelPricing`, `LongPromptPricing` |
| Time | `TimeSettings`, `Proactive`, `Schedule`, `Reply`, `ProactiveEvent` |
| Extensions | `Skill`, `Plugin`, `McpServer`, `WasmPlugin`, `Command`, `command`, `Sandbox`, `Subagent` |
| Limits | `Profile`, `UNLIMITED` |
| Low level | `BorrilClient`, `attach`, `TerminalPrinter` |

Full reference: https://borril.com/docs/reference/python
