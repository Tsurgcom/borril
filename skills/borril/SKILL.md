---
name: borril
description: Build applications on Borril v0.4.1, the durable agent harness, and run Borril agents from the command line. Use this skill whenever the codebase imports the `borril` Python or npm package, depends on the `borril-runtime` (or other `borril-*`) Rust crates, runs `borrild` or the `borril` CLI, has `*.borril.db` files, or when the user asks to add a persistent, per-user, approval-gated or scheduled AI agent with Borril, even if they only say "add an agent to this app" in a project that already uses Borril. Covers getting started, the Python and TypeScript SDK and Rust runtime APIs, tools, sessions, streaming, approvals, testing without a model, running agents with the `borril` CLI, deploying borrild, and fetching the full docs.
---

# Borril

Borril is an agent harness you embed in your own application: you register agents, typed tools and models in code, and Borril runs each agent's turns durably. Every conversation (a session) is stored in a database, idle sessions hibernate to zero memory, and a turn suspended on an approval resumes where it stopped, even after a restart. A pure kernel decides every turn step; Rust hosts embed the runtime directly, and Python and TypeScript talk to the `borrild` daemon, which the SDK starts for you. The `borril` CLI runs agents without any host program.

## References

| Read | For |
| --- | --- |
| [references/getting-started.md](references/getting-started.md) | Installing, picking Python, TypeScript, Rust or the CLI, and starting points to copy. Read it first in a project without Borril. |
| [references/python.md](references/python.md) | The Python SDK |
| [references/typescript.md](references/typescript.md) | The TypeScript SDK, also for plain JavaScript, and how it differs from Python |
| [references/rust.md](references/rust.md) | The Rust runtime |
| [references/cli.md](references/cli.md) | Running agents with the `borril` CLI |
| [references/operations.md](references/operations.md) | Deploying `borrild` |
| [references/troubleshooting.md](references/troubleshooting.md) | Errors by symptom |

This skill targets Borril 0.3 (beta); check which release the project pins before writing code.

## Add an agent to an application

1. **Define tools.** A tool is a typed function in the host. Its docstring (Python), its `description` and the text of its `params` schema (TypeScript) or `///` doc comments on the `JsonSchema` args struct (Rust) are the descriptions the model reads, so write them for the model: what the tool does, what each parameter means, with an example value. Declare every tool that changes state as mutating (`Concurrency.EXCLUSIVE` as its `concurrency` in Python and TypeScript, `.mutating()` in Rust), otherwise its calls run unreviewed. Use the permission `"ask"` / `Permission::Ask` for calls a person must approve.
2. **Define the agent** with a stable `name` and a durable database: `Agent(name="support", model=..., db="support.db", tools=[...])` in Python, `new Agent({ name: "support", model, db: "support.db", tools })` in TypeScript, `AgentDef::new("support")` plus `RuntimeBuilder::sqlite_file("support.db")` in Rust. The name is the key every stored conversation lives under; renaming it orphans them.
3. **Create the agent once per process** (app startup, `async with agent:` in a lifespan handler; `await agent.start()` before the server listens and `await agent.close()` at shutdown in TypeScript; `BorrilRuntime` built once and cloned into handlers). Never per request: in Python and TypeScript each `Agent` start launches a daemon.
4. **One session per user.** Pass your authenticated user's ID as the session key: `agent.session(user_id)` / `runtime.session("support", user_id)`. Never take the key from a value the client controls. Inside tools, scope data by `ctx.session_key` (Python), `ctx.sessionKey` (TypeScript) or `cx.session.key` (Rust).
5. **Run or stream a turn.** `await session.run(text)` returns a reply; `session.stream(text)` / `Session::send` yields events. Pass facts the app owns (plan, account state) as `host_truth` (`hostTruth`), not in the message. When a web request may be retried, pass an idempotency key (`idempotency_key=` in Python, `idempotencyKey` in TypeScript, `send_with_idempotency` in Rust).
6. **Handle suspensions.** A turn waiting on a person is not an error to swallow. Store its `interaction_id` (`interactionId`), show the question, and later call `session.resume(id, ResumeDecision.approve())` (or `.reject(reason)`, `answer`, `approve_plan` / `approvePlan`). Any process that opens the same database and agent name can resume it.
7. **Test offline** with a scripted model (below), then verify.

## Run Borril as a tool

The `borril` binary runs agents with no host program, keeps each user's conversation in a database, and inspects databases that apps write.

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

`borril chat` and `borril agent` default to `anthropic/claude-sonnet-5-5`; pass `--model`, or set `[agent] model` in `~/.config/borril/borril.toml` for `borril agent`. A minimal agent file is `{"name": "coach", "model": "openai/gpt-6.3-astra", "instructions": "..."}`; unknown keys are an error. `borril run` is scriptable: `--json` or `--jsonl` for machine output, exit status `3` when the turn waits for a person, then `--approve`, `--reject REASON` or `--answer` to resume. The CLI ignores key variables such as `OPENAI_API_KEY` and uses only keys stored with `borril connect`. To serve agents to programs in other languages, run `borrild` itself (`borrild --db PATH --socket PATH`) and speak the wire protocol to its socket. Details: [references/cli.md](references/cli.md), [references/operations.md](references/operations.md).

## Things to know

