# borril

TypeScript and JavaScript SDK for [Borril](https://borril.com), an open-source runtime for durable AI agents. Define agents, models, and typed tools in code while the `borrild` daemon handles the conversation loop and persists state across restarts. Full parity with the Python SDK, zero runtime dependencies, and JSDoc types for plain JavaScript.

Requires Node.js 22.18+ on Linux or macOS. *Borril is in beta, so APIs may still change before 1.0.*

## Install

The package isn't on npm yet. Build it from a checkout of this repository (requires Rust for the daemon):

```sh
cargo build --bin borrild --bin borril
cd sdk/typescript
npm ci
npm run build
```

Then add it to your project with `npm install /path/to/borril/sdk/typescript`, and run `npm pkg set type=module` there so that Node reads your files as ES modules. In a checkout the SDK finds the daemon in `target/`; elsewhere set `BORRILD_BIN`, or put `borrild` on `PATH`.

## Quickstart

```ts
import { Agent, s, tool } from "borril";

const getWeather = tool({
  name: "get_weather",
  description: "Gets the current weather for a city.",
  params: { city: s.string("City name, such as Paris.") },
  run: ({ city }) => ({ city, condition: "sunny", degrees: 21 }),
});

const agent = new Agent({
  model: "openai/gpt-6.3-astra",
  instructions: "Check the weather before you answer.",
  tools: [getWeather],
});

console.log(await agent.ask("Do I need a coat in Paris?"));
await agent.close();
```

`params` is the tool's schema: the model sees it as JSON Schema, and `run` gets checked, typed arguments. A Zod, Valibot or ArkType schema works there too. Node runs the file directly, with the provider's key in the environment:

```sh
export OPENAI_API_KEY=sk-...
node agent.ts
```

### JavaScript

The same code is JavaScript. Add `// @ts-check` for type checking in your editor:

```js
// @ts-check
import { Agent } from "borril";

const agent = await new Agent({ model: "openai/gpt-6.3-astra" }).start();
const session = agent.session("user-42");

for await (const event of session.stream("Plan my week.")) {
  if (event.type === "text_delta") process.stdout.write(event.text);
}
await agent.close();
```

The SDK is an ES module. `require("borril")` works too.

## Differences from Python

| Python | TypeScript |
| --- | --- |
| `max_turn_spend_usd=1`, `session.set_timezone(...)` | `maxTurnSpendUsd: 1`, `session.setTimezone(...)`; keyword arguments are one options object |
| `@tool` reads the signature and docstring | `tool({ name, description, params, run })` states them |
| `@client.hook(...)`, `@client.gate(...)`, `@command` | `client.hook(name, handler)`, `client.gate(...)`, `command({ ... })` |
| `rpc_timeout=30.0`, in seconds | `rpcTimeoutMs: 30_000`; a plain number is always milliseconds |
| `timedelta(hours=2)`, `datetime` | `"2h"` or milliseconds, `Date` |
| `async with agent:` | `await agent.start()` and `await agent.close()`; `await using` works from Node.js 24 |
| `agent.ask(...)` and `agent.repl()` block | Both return a promise |
| `isinstance(event, TextDelta)` | `event.type === "text_delta"`, or `instanceof` |
| `ValueError`, `TimeoutError`, `PermissionError` | `BorrilValueError`, `BorrilTimeoutError`, `BorrilPermissionError`, all of them `BorrilError` |
| Cancelling the task cancels the turn | `signal`, an `AbortSignal`; a tool gets one as `ctx.signal` |
| `trusted_daemon_uid` checks the connected peer | `trustedDaemonUid` checks the owner of the socket file, since Node cannot ask for the peer |

`npm run build` is not needed to work on the SDK itself: Node runs `src/` as it is. `node scripts/check-parity.ts` compares the two SDKs' public APIs, and `scripts/parity-exceptions.json` lists the intentional differences.

## Examples

[`examples/`](https://github.com/tsurgcom/borril/tree/master/sdk/typescript/examples) includes runnable agents, from a single-tool demo to a sandboxed coding agent and an authenticated web gateway. They import `borril`, so run `npm run build` first. This one needs no API key:

```sh
node examples/00-minimal-agent.ts
```

The guides at [borril.com/docs](https://borril.com/docs) explain sessions, permissions, schedules and the daemon.

## License

MIT
