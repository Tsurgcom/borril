---
name: borril
description: Build applications on Borril v0.4.1, the durable agent harness, and run Borril agents from the CLI. Use whenever the codebase imports `borril` (Python/npm), depends on `borril-runtime` (or `borril-*`) Rust crates, runs `borrild` or `borril`, has `*.borril.db` files, or when asked to add a persistent, per-user, approval-gated or scheduled AI agent with Borril (including "add an agent to this app" in a Borril project). Covers getting started, Python/TypeScript/Rust APIs, tools, sessions, streaming, approvals, offline testing, the CLI, deploying borrild, and docs.
---

# Borril

Borril is a durable agent harness you embed in your application: register agents, typed tools and models in code, and Borril runs each turn durably. Every session is stored in a database, idle sessions hibernate to zero memory, and a turn suspended on an approval resumes where it stopped, even after a restart. A pure kernel decides every turn step; Rust hosts embed the runtime directly, Python and TypeScript talk to `borrild` (started by the SDK), and the `borril` CLI runs agents without a host program.

## References

| Read | For |
| --- | --- |
| [references/getting-started.md](references/getting-started.md) | Installing, picking Python, TypeScript, Rust or the CLI, and starting points. Read first in a project without Borril. |
| [references/python.md](references/python.md) | Python SDK |
| [references/typescript.md](references/typescript.md) | TypeScript/JavaScript SDK and differences from Python |
| [references/rust.md](references/rust.md) | Rust runtime |
| [references/cli.md](references/cli.md) | Running agents with the `borril` CLI |
| [references/operations.md](references/operations.md) | Deploying `borrild` |
| [references/troubleshooting.md](references/troubleshooting.md) | Errors by symptom |

This skill targets Borril 0.4 (beta); check which release the project pins before writing code.

## Add an agent to an application

1. **Define tools.** A tool is a typed host function. Its docstring (Python), `description` + `params` schema text (TypeScript), or `///` comments on the `JsonSchema` args struct (Rust) are what the model reads—state what it does, what each parameter means, and an example value. Mark every state-changing tool mutating (`Concurrency.EXCLUSIVE` as `concurrency` in Python/TypeScript, `.mutating()` in Rust), otherwise calls run unreviewed. Use `"ask"` / `Permission::Ask` for human approval.
2. **Define the agent** with a stable `name` and durable database: `Agent(name="support", model=..., db="support.db", tools=[...])` (Python), `new Agent({ name: "support", model, db: "support.db", tools })` (TypeScript), `AgentDef::new("support")` + `RuntimeBuilder::sqlite_file("support.db")` (Rust). `name` keys all stored conversations; renaming it orphans them.
3. **Create the agent once per process** (app startup: `async with agent:` in a lifespan handler; `await agent.start()` before listening and `await agent.close()` on shutdown in TypeScript; `BorrilRuntime` built once and cloned into handlers). Never per request—Python and TypeScript start a daemon per `Agent`.
4. **One session per user.** Pass the authenticated user's ID as the session key: `agent.session(user_id)` / `runtime.session("support", user_id)`. Never take it from client-controlled input. Scope tool data by `ctx.session_key` (Python), `ctx.sessionKey` (TypeScript), or `cx.session.key` (Rust).
5. **Run or stream a turn.** `await session.run(text)` returns a reply; `session.stream(text)` / `Session::send` yields events. Pass app-owned facts (plan, account state) as `host_truth` (`hostTruth`), not in the message. For retryable requests, pass an idempotency key (`idempotency_key=`, `idempotencyKey`, `send_with_idempotency`).
6. **Handle suspensions.** A turn waiting on a person is not an error to swallow. Store `interaction_id` (`interactionId`), show the question, and later call `session.resume(id, ResumeDecision.approve())` (or `.reject(reason)`, `answer`, `approve_plan` / `approvePlan`). Any process opening the same database and agent name can resume it.
7. **Test offline** with a scripted model (below), then verify.

## Run Borril as a tool

The `borril` binary runs agents without a host program, persists per-user conversations, and inspects databases apps write.

```sh
borril connect openai                             # store the key once, read from stdin
borril run coach.json -m "Plan this week's runs"  # one turn; the next run continues the conversation
borril repl coach.json                            # chat in the terminal
borril repl app.py                                # any Python file with a module-level Agent, tools included
borril repl app.ts                                # the same for an exported Agent in TypeScript or JavaScript, run by Node
borril chat --model openai/gpt-6.3-astra          # the built-in personal agent
borril agent --model openai/gpt-6.3-astra         # the built-in coding agent (beta), in the current git project
borril doctor                                     # check SDK, keys, database and sandbox
```