- **Tool context parameter (Python).** To receive a `ToolContext`, the *first* parameter must be named exactly `ctx` or `context`. Any other name, or another position, makes it a model-visible argument. In TypeScript `run` takes `(args, ctx)`, and in Rust every tool function takes `(args, cx: ToolCx)`.
- **Synchronous tools block Node (TypeScript).** They run on the event loop and stop every other session until they return; Python runs them in threads. Use async APIs.
- **Time units differ.** Python takes seconds or `timedelta`, except names ending in `_ms`. In TypeScript every number is milliseconds; delays and intervals also take strings such as `"2h"`.
- **`name` is required with persistence.** Python raises `ValueError: pass name= to an Agent with a database file, socket or client`, and TypeScript throws `BorrilValueError` with the same text, when `db`, `socket` or `client` is given without `name`. Without `db` the agent uses `:memory:` and forgets everything on exit.
- **`borrild` comes with the Python package.** The Python SDK starts `borrild` itself (unless given `socket=` or `client=`). `uv add borril` installs it inside the package with the matching SDK and the `borril` CLI (`uv run borril ...`), on Linux x86-64 and ARM64. `BORRILD_BIN` or `borrild_bin=` override it; `borrild` on `PATH` is used only when the package has none. `npm install borril` does the same for TypeScript, with the CLI as `npx borril ...`.
- **Tool errors (Python, TypeScript).** Any exception a tool raises becomes the tool's error result and the model reads its message and may retry; the turn does not fail. Raise `ToolArgumentError` for bad arguments the model can fix (the SDK raises it itself on schema mismatches). Keep secrets and stack details out of messages. In Rust, `ToolError::model(..)` goes to the model; `ToolError::fatal(..)` ends the turn.
- **Suspensions and failures differ by API.** Python `run`/`resume`/`answer` raise `BorrilSuspendedError` (with `.interaction_id`, `.kind`, `.prompt`, `.payload`, `.suspended`); a Python stream ends with a `Suspended` event instead. A failed Python turn raises `BorrilTurnError` (`.code`, such as `Cancelled`, `RecoveryRequired`, `ModelFatal`). TypeScript throws the same errors, with `.interactionId`, and its streams end with `suspended` and `turn_failed` events. Rust `Session::run` returns `Ok` for completed, budget-exhausted and suspended turns (`TurnOutcome::Suspended`), and `Err(RuntimeError::TurnFailed(result))` for failed ones; `send(..)` then `collect_result()` returns every outcome as `Ok`.
- **`output_schema` is not validated.** It is added to the prompt and sent as structured output where the provider supports it. Validate `reply.output` yourself. Only TypeScript checks it for you, when `outputSchema` is an `s` or Zod schema instead of a JSON Schema object.
- **Model IDs are `provider/model` from the catalog**, such as `openai/gpt-6.3-astra`, `anthropic/claude-opus-5-5`, `anthropic/claude-sonnet-5-5` (the CLI's default), `gemini/gemini-2.5-pro`. Do not invent IDs; check `crates/borril-providers/data/models.default.json` in the release or https://borril.com/docs/reference/model-catalog. The provider's key (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, ...) must be in the environment of whatever runs the model: the daemon when connecting over a socket. The `borril` CLI is the exception: it uses keys stored with `borril connect PROVIDER`.
- **Permission modes** for the runtime are `ask`, `auto` (default: a judge model reviews mutating calls), `allow_all` and `plan`. `accept-edits` exists only in the `borril agent` CLI. Only the host changes the mode; the model cannot.
- **Tool timeouts.** `timeout_ms` (Python) and `timeoutMs` (TypeScript) default to 60 s and count from the last `await ctx.heartbeat(...)`; call it in long tools. Rust tools default to 30 s (`RuntimeBuilder::tool_timeout`), capped at 30 min.
- **One host per daemon.** A daemon accepts one host connection (the one registering tools). A second process registering the same agent fails with RPC error `-32005`. Run the web app as one async process, give every worker the same `pool` name so they host the agent together, or connect extra workers with the role `"client"` or `"observer"`. A SQLite database file belongs to one process at a time.
- **Interrupted tool calls are not re-run unless declared.** A crash or restart while a step's tool calls have no stored result ends the turn with `RecoveryRequired` (results are stored per step, so a finished call in that step counts too); check the external effect before retrying. A turn whose results were all stored resumes with a new model call. A tool can opt in with `recovery`: `rerun` runs the call again with the same call ID (only for reads or tools that dedupe on it), `report` tells the model the call may have run. Test it with `ProviderSpec.CRASH` (Python/TypeScript) or `ScriptedProvider::hold()` plus `shutdown()` (Rust).
- **Production profile** (`borrild --profile production`, `Agent(profile=Profile.PRODUCTION)`, or `BORRIL_PROFILE=production`) refuses `:memory:` databases, a temporary sandbox directory (set `--sandbox-root DIR` or `--no-sandbox`), models without credentials or price under a spend cap, and unconfirmed `allow_all`. Its default limits: 50 steps and 100 model calls (whole subagent tree) per turn, $3 per turn, $5 per user per rolling 24 h; development has unlimited steps, $15 per turn and no daily cap. Agent or config settings override them. Older database schemas need `borrild upgrade` first.
- **Tests never call real models.** Use `ProviderSpec.scripted` (Python, TypeScript) or `ScriptedProvider` (Rust) with the real provider id (`"openai"`), keeping the agent definition unchanged.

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
