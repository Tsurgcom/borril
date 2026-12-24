# Borril TypeScript SDK

The `borril` npm package (Node.js 22.18+, no runtime dependencies, Linux and macOS) defines agents and tools in your process and talks to `borrild`. It has the features, defaults and wire behaviour of the Python SDK. By default each started `Agent` launches a private `borrild` over stdio; with `socket` it connects to a daemon you run. Plain JavaScript uses the same package: types and JSDoc come with it.

Later examples reuse `lookUpOrder` and `refundOrder` from the Tools section.

Contents: install · differences from Python · tools · agent and sessions · streaming · approvals and resume · host truth · schedules and replies · skills, plugins, commands · shared daemon · testing · API map.

## Install

```sh
npm install borril             # the SDK, with borrild and the borril CLI for this platform
export OPENAI_API_KEY=sk-...   # the SDK and borrild read the environment
```

The binaries come from an optional dependency, `@borril/<platform>-<arch>`: don't install with `--omit=optional`. `npx borril doctor` checks the setup.

The SDK picks `borrild` in this order: `new Agent({ borrildBin })`, `BORRILD_BIN`, the daemon of the installed `@borril/<platform>-<arch>` package, `borrild` on `PATH`, then `target/{release,debug}/borrild` when the SDK is used from a Borril checkout. With none it throws ``BorrilNotFoundError: this borril package has no bundled `borrild` ...``, naming the installer command.

The `borril` CLI runs TypeScript and JavaScript agent files with Node (`borril run app.ts`, `borril repl app.ts`) and ignores key variables; store keys for it with `borril connect openai`. See [cli.md](cli.md).

The project must be an ES module, `npm pkg set type=module`; `npm init -y` may write `"commonjs"`, and Node then refuses `import` in `.ts` files. Node runs `.ts` files directly by removing the types, so write only erasable syntax: no `enum`, `namespace` or parameter properties. Relative imports name the real file, `./tools.ts`. `await using` needs Node 24; on Node 22 close the agent with `await agent.close()`.

Runnable starting points: https://github.com/Tsurgcom/borril/tree/master/sdk/typescript/examples (minimal agent, release notes, personal assistant, coding agent, custom plugin, shared daemon, plain JavaScript, gateway).

## Differences from Python

- **Names** are camelCase and keyword arguments are one trailing options object: `maxTurnSpendUsd`, `session.run(text, { hostTruth })`. Constants and class names are the same.
- **Tools state their parameters as a schema**, because types do not exist at run time. There are no decorators.
- **Numbers that mean time are milliseconds**: `rpcTimeoutMs: 30_000`. Delays and intervals also take `"90s"`, `"2h"` or `"7d"`. Dates are `Date`.
- **Everything that waits returns a promise**, `agent.ask()` and `agent.repl()` included. A forgotten `await` loses the reply and its error.
- **A synchronous tool blocks the event loop**, and with it every other session in the process. Python runs such tools in threads; here, use async APIs for slow work and a worker thread for heavy computation.
- **`signal`** (an `AbortSignal`) in the options of `run`, `stream`, `ask`, `resume`, `submit`, `edit` and `print` cancels the turn when aborted, and the promise rejects with `signal.reason`. A tool gets `ctx.signal`, aborted when its call is cancelled or times out: pass it to `fetch` and the like.
- **Plugin directories load at `start()`**, not in the constructor, because importing a module is asynchronous. A bad directory therefore fails there. `await Plugin.fromPath(dir)` loads one yourself.
- **Errors**: `BorrilValueError`, `BorrilTimeoutError`, `BorrilPermissionError` and `BorrilNotFoundError` stand for `ValueError`, `TimeoutError`, `PermissionError` and `FileNotFoundError`; all extend `BorrilError`.
- **The daemon's identity is checked by its socket file**, since Node cannot ask who is at the other end. See [Connect to a shared daemon](#connect-to-a-shared-daemon).
- **Two installed copies of `borril`** can meet in one process, for example an app and a plugin package with its own. Tools, skills, plugins and commands work across copies of compatible versions; otherwise the SDK throws `two incompatible copies of the borril package are loaded`. `instanceof` never works across copies, so prefer `event.type`. `npm ls borril` lists the copies; a package that exports tools declares `borril` as a peer dependency.