`borril chat` and `borril agent` default to `anthropic/claude-sonnet-5-5`; pass `--model`, or set `[agent] model` in `~/.config/borril/borril.toml` for `borril agent`. A minimal agent file is `{"name": "coach", "model": "openai/gpt-6.3-astra", "instructions": "..."}`; unknown keys fail. `borril run` supports `--json` / `--jsonl`, exits `3` when waiting on a person, and resumes with `--approve`, `--reject REASON`, or `--answer`. The CLI ignores key env vars like `OPENAI_API_KEY` and uses only keys stored via `borril connect`. For other languages, run `borrild --db PATH --socket PATH` and speak the wire protocol. Details: [references/cli.md](references/cli.md), [references/operations.md](references/operations.md).

## Things to know

- **Tool context parameter (Python).** The *first* parameter must be named `ctx` or `context` to receive `ToolContext`; any other name or position exposes it to the model. TypeScript `run` takes `(args, ctx)`; Rust takes `(args, cx: ToolCx)`.
- **Synchronous tools block Node (TypeScript).** They run on the event loop and stall other sessions (Python runs sync tools in threads). Use async APIs.
- **Time units differ.** Python takes seconds or `timedelta` except `_ms` names. TypeScript uses milliseconds everywhere; delays/intervals also accept strings like `"2h"`.
- **`name` is required with persistence.** Passing `db`, `socket`, or `client` without `name` raises `ValueError` (Python) / `BorrilValueError` (TypeScript): `pass name= to an Agent with a database file, socket or client`. Without `db`, the agent uses `:memory:`.
- **Bundled `borrild`.** Python and TypeScript SDKs start `borrild` themselves (unless given `socket=` / `client=`). `uv add borril` and `npm install borril` bundle `borrild` and the `borril` CLI (`uv run borril`, `npx borril`) on Linux x86-64 and ARM64. `BORRILD_BIN` or `borrild_bin=` overrides it; `PATH` is a fallback.
- **Tool errors (Python, TypeScript).** Exceptions become tool error results the model can read and retry; the turn continues. Raise `ToolArgumentError` for fixable argument errors (raised automatically on schema mismatches). Keep secrets and stack traces out of messages. In Rust, `ToolError::model(..)` goes to the model; `ToolError::fatal(..)` ends the turn.
- **Suspensions and failures differ by API.** Python `run`/`resume`/`answer` raise `BorrilSuspendedError` (`.interaction_id`, `.kind`, `.prompt`, `.payload`, `.suspended`) and `BorrilTurnError` (`.code`: `Cancelled`, `RecoveryRequired`, `ModelFatal`, ...); streams end with `Suspended` or failure events. TypeScript throws the same errors (`.interactionId`) and emits `suspended` / `turn_failed`. Rust `Session::run` returns `Ok` for completed, budget-exhausted, and suspended turns (`TurnOutcome::Suspended`) and `Err(RuntimeError::TurnFailed(result))` for failures; `send(..)` + `collect_result()` returns all outcomes as `Ok`.
- **`output_schema` is not validated.** It is sent to the model/provider, so validate `reply.output` yourself—except in TypeScript when `outputSchema` is an `s` or Zod schema.
- **Model IDs are `provider/model` from the catalog**, e.g. `openai/gpt-6.3-astra`, `anthropic/claude-opus-5-5`, `anthropic/claude-sonnet-5-5` (CLI default), `gemini/gemini-2.5-pro`. Don't invent IDs; check `crates/borril-providers/data/models.default.json` or https://borril.com/docs/reference/model-catalog. Provider keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, ...) must be in the daemon's environment; the `borril` CLI uses `borril connect PROVIDER` instead.
- **Permission modes** in the runtime are `ask`, `auto` (default: judge reviews mutating calls), `allow_all`, and `plan`. `accept-edits` exists only in `borril agent`. Only the host can change modes.
- **Tool timeouts.** `timeout_ms` / `timeoutMs` default to 60 s from the last `await ctx.heartbeat(...)`. Rust defaults to 30 s (`RuntimeBuilder::tool_timeout`), capped at 30 min.
- **One host per daemon.** A second host registering the same agent fails with RPC `-32005`. Run one async process, share a `pool` name across workers, or connect extra workers as `"client"` / `"observer"`. A SQLite file belongs to one process at a time.
- **Interrupted tool calls don't re-run unless declared.** A crash mid-step with missing tool results ends the turn with `RecoveryRequired`; check external effects before retrying. A turn with all results stored resumes with a new model call. Opt in via `recovery`: `rerun` (reads or deduped on call ID) or `report` (tells the model it may have run). Test with `ProviderSpec.CRASH` or `ScriptedProvider::hold()` + `shutdown()`.
- **Production profile** (`borrild --profile production`, `Agent(profile=Profile.PRODUCTION)`, `BORRIL_PROFILE=production`) rejects `:memory:` DBs, temp sandbox dirs (set `--sandbox-root DIR` or `--no-sandbox`), unpriced/uncredentialed models under a spend cap, and unconfirmed `allow_all`. Defaults: 50 steps and 100 model calls (whole tree) per turn, $3/turn, $5/user per rolling 24 h (development: unlimited steps, $15/turn, no daily cap). Older DB schemas need `borrild upgrade`.
- **Tests never call real models.** Use `ProviderSpec.scripted` (Python/TypeScript) or `ScriptedProvider` (Rust) with the real provider ID (`"openai"`).

