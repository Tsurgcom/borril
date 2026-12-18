---
name: borril
description: Integrate Borril v0.3, the durable agent harness, into an application. Use this skill whenever the codebase imports the `borril` Python package, depends on the `borril-runtime` (or other `borril-*`) Rust crates, runs `borrild` or the `borril` CLI, has `*.borril.db` files, or when the user asks to add a persistent, per-user, approval-gated or scheduled AI agent with Borril, even if they only say "add an agent to this app" in a project that already uses Borril. Covers Python and Rust APIs, tools, sessions, streaming, approvals, testing without a model, and deploying borrild.
---

# Borril

Borril is an agent harness you embed in your own application: you register agents, typed tools and models in code, and Borril runs each agent's turns durably. Every conversation (a session) is stored in a database, idle sessions hibernate to zero memory, and a turn suspended on an approval resumes where it stopped, even after a restart. A pure kernel decides every turn step; Rust hosts embed the runtime directly, and Python talks to the `borrild` daemon, which the SDK starts for you.

Docs: https://borril.com/docs (add `.md` to any page URL for Markdown; https://borril.com/llms.txt indexes every page).

## Pick the path

| The codebase is... | Use | Read |
| --- | --- | --- |
| Python (3.10+) | `pip install borril` / `uv add borril`, plus the `borrild` binary | [references/python.md](references/python.md) |
| Rust (Tokio) | `cargo add borril-runtime`; no daemon | [references/rust.md](references/rust.md) |
| Any language, or no code yet | `borril run` / `borril repl` on an agent file, `borril agents` to inspect | [references/cli.md](references/cli.md) |
| Being deployed | `borrild` as a service or the `ghcr.io/tsurgcom/borrild` image | [references/operations.md](references/operations.md) |
| Failing with an error | symptom table | [references/troubleshooting.md](references/troubleshooting.md) |

Other languages talk to `borrild` over its wire protocol: https://borril.com/docs/reference/protocol. Release binaries exist for Linux (amd64, arm64): `curl -fsSL https://github.com/Tsurgcom/borril/releases/latest/download/install.sh | sh` installs `borril` and `borrild` into `~/.local/bin`.

Before writing code, check which version the project pins (`pyproject.toml`, `uv.lock`, `Cargo.toml`). This skill describes 0.3. Use the same version for every Borril crate.

## Add an agent: the workflow

1. **Define tools.** A tool is a typed function in the host. Its docstring (Python) or `///` doc comments on the `JsonSchema` args struct (Rust) are the descriptions the model reads, so write them for the model: what the tool does, what each parameter means, with an example value. Declare every tool that changes state as mutating (`concurrency=Concurrency.EXCLUSIVE` in Python, `.mutating()` in Rust), otherwise its calls run unreviewed. Use `permission="ask"` / `Permission::Ask` for calls a person must approve.
2. **Define the agent** with a stable `name` and a durable database: `Agent(name="support", model=..., db="support.db", tools=[...])` in Python, `AgentDef::new("support")` plus `RuntimeBuilder::sqlite_file("support.db")` in Rust. The name is the key every stored conversation lives under; renaming it orphans them.
3. **Create the agent once per process** (app startup, `async with agent:` in a lifespan handler; `BorrilRuntime` built once and cloned into handlers). Never per request: in Python each `Agent` start launches a daemon.
4. **One session per user.** Pass your authenticated user's ID as the session key: `agent.session(user_id)` / `runtime.session("support", user_id)`. Never take the key from a value the client controls. Inside tools, scope data by `ctx.session_key` (Python) or `cx.session.key` (Rust).
5. **Run or stream a turn.** `await session.run(text)` returns a reply; `session.stream(text)` / `Session::send` yields events. Pass facts the app owns (plan, account state) as `host_truth`, not in the message.
6. **Handle suspensions.** A turn waiting on a person is not an error to swallow. Store its `interaction_id`, show the question, and later call `session.resume(id, ResumeDecision.approve())` (or `.reject(reason)`, `answer`, `approve_plan`). Any process that opens the same database and agent name can resume it.
7. **Test offline** with a scripted model (below), then verify.

## Rules agents get wrong