## Tools

```ts title="tools.ts"
import { Concurrency, Permission, s, ToolArgumentError, ToolResult, Trust, tool } from "borril";

const ORDERS = new Map([["A-1042", { owner: "user-42", status: "shipped", eta: "Thursday" }]]);

export const lookUpOrder = tool({
  name: "look_up_order",
  description: "Look up the status of one of the customer's orders.",
  params: { order_id: s.string('Order number, such as "A-1042".') },
  run: ({ order_id }, ctx) => {
    const order = ORDERS.get(order_id.toUpperCase());
    if (order?.owner !== ctx.sessionKey) {
      throw new ToolArgumentError(`no order "${order_id}" for this customer`);
    }
    return { order_id: order_id.toUpperCase(), status: order.status, eta: order.eta };
  },
});

export const refundOrder = tool({
  name: "refund_order",
  description: "Refund part or all of an order to the customer's card.",
  params: {
    order_id: s.string('Order number, such as "A-1042".'),
    amount_eur: s.number("Amount to refund, in euros."),
  },
  permission: Permission.ASK,
  concurrency: Concurrency.EXCLUSIVE,
  run: ({ order_id, amount_eur }) => `Refunded ${amount_eur.toFixed(2)} EUR on ${order_id}.`,
});

export const exportHistory = tool({
  name: "export_history",
  description: "Export the customer's orders for one year.",
  params: { year: s.integer(), fmt: s.enum(["csv", "pdf"]).default("csv") },
  timeoutMs: 120_000,
  run: async ({ year, fmt }, ctx) => {
    for (let month = 1; month <= 12; month++) {
      await ctx.heartbeat(`exported month ${month} of 12`); // resets the timeout, shows progress
    }
    const url = `https://shop.example/exports/${ctx.sessionKey}-${year}.${fmt}`;
    return new ToolResult({ content: url, details: { type: "file", path: url } }); // details never reach the model
  },
});

export const readReview = tool({
  name: "read_review",
  description: "Fetch a product review page.",
  params: { url: s.string() },
  trust: Trust.UNTRUSTED_EXTERNAL,
  run: async ({ url }, ctx) => (await fetch(url, { signal: ctx.signal })).text(),
});
```

- `name` is required. `description` is what the model reads; so is the text given to each schema.
- `run(args, ctx)`: arguments first, typed from `params`; `ctx` always comes second and the model never sees it. `ToolContext` has `sessionKey`, `callId`, `turnId`, `depth`, `approved`, `timeoutMs`, `signal`, `heartbeat()` and `receipt(value)`. Await `ctx.receipt(...)` right after an effect that must not repeat (a payment, an email). It is durable when it returns, and if the call is then cut off by a crash, timeout, lost connection or cancel, the model gets the receipt as the result instead of `RecoveryRequired` or an error.
- Name parameters as the model should see them. Keep snake_case when a Python app shares the database, so permission rules and stored approvals match.
- `s` has `string`, `number`, `integer`, `boolean`, `enum`, `literal`, `array`, `object`, `record`, `tuple`, `union`, `nullable`, `unknown`, each with `.describe()`, `.optional()` and `.default()`. `integer` refuses values beyond 2^53 - 1; use `string` for 64-bit IDs. A required `nullable` field lets the model pass `null`. Leave `params` out for a tool without arguments.
- `params` also takes a Zod 4, Valibot or ArkType object schema (Standard Schema). A library version that cannot produce JSON Schema needs `paramsSchema` too. `paramsSchema` alone is a raw JSON Schema: `run` then gets an unchecked `Record<string, unknown>`. `tool.paramsSchema` shows the result.
- Return any JSON-serializable value, a `Date`, `Map`, `Set` or bigint, or `new ToolResult({ content, details })`.
- Options: `concurrency` (`READ_ONLY_PARALLEL` default, `EXCLUSIVE`, `Concurrency.resourceKeyed("orders")`; the last two are mutating), `permission` (`ASK_IF_MUTATING` default, `ALLOW`, `ASK`), `timeoutMs` (60 000, measured from the last heartbeat), `recovery` (what a restart does with a call whose result was never stored: `Recovery.MANUAL` default ends the turn with `RecoveryRequired`, `RERUN` reruns it with the same `callId`, `REPORT` tells the model it may have run), `trust` (`TRUSTED`, `UNTRUSTED_EXTERNAL`: output is wrapped so the model treats it as data), `deferred: true` (found through `search_tools`).
- These tools cannot declare rule subjects, `sends_data` or `runs_in_plan_mode`; in plan mode their mutating calls are refused.
- `tools: [...]` also accepts the plain object that `tool()` takes, but then the arguments of `run` have no types.

## Agent and sessions

```ts
import { Agent, BorrilSuspendedError, BorrilTurnError } from "borril";
import { lookUpOrder, refundOrder } from "./tools.ts";