## Test and verify offline

A scripted model replays fixed replies; tools, storage, approvals and events stay real. Each entry is one model call: a string answers, a list of `(tool, args)` calls tools.

```python
from borril import Agent, ProviderSpec

model = ProviderSpec.scripted(
    "openai",
    [[("look_up_order", {"order_id": "A-1042"})], "Order A-1042 has shipped."],
)
agent = Agent(name="support", model="openai/gpt-6.3-astra", tools=[look_up_order], provider=model)
```

```ts
import { Agent, ProviderSpec } from "borril";

const provider = ProviderSpec.scripted("openai", [
  [["look_up_order", { order_id: "A-1042" }]],
  "Order A-1042 has shipped.",
]);
const agent = new Agent({ name: "support", model: "openai/gpt-6.3-astra", tools: [lookUpOrder], provider });
```

```rust
let model = ScriptedProvider::new("openai", vec![
    ScriptedProvider::tool_calls([("look_up_order", json!({ "order_id": "A-1042" }))]),
    ScriptedProvider::text("Order A-1042 has shipped."),
]);
let runtime = BorrilRuntime::builder().provider(Arc::new(model)).agent(def).build().await?;
```

Verify an integration in this order:

1. Run the scripted tests (`uv run python -m unittest`, `uv run pytest`, `node --test`, or `cargo test`). Assert on which tools ran with which arguments, on the outcome, and that an `ask` tool did not run before approval. Do not assert on the scripted wording.
2. For persistence, open a second agent on the same `db` and check the session continues (`await session.history()`).
3. `borril doctor` (add `--profile production --db PATH` for a deployment) checks the SDK, credentials, database and sandbox; it exits 1 on a failing check.
4. `borril agents list --db support.db` and `borril agents history support --user <key> --db support.db` read stored sessions without changing anything.

Only call a real model when the user asks and a key is set.

## Documentation

The full docs are at https://borril.com/docs, in forms an agent can fetch:

| Fetch | For |
| --- | --- |
| https://borril.com/llms.txt | An index of every page with its title, description and URL, grouped by section |
| https://borril.com/llms-full.txt | The full text of every page in one file; each section also has its own, such as https://borril.com/docs/guides/llms-full.txt |
| Any page URL plus `.md` | That page as Markdown, such as https://borril.com/docs/quickstart.md |
| The same with `/python`, `/typescript` or `/rust` in front of the path | Only that language, such as https://borril.com/typescript/docs/quickstart.md or https://borril.com/typescript/llms.txt. Prefer this once you know the project's language |
| https://borril.com/api/mcp | An MCP server (streamable HTTP, no auth) with `search`, `list_pages` and `get_page` tools over the same docs |
| https://borril.com/skills/borril/SKILL.md | This skill; its reference files are under https://borril.com/skills/borril/references/ |

Offline, the docs' sources are the MDX files under `website/content/docs/` in https://github.com/Tsurgcom/borril, the Python API is documented in its docstrings (`python -m pydoc borril.Agent`), the TypeScript API in the JSDoc of `node_modules/borril/dist/*.d.ts`, and the Rust API in `cargo doc -p borril-runtime --open`.

Pages to start from:

- Quickstart: https://borril.com/docs/quickstart · Tutorial: https://borril.com/docs/tutorial
- Tools: https://borril.com/docs/guides/tools · Approvals: https://borril.com/docs/guides/approvals · Streaming: https://borril.com/docs/guides/streaming
- Web apps: https://borril.com/docs/guides/web-apps · Schedules: https://borril.com/docs/guides/schedules · Skills: https://borril.com/docs/guides/skills · Plugins: https://borril.com/docs/guides/plugins · Subagents: https://borril.com/docs/guides/subagents
- Testing: https://borril.com/docs/guides/testing · Writing agents: https://borril.com/docs/guides/writing-agents
- CLI: https://borril.com/docs/cli · Agent file: https://borril.com/docs/reference/agent-file
- Production: https://borril.com/docs/guides/production · Deployment: https://borril.com/docs/guides/deployment · Troubleshooting: https://borril.com/docs/guides/troubleshooting
- Python reference: https://borril.com/docs/reference/python · TypeScript reference: https://borril.com/docs/reference/typescript · Rust reference: https://borril.com/docs/reference/rust · Configuration: https://borril.com/docs/reference/configuration
