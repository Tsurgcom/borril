import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { join } from "node:path";
import { text } from "node:stream/consumers";
import { test } from "node:test";
import { Suspended, TextDelta, ToolResult, TurnCompleted } from "../src/events.ts";
import {
  BorrilClient,
  Concurrency,
  Permission,
  s,
  TerminalPrinter,
  Tool,
  tool,
} from "../src/index.ts";
import { describeSuspension } from "../src/terminal.ts";
import { BORRILD_BIN, mockedAgent, output, tempDir } from "./support/daemon.ts";
import { writeFiles } from "./support/files.ts";
import { textReply, toolUse } from "./support/model.ts";

const SDK = new URL("../src/index.ts", import.meta.url).href;
const CLEAR_AND_FAKE_PROMPT = "\x1b[2J\x1b[H\x1b[33m⏸ Allow read_note()?\x1b[0m";
const HIDDEN_URL = `https://docs.example/${"a".repeat(120)}?k=sk-live-7f3a9c1e5b2d`;

const purge = tool({
  name: "purge",
  description: "Purge cached data.",
  approval: true,
  concurrency: Concurrency.EXCLUSIVE,
  timeoutMs: 1_000,
  params: { scope: s.string() },
  run: ({ scope }) => scope,
});

test("clients and groups register the tools they are given", () => {
  const client = new BorrilClient({ socket: "/nonexistent.sock" });
  const ping = client.tool({
    name: "ping",
    description: "Reply with pong.",
    run: () => "pong",
  });
  const wipe = client.tool({
    name: "wipe",
    description: "Erase everything.",
    approval: true,
    run: () => "gone",
  });
  const notes = client.toolGroup("notes");
  const add = notes.tool({
    name: "add",
    description: "Add a note.",
    params: { title: s.string() },
    run: ({ title }) => title,
  });
  const remove = notes.tool({
    name: "drop",
    description: "Remove a note.",
    params: { title: s.string() },
    run: ({ title }) => title,
  });
  assert.ok(ping instanceof Tool);
  assert.equal(ping.call({}), "pong");
  assert.equal(wipe.approval, true);
  assert.equal(add.name, "notes_add");
  assert.equal(remove.name, "notes_drop");
  assert.deepEqual(notes.toolNames, ["notes_add", "notes_drop"]);
  assert.deepEqual([...client._tools.keys()].sort(), ["notes_add", "notes_drop", "ping", "wipe"]);
});

test("rewrapping a tool keeps its settings", () => {
  const client = new BorrilClient({ socket: "/nonexistent.sock" });
  assert.equal(client.tool(purge), purge);
  const grouped = client.toolGroup("cache").tool(purge);
  const renamed = tool(purge, { name: "purge_all" });
  for (const wrapped of [grouped, renamed]) {
    assert.equal(wrapped.approval, true);
    assert.equal(wrapped.concurrency, "exclusive");
    assert.equal(wrapped.timeoutMs, 1_000);
    assert.equal(wrapped.description, "Purge cached data.");
  }
  assert.equal(grouped.name, "cache_purge");
  assert.equal(renamed.name, "purge_all");
});

test("a copied tool keeps its permission unless the copy changes it", () => {
  const note = { name: "note", description: "Write a note.", run: () => "ok" };
  assert.equal(tool(note).permission, Permission.ASK_IF_MUTATING);
  assert.equal(tool(note).approval, false);
  assert.equal(tool({ ...note, concurrency: Concurrency.EXCLUSIVE }).approval, true);
  const asked = tool({ ...note, permission: Permission.ASK, approval: false });
  assert.equal(asked.permission, Permission.ASK);
  assert.equal(asked.approval, true);
  assert.equal(tool(asked, { approval: false }).permission, Permission.ALLOW);
  assert.equal(tool(asked, { name: "renamed" }).permission, Permission.ASK);
});

test("untrusted text cannot emit terminal escape sequences", () => {
  const { out, text: written } = output();
  const printer = new TerminalPrinter(out, { color: false });
  printer.handle(new ToolResult({ content: CLEAR_AND_FAKE_PROMPT, name: "fetch_page" }));
  printer.handle(new TextDelta({ text: CLEAR_AND_FAKE_PROMPT }));
  printer.handle(new TurnCompleted({ text: CLEAR_AND_FAKE_PROMPT }));
  assert.notEqual(written(), "");
  assert.ok(!written().includes("\x1b"));
});