const agent = await new Agent({
  name: "support", // required with db/socket/client; never rename; [A-Za-z0-9_-] only
  model: "openai/gpt-6.3-astra",
  db: "support.db", // default ":memory:"
  instructions: "You are the support assistant of a small online shop.",
  tools: [lookUpOrder, refundOrder],
}).start(); // starts borrild, registers tools; once per process

const session = agent.session("user-42");
try {
  const reply = await session.run("Where is order A-1042?");
  console.log(reply.text, reply.cost.totalUsd, reply.usage, reply.budgetExhausted);
} catch (error) {
  if (error instanceof BorrilSuspendedError) console.log("waiting for a person:", error.prompt);
  else if (error instanceof BorrilTurnError) console.log("failed:", error.code, error.detail);
  else throw error;
} finally {
  await agent.close();
}
```

- For a file the `borril` CLI also runs, export the agent unstarted and guard the rest with `if (process.argv[1] === import.meta.filename)`.
- `run`/`stream` also take `hostTruth`, `attachments: [...]` (images or PDFs as `ContentPart`s), `idempotencyKey` (deduplicates a retried request for the same turn), `timeoutMs` and `signal`.
- Shortcuts: `await agent.run(text, { session: "user-42" })`, `agent.stream(text, { session })`. Scripts: `await agent.ask(text, { session: "user-42", stream: true })` returns the text, starts the agent if needed and lets the process exit without `close()`; `await agent.repl()` opens a chat.
- `TurnReply`: `text`, `output`, `usage`, `cost`, `turnId`, `instanceId`, `budgetExhausted` (the turn hit its spend, step or time limit without an answer and ended with Borril's closing message).
- Useful `Agent` options: `fallbackModel`, `utilityModel`, `switchableModels`, `judgeModel`, `reasoningEffort: ReasoningEffort.MEDIUM`, `permissionMode: PermissionMode.ASK`, `maxStepsPerTurn`, `maxTurnSpendUsd` (dollars; `null` = profile default, `UNLIMITED` = no cap), `maxContextTokens` (400 000: the most context used, even on a larger model), `compactAtTokens` (128 000: the size at which the history is compacted; `null` = only when the window is almost full), `outputSchema`, `purpose`, `surface`, `askUser: true`, `proposePlan: true`, `notebook: true` (or `new NotebookConfig({ routeUploadsOverBytes, expandMacros: true, sendFile: true })`), `profile: Profile.PRODUCTION`, `otelFile`, `logger`.
- `outputSchema` takes a JSON Schema object or a schema such as `s.object({...})` or Zod's. A schema types `reply.output` and checks it: a mismatch throws `BorrilOutputError`, with the finished turn in `error.reply`. A plain JSON Schema is not checked.
- Session methods: `run`, `stream`, `resume`, `answer`, `approvePlan`, `approveAlways`, `approveForSession`, `steer`, `cancel`, `undo`, `redo`, `edit`, `history`, `inspect`, `schedule`, `schedules`, `cancelSchedule`, `setPermissionMode`, `addPermissionRule`, `permissionRules`, `switchModel`, `setReasoningEffort`, `compact`, `fork`, `notebookGet`, `notebookPut` (supports `expectedRev` CAS), `notebookDelete`, `notebookList`, `notebookPinned`, `notebookUsage`, `getArtifact`, `delete`, `export`, `clientToken`, `clientTokens`, `revokeClientTokens` (tokens limited to one session; no `borrild` interface accepts one yet, so don't build a browser client on them). Streaming variants: `resumeStream`, `submitStream`, `editStream`.
- Connection options on `Agent`: `rpcTimeoutMs` (30 000), `reconnectTimeoutMs` (30 000), `streamIdleTimeoutMs` (120 000). A daemon that goes away for longer throws `BorrilConnectionLost`. So does a private daemon (no `socket`) that was killed, until `await agent.start()` is called once more.
- Subagents: `new Agent({ subagents: [researcher] })`, with other `Agent`s or their names, lets the model delegate to them; `session.subagents()`, `resumeSubagent`, `answerSubagent` and `stopSubagent` manage them. A lead with `notebook: true` can pass `output_path` to `spawn_subagent` to save a long reply to its notebook and get back only `path`, `rev`, `bytes` and `preview`. Guide: https://borril.com/docs/guides/subagents.
- Several agents in one process: start the first, pass `client: first.client` to the others. Tools on one client are keyed by name: `start()` throws `BorrilValueError` when another agent there already has a different tool with the same name, so name such tools apart. The same goes for two different tools or skills within one agent, its plugins included. Agents can share a plugin directory.
- Per-user spend: `await agent.dailySpend(key)`, `await agent.setDailySpendCap(key, 25)`; over the cap, turns throw `BorrilDailyLimitError`. Erasure: `await agent.deleteUser(key)`.

## Streaming

```ts
import type { Session } from "borril";