- **Tool context parameter (Python).** To receive a `ToolContext`, the *first* parameter must be named exactly `ctx` or `context`. Any other name, or another position, makes it a model-visible argument. In Rust every tool function takes `(args, cx: ToolCx)`.
- **`name` is required with persistence.** Python raises `ValueError: pass name= to an Agent with a database file, socket or client` when `db`, `socket` or `client` is given without `name`. Without `db` the agent uses `:memory:` and forgets everything on exit.
- **`borrild` must be findable.** The Python SDK starts `borrild` itself (unless given `socket=` or `client=`). It must be on the `PATH` of the process running the app, or set `BORRILD_BIN`, or pass `borrild_bin=`. `pip install borril` does not install it.
- **Tool errors (Python).** Any exception a tool raises becomes the tool's error result and the model reads `str(exc)` and may retry; the turn does not fail. Raise `ToolArgumentError` for bad arguments the model can fix (the SDK raises it itself on schema mismatches). Keep secrets and stack details out of messages. In Rust, `ToolError::model(..)` goes to the model; `ToolError::fatal(..)` ends the turn.
- **Suspensions differ by API.** Python `run`/`resume`/`answer` raise `BorrilSuspendedError` (with `.interaction_id`, `.kind`, `.prompt`, `.payload`, `.suspended`); a Python stream ends with a `Suspended` event instead. Rust `Session::run` returns `Ok` with `TurnOutcome::Suspended`; only failures are `Err`. A failed Python turn raises `BorrilTurnError` (`.code`, such as `Cancelled`, `RecoveryRequired`, `ModelFatal`).
- **`output_schema` is not validated.** It is added to the prompt and sent as structured output where the provider supports it. Validate `reply.output` yourself.
- **Model IDs are `provider/model` from the catalog**, such as `anthropic/claude-sonnet-5-5` (default), `anthropic/claude-haiku-4-5`, `openai/gpt-4.1`, `gemini/gemini-2.5-pro`. Do not invent IDs; check `crates/borril-providers/data/models.default.json` in the release or https://borril.com/docs/reference/model-catalog. The provider's key (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...) must be in the environment of whatever runs the model: the daemon when connecting over a socket. The `borril` CLI is the exception: it ignores key variables and uses keys stored with `borril connect PROVIDER`.
- **Permission modes** for the runtime are `ask`, `auto` (default: a judge model reviews mutating calls), `allow_all` and `plan`. `accept-edits` exists only in the `borril agent` CLI. Only the host changes the mode; the model cannot.
- **Tool timeouts.** Python `timeout_ms` defaults to 60 s and counts from the last `await ctx.heartbeat(...)`; call it in long tools. Rust tools default to 30 s (`RuntimeBuilder::tool_timeout`), capped at 30 min.
- **One host per daemon.** A daemon accepts one host connection (the one registering tools). A second process registering the same agent fails with RPC error `-32005`. Run the web app as one async process, or connect extra workers with `role="client"` / `"observer"`. A SQLite database file belongs to one process at a time.
- **Interrupted tool calls are not re-run.** A crash during a tool call ends that turn with `RecoveryRequired`; check the external effect before retrying. Make side-effecting tools idempotent where possible.
- **Production profile** (`borrild --profile production`, `Agent(profile=Profile.PRODUCTION)`, or `BORRIL_PROFILE=production`) refuses `:memory:` databases, a temporary sandbox directory (set `--sandbox-root DIR` or `--no-sandbox`), models without credentials or price under a spend cap, and unconfirmed `allow_all`. Its default limits: 50 steps and 100 model calls (whole subagent tree) per turn, $3 per turn, $5 per user per rolling 24 h; development has unlimited steps, $15 per turn and no daily cap. Agent or config settings override them. Older database schemas need `borrild upgrade` first.
- **Tests never call real models.** Use `ProviderSpec.scripted` (Python) or `ScriptedProvider` (Rust) with the real provider id (`"anthropic"`), keeping the agent definition unchanged.

## Test and verify offline

A scripted model replays fixed replies; tools, storage, approvals and events stay real. Each entry is one model call: a string answers, a list of `(tool, args)` calls tools.

```python
from borril import Agent, ProviderSpec

model = ProviderSpec.scripted(
    "anthropic",
    [[("look_up_order", {"order_id": "A-1042"})], "Order A-1042 has shipped."],
)
agent = Agent(name="support", model="anthropic/claude-sonnet-5-5", tools=[look_up_order], provider=model)
```

```rust
let model = ScriptedProvider::new("anthropic", vec![
    ScriptedProvider::tool_calls([("look_up_order", json!({ "order_id": "A-1042" }))]),
    ScriptedProvider::text("Order A-1042 has shipped."),
]);
let runtime = BorrilRuntime::builder().provider(Arc::new(model)).agent(def).build().await?;
```

Verify an integration in this order:

1. Run the scripted tests (`python -m unittest`, `pytest`, or `cargo test`). Assert on which tools ran with which arguments, on the outcome, and that an `ask` tool did not run before approval. Do not assert on the scripted wording.
2. For persistence, open a second agent on the same `db` and check the session continues (`await session.history()`).
3. `borril doctor` (add `--profile production --db PATH` for a deployment) checks the SDK, credentials, database and sandbox; it exits 1 on a failing check.
4. `borril agents list --db support.db` and `borril agents history support --user <key> --db support.db` read stored sessions without changing anything.

Only call a real model when the user asks and a key is set.

## Docs to link or fetch

- Quickstart: https://borril.com/docs/quickstart
- Tools: https://borril.com/docs/guides/tools · Approvals: https://borril.com/docs/guides/approvals · Streaming: https://borril.com/docs/guides/streaming
- Web apps: https://borril.com/docs/guides/web-apps · Schedules: https://borril.com/docs/guides/schedules · Skills: https://borril.com/docs/guides/skills · Plugins: https://borril.com/docs/guides/plugins
- Testing: https://borril.com/docs/guides/testing · Writing agents: https://borril.com/docs/guides/writing-agents
- Production: https://borril.com/docs/guides/production · Deployment: https://borril.com/docs/guides/deployment · Troubleshooting: https://borril.com/docs/guides/troubleshooting
- Python reference: https://borril.com/docs/reference/python · Rust reference: https://borril.com/docs/reference/rust