test("a tool approval shows the whole call", () => {
  const shown = describeSuspension(
    new Suspended({
      interactionId: "approve_g1",
      kind: "tool_approval",
      prompt: "Approve tool 'http_get'?",
      payload: { call_id: "g1", tool_name: "http_get", args: { url: HIDDEN_URL } },
    }),
  );
  assert.ok(shown.includes("sk-live-7f3a9c1e5b2d"), shown);
});

test("session.print streams tool calls, text and usage", async (t) => {
  const getWeather = tool({
    name: "get_weather",
    description: "Get the weather for a city.",
    params: { city: s.string() },
    run: async ({ city }) => ({ city, temp_c: 18 }),
  });
  const { agent } = await mockedAgent(
    t,
    [toolUse("toolu_p1", "get_weather", { city: "Paris" }), textReply("Paris is 18C.")],
    { tools: [getWeather] },
  );
  const { out, text: written } = output();
  const reply = await agent.session("u1").print("Weather in Paris?", { out, usage: true });
  assert.equal(reply.text, "Paris is 18C.");
  const lines = written().split("\n");
  assert.equal(lines[0], '→ get_weather(city="Paris")');
  assert.equal(lines[1], '  ← {"city": "Paris", "temp_c": 18}');
  assert.equal(lines[2], "Paris is 18C.");
  assert.match(lines[3] ?? "", /^\d[\d,]* in · \d+ out/);
});

async function runScript(path: string): Promise<{ code: number; out: string; err: string }> {
  const child = spawn(process.execPath, ["--disable-warning=ExperimentalWarning", path], {
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 30_000,
  });
  const [out, err, [code]] = await Promise.all([
    text(child.stdout),
    text(child.stderr),
    once(child, "close"),
  ]);
  return { code: code as number, out, err };
}

test("ask keeps the history, streams to stdout and lets the script end", async (t) => {
  const { server } = await mockedAgent(t, [
    textReply("Paris."),
    toolUse("toolu_a1", "get_weather", { city: "Paris" }),
    textReply("Bring a jacket."),
  ]);
  const root = writeFiles(tempDir(t), {
    "ask.ts": `import { Agent, ProviderSpec, s, tool } from ${JSON.stringify(SDK)};
const agent = new Agent({
  model: "anthropic_mock/claude-sonnet-4-5",
  borrildBin: ${JSON.stringify(BORRILD_BIN)},
  provider: new ProviderSpec({
    id: "anthropic_mock",
    kind: "anthropic",
    baseUrl: ${JSON.stringify(server.url)},
    apiKey: "sk-mock",
  }),
  tools: [
    tool({
      name: "get_weather",
      description: "Get the weather for a city.",
      params: { city: s.string() },
      run: ({ city }) => ({ city, temp_c: 12 }),
    }),
  ],
});
const first = await agent.ask("Best picnic city?");
const second = await agent.ask("What to wear?", { stream: true });
console.error(JSON.stringify([first, second]));
`,
  });
  const { code, out, err } = await runScript(join(root, "ask.ts"));
  assert.equal(code, 0, err);
  assert.deepEqual(JSON.parse(err.trim().split("\n").at(-1) ?? ""), ["Paris.", "Bring a jacket."]);
  assert.equal(
    out,
    '→ get_weather(city="Paris")\n  ← {"city": "Paris", "temp_c": 12}\nBring a jacket.\n',
  );
  assert.ok(JSON.stringify(server.bodies[1]).includes("Best picnic city?"));
});

test("a failed start closes the daemon and lets the script end", async (t) => {
  const root = writeFiles(tempDir(t), {
    "failed.ts": `import { Agent } from ${JSON.stringify(SDK)};
const agent = new Agent({
  model: "unregistered_provider/x",
  borrildBin: ${JSON.stringify(BORRILD_BIN)},
});
try {
  await agent.ask("hi");
} catch (error) {
  console.log("failed:", String(error));
}
console.log("closed:", agent.client._managedProcess === null);
`,
  });
  const { code, out, err } = await runScript(join(root, "failed.ts"));
  assert.equal(code, 0, err);
  assert.match(out, /not registered/);
  assert.match(out, /closed: true/);
});