export async function chat(session: Session, text: string, signal?: AbortSignal): Promise<void> {
  for await (const event of session.stream(text, { signal })) {
    switch (event.type) {
      case "text_delta":
        process.stdout.write(event.text);
        break;
      case "tool_call":
        console.log(`\n-> ${event.name}(${JSON.stringify(event.args)})`);
        break;
      case "tool_result":
        console.log(`<- ${event.name} ${event.isError ? "failed" : "ok"}`);
        break;
      case "suspended":
        console.log(`\nwaiting: ${event.prompt} (${event.interactionId})`);
        break;
      case "turn_completed":
        console.log(`\n[${event.usage.outputTokens} tokens out, $${event.cost.totalUsd.toFixed(4)}]`);
        break;
      case "turn_failed":
        console.log(`\nfailed: ${event.code}: ${event.detail}`);
        break;
    }
  }
}
```

- `event.type` narrows the event; `instanceof TextDelta` works too. The names are the class names in snake_case. Unknown events arrive as `raw_event`, with the daemon's name in `eventType`; ignore them.
- The turn starts at the first read, or at `await session.stream(text).start()`. The stream ends after `turn_completed`, `turn_failed` or `suspended`; the last two do not throw.
- Replace streamed text with the `text` of `turn_completed` at the end: a retried model call restarts text (`retrying` event, `streamGen` increases).
- Leaving the loop early or aborting `signal` (client disconnect) cancels the turn. For turns that must finish unread, use `agent.client.dispatchStream(session.instanceId, "chat", text)` (closing it only stops reading) or `agent.client.dispatch(...)`.
- To follow a session whatever started its turns: `agent.client.subscribeStream(session.instanceId, { afterSeq: cursor, snapshot: true })`. Each `instance.subscribed` event, the first one and one after every automatic reconnect, holds the running turn's text so far in `data.active_turn`: replace the text shown with it.
- `await stream.steer(text)` adds a message to the running turn; `await stream.cancel()` cancels it. `new TerminalPrinter().handle(event)` renders a stream in a terminal.

## Approvals and resume

```ts
import { type Agent, BorrilSuspendedError, ResumeDecision } from "borril";

export async function refundFlow(agent: Agent, approved: () => Promise<boolean>): Promise<string> {
  const session = agent.session("user-7");
  try {
    return (await session.run("My mug arrived broken, order A-1042. Refund it.")).text;
  } catch (error) {
    if (!(error instanceof BorrilSuspendedError)) throw error;
    // error.kind === "tool_approval"; store error.interactionId with the conversation
    console.log(error.prompt, error.payload); // Approve tool 'refund_order'? { args: ... }
    const decision = (await approved())
      ? ResumeDecision.approve()
      : ResumeDecision.reject("Declined.");
    return (await session.resume(error.interactionId, decision)).text;
  }
}

/** After a restart, or from another request: find what the session waits on. */
export async function resumeLater(agent: Agent): Promise<void> {
  const session = agent.session("user-7");
  const waiting = (await session.inspect()).instance?.suspendedInteraction;
  if (!waiting) return;
  console.log(waiting.kind, waiting.prompt, waiting.payload);
  const reply = await session.resume(waiting.interactionId, ResumeDecision.approve());
  console.log(reply.text);
}
```

- `ResumeDecision.edit({...})` approves with changed arguments; `ResumeDecision.answer([...])` and `ResumeDecision.approvePlan(mode)` answer dialogs and plans through `resume`.
- "Always allow": `const rule = await session.suggestRule(error.suspended)`, then, when it is not `null`, `await session.approveAlways(error.interactionId, rule)` approves and adds the rule (scope `RuleScope.CONVERSATION` by default).
- "Allow for this session" without a rule: `await session.approveForSession(error.interactionId)` grants the pending call's tool. The grant is in daemon memory only; a restart or a changed tool definition asks again. Needs protocol 0.17, else `BorrilProtocolError` (same for `utilityModel`).
- Dialog form: `error.suspended.dialog` has `title` and `questions` (options `approve`, `always`, `reject`); answer with `session.answer(id, [new DialogAnswer({ questionId: "decision", selected: ["reject"], text: "reason" })])`.
- `askUser: true`: the model asks multiple-choice questions; kind `"ask_user"`; answer with `DialogAnswer.choose(question.id, optionId)`. An answer never approves a tool call.
- `proposePlan: true` with `permissionMode: PermissionMode.PLAN`: kind `"plan_approval"`, the plan in the payload's `plan`; `await session.approvePlan(id, { mode: PermissionMode.ASK })`.
- Mode/permission matrix: `allow` always runs; read-only tools always run; mutating `ask_if_mutating` goes to the judge in `auto`, a person in `ask`, runs in `allow_all`; `ask` tools go to a person in every mode except `allow_all`. In `plan`, mutating calls are refused whatever the permission.
- While a turn is suspended, new messages queue behind it. The first valid answer wins.

## Host truth

Facts your app owns go with the turn; the model treats them as true and cannot change them. Borril sends only what changed since the last turn.

```ts
const reply = await agent.session("user-42").run("Can I still change my delivery address?", {
  hostTruth: { plan: "standard", open_orders: ["A-1042"] },
});
```

## Schedules and unsolicited replies

`timestamps` in `TimeSettings` defaults to `true`. Stamps show local time and update the date or zone when it changes. `idle` measures the gap since the previous finished reply, not the previous input. Gaps under a minute are omitted.

```ts
import { Agent, Proactive, TimeSettings } from "borril";

const assistant = new Agent({
  name: "assistant",
  model: "openai/gpt-6.3-astra",
  db: "assistant.db",
  instructions: "You are the user's personal assistant. Be brief.",
  time: new TimeSettings({
    scheduling: true, // the agent may schedule its own wake-ups
    timezone: "Europe/Berlin",
    proactive: new Proactive({
      every: "2h",
      instructions: "Act if one of the user's tasks is due within two hours.",
      activeHours: ["08:00", "21:00"],
    }),
  }),
});

// Replies to turns nobody is waiting on: schedules, proactive wakes.
assistant.onReply(async (reply) => {
  if (reply.outcome === "completed" && reply.text) {
    console.log(`[${reply.source} for ${reply.key}] ${reply.text}`); // push to the user here
  } else if (reply.outcome === "suspended") {
    console.log("needs approval:", reply.key, reply.interaction);
  }
});

await assistant.start(); // the process stays up until close(), so schedules fire
const session = assistant.session("user-42");
await session.schedule("Ask whether order A-1042 arrived.", { delay: "2d" });
await session.schedule("Send the weekly summary.", { every: "7d" });
await session.schedule("Wish a happy new year.", { at: new Date(2027, 0, 1, 9, 0) });
console.log(await session.schedules());
```

Schedules are durable and wake hibernated sessions, but they fire only while a daemon serves the database. A short-lived script that exits stops them; run the daemon as a service (see operations.md). A one-off schedule that comes due while the user is over the daily spend cap waits (rechecked at least hourly) and fires once the cap allows; a repeating one skips that firing.

## Skills, plugins, commands

```ts
import { Agent, Command, Plugin, Skill } from "borril";
import { lookUpOrder } from "./tools.ts";

const orders = new Plugin("orders", {
  tools: [lookUpOrder],
  instructions: "Look orders up before you answer questions about them.",
  description: "Reads the shop's orders.",
});
const tone = new Skill({
  name: "tone-of-voice",
  description: "How the shop talks to customers. Load it before writing to a customer.",
  instructions: "Write in plain English. Use the customer's first name once.",
});

const agent = new Agent({
  name: "support",
  model: "openai/gpt-6.3-astra",
  skills: ["./skills", tone], // a folder of <skill>/SKILL.md folders, or Skill objects
  plugins: [orders], // also: "./plugins/billing", "./x.wasm", new McpServer(...)
  commands: [Command.prompt("brief", "Answer in one sentence.")],
  db: "support.db",
});
```

- A skill folder holds `SKILL.md` with `name` and `description` frontmatter; the model loads it on demand. `pinnedSkills` puts skills in the prompt always.
- A plugin directory holds `plugin.ts` (or `.mts`, `.js`, `.mjs`, `.cjs`), whose exported tools it takes, `INSTRUCTIONS.md` and `skills/`. It runs as ordinary code: load only trusted plugins.
- `new McpServer("github", { url, headers, tools: { search_issues: "read", create_issue: "ask" } })` adds MCP tools.
- `await session.submit("/brief Can I return A-1042?")` runs slash commands from a typed line. `command({ name, description, params, run })` makes one that runs your code.
- Hooks: `agent.client.hook("before_tool", handler, { timeoutMs, onError })`; the handler returns `{ action: "allow" }`, `{ action: "deny", reason }`, `{ action: "edit_args", args }` or `{ action: "suspend", interaction }` (`before_tool` denies on error and when the handler returns nothing, by default). Register them before the agent starts; they also apply under `borril run` and `borril repl`. The other hooks are `before_provider_request`, `after_tool`, `on_yield`, `before_compact` and `after_compact`. A verifier gate is `agent.client.gate(agentName, "chat", handler)`.

## Connect to a shared daemon

In production run one `borrild` as a service and point the app at its socket. `db`, `sandbox` and `profile` then belong to the daemon's command line (`db`, `borrildBin`, `otelFile`, `sandbox`, `profile`, `daemonArgs` or `codingSecretPaths` together with `socket` or `client` throw `BorrilValueError`), and API keys must be in the daemon's environment.

```ts
import { Agent, BorrilClient } from "borril";
import { lookUpOrder } from "./tools.ts";

export const agent = new Agent({
  name: "support",
  model: "openai/gpt-6.3-astra",
  tools: [lookUpOrder],
  socket: process.env.BORRIL_SOCKET ?? "/run/borril/borril.sock",
});

/** A second process that sends messages but registers no tools. */
export async function worker(): Promise<void> {
  const client = BorrilClient.connectUds("/run/borril/borril.sock", { role: "client" });
  await client.connect();
  try {
    for await (const event of client.dispatchStream("support:user-42", "chat", "Any news on A-1042?")) {
      if (event.textDelta) process.stdout.write(event.textDelta);
    }
  } finally {
    await client.close();
  }
}
```

- The instance ID is `"<name>:<session key>"`. Port `"chat"` is the default.
- Only one host connection per daemon unless hosts join a pool; another host fails with RPC `-32005`. Use `role: "client"` (send, answer) or `role: "observer"` (read, watch). With `node:cluster`, either give every worker the same `new Agent({ ..., socket or address, pool: "web" })` (calls go to the member with the fewest in flight; a member with different tools, agents or hooks is refused with `-32005` naming the difference; a rolling deploy passes `client: BorrilClient.connectUds(path, { pool: "web", takeover: true })`), or keep the `Agent` in one process (the primary or a separate tool host) and let every worker open one `role: "client"` connection.
- Across containers or machines, the daemon runs with `--listen 0.0.0.0:7443 --tls-cert … --tls-key … --auth-token-file …`; the app passes `new Agent({ ..., address: "borrild:7443", authToken, tlsCaFile })` or uses `BorrilClient.connectTcp("borrild:7443", { role: "client", tlsCaFile })`. The token defaults to `BORRIL_AUTH_TOKEN`; a wrong one fails the handshake with `-32004`. `tcp://HOST:PORT` is plaintext, loopback only.
- The socket must belong to the app's own Unix user, or to the one named with `trustedDaemonUid`. The SDK checks the socket file's owner before and after connecting and refuses a directory where any user could replace the socket. It cannot see which user's process answers, so members of a group that can write the directory are trusted: keep that directory owner-only.
- `BorrilClient.connectUds(...)` and `attach(...)` return an unconnected client: call `await client.connect()`.
- `attach("support.db", { readOnly: true })` joins an app that owns a SQLite file (same user, same machine); `client.watch("support:user-42")` follows its events.

## Testing

```ts
import assert from "node:assert/strict";
import { test } from "node:test";
import { Agent, BorrilSuspendedError, ProviderSpec, ResumeDecision, s, tool } from "borril";

const refunds: string[] = [];

const orderStatus = tool({
  name: "order_status",
  description: "Look up the shipping status of an order.",
  params: { order_id: s.string() },
  run: ({ order_id }) => ({ order_id, status: "shipped" }),
});

const refundOrder = tool({
  name: "refund_order",
  description: "Refund an order in full.",
  params: { order_id: s.string() },
  permission: "ask",
  run: ({ order_id }) => {
    refunds.push(order_id);
    return `Refunded ${order_id}.`;
  },
});

const supportAgent = (provider: ProviderSpec) =>
  new Agent({ model: "openai/gpt-6.3-astra", tools: [orderStatus, refundOrder], provider });

test("looks up the order before answering", async (t) => {
  const model = ProviderSpec.scripted("openai", [
    [["order_status", { order_id: "A-1042" }]],
    "Order A-1042 has shipped.",
  ]);
  const agent = await supportAgent(model).start();
  t.after(() => agent.close());
  const calls: unknown[] = [];
  let last = "";
  for await (const event of agent.stream("Where is A-1042?", { session: "user-42" })) {
    if (event.type === "tool_call") calls.push([event.name, event.args]);
    last = event.type;
  }
  assert.deepEqual(calls, [["order_status", { order_id: "A-1042" }]]);
  assert.equal(last, "turn_completed");
});

test("a refund waits for approval", async (t) => {
  const model = ProviderSpec.scripted("openai", [
    [["refund_order", { order_id: "A-1042" }]],
    "Your refund is on its way.",
  ]);
  const agent = await supportAgent(model).start();
  t.after(() => agent.close());
  const session = agent.session("user-42");
  const error = await session.run("Please refund A-1042.").catch((reason: unknown) => reason);
  assert.ok(error instanceof BorrilSuspendedError);
  assert.equal(error.kind, "tool_approval");
  assert.deepEqual(refunds, []);
  await session.resume(error.interactionId, ResumeDecision.approve());
  assert.deepEqual(refunds, ["A-1042"]);
});
```

- Run with `node --test`. Close every started agent, or the test process does not exit.
- Each script entry is one model call: `"text"` answers, `[["tool", {...}], ...]` calls tools in parallel. A tool call needs two entries (the call, then the answer). When the script runs out the model answers with nothing.
- Use the agent's real provider id (`"openai"` for `openai/gpt-6.3-astra`). Keep the production agent definition and inject `provider` (or `providers: [...]` with `socket`).
- Tests need a `borrild` the SDK can find and no network. Persistence test: use a temp `db`, a `name`, close the agent, open a second `Agent` on the same file, check `await session.history()` or resume a stored suspension. Crash test: end the first agent's script with `ProviderSpec.CRASH` (kills the daemon at that model call; the run rejects), then run the same message with the same `idempotencyKey` on a second agent to get the recovered turn's outcome.

## API map

| Need | Name |
| --- | --- |
| Agent, session, stream | `Agent`, `Session`, `TurnStream`, `TurnReply`, `AgentReply` |
| Tools | `tool`, `Tool`, `ToolContext`, `ToolResult`, `ToolArgumentError`, `Permission`, `Concurrency`, `Trust` |
| Schemas | `s`, `Schema`, `Infer`, `inferToolParamsSchema` |
| Events | `AgentEvent`: `TextDelta`, `ReasoningDelta`, `ToolCall`, `ToolArgsDelta`, `ToolProgress`, `ToolResult`, `ToolJudged`, `CallUsage`, `Retrying`, `Compaction`, `FileSent`, `Suspended`, `TurnCompleted`, `TurnFailed`, `Gap`, `RawEvent` |
| Answers | `ResumeDecision`, `DialogAnswer`, `PermissionMode`, `Confirmation` |
| Errors | `BorrilError`, `BorrilSuspendedError`, `BorrilTurnError`, `BorrilRpcError`, `BorrilDailyLimitError`, `BorrilConfirmationRequired`, `BorrilConnectionLost`, `BorrilValueError`, `BorrilTimeoutError`, `BorrilPermissionError`, `BorrilNotFoundError` |
| Models | `ProviderSpec` (`.scripted`), `ReasoningEffort`, `ModelPricing`, `LongPromptPricing` |
| Time | `TimeSettings`, `Proactive`, `Duration`, `Schedule`, `Reply`, `ProactiveEvent` |
| Extensions | `Skill`, `Plugin`, `McpServer`, `WasmPlugin`, `Command`, `command`, `Sandbox`, `Subagent` |
| Limits | `Profile`, `UNLIMITED` |
| Low level | `BorrilClient`, `attach`, `TerminalPrinter`, `Logger` |

Full reference: https://borril.com/docs/reference/typescript
