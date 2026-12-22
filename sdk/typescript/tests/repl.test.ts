import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { type TestContext, test } from "node:test";
import { Agent, type AgentOptions } from "../src/agent.ts";
import type { Suspended } from "../src/events.ts";
import { Repl } from "../src/repl.ts";
import { s } from "../src/schema.ts";
import { tool } from "../src/tools.ts";
import { ProviderSpec, ResumeDecision } from "../src/types.ts";
import { BORRILD_BIN, mockModel, type Reply, textReply, toolUse } from "./cli-support.ts";

const MODEL = "anthropic_mock/claude-sonnet-4-5";
const COLOUR = {
  title: "Pick",
  questions: [{ text: "Which colour?", options: [{ label: "Red" }, { label: "Blue" }] }],
};

function feed(lines: string[]) {
  const prompts: string[] = [];
  const inputFn = (prompt: string) => {
    prompts.push(prompt);
    return lines.shift() ?? null;
  };
  return { prompts, inputFn };
}

function output() {
  const chunks: string[] = [];
  return { out: { write: (text: string) => chunks.push(text) }, text: () => chunks.join("") };
}

async function mockAgent(t: TestContext, replies: Reply[], options: Partial<AgentOptions> = {}) {
  const model = await mockModel(t, replies);
  const agent = await new Agent({
    model: MODEL,
    instructions: "Be concise.",
    provider: new ProviderSpec({
      id: "anthropic_mock",
      kind: "anthropic",
      baseUrl: model.url,
      apiKey: "sk-mock",
    }),
    borrildBin: BORRILD_BIN,
    ...options,
  }).start();
  t.after(() => agent.close());
  return { agent, bodies: model.bodies };
}

async function askingAgent(t: TestContext) {
  const agent = await new Agent({
    model: "anthropic/claude-sonnet-5-5",
    provider: ProviderSpec.scripted("anthropic", [[["ask_user", COLOUR]], "Blue it is."]),
    askUser: true,
    borrildBin: BORRILD_BIN,
  }).start();
  t.after(() => agent.close());
  return agent;
}

function deleteNote(deleted: string[], approval: boolean) {
  return tool({
    name: "delete_note",
    description: "Delete a note by title.",
    params: { title: s.string() },
    approval,
    run: ({ title }) => {
      deleted.push(title);
      return { deleted: title };
    },
  });
}

const getWeather = tool({
  name: "get_weather",
  description: "Get the weather for a city.",
  params: { city: s.string() },
  run: ({ city }) => ({ city, temp_c: -3 }),
});

test("approves a tool and runs commands", async (t) => {
  const deleted: string[] = [];
  const { agent, bodies } = await mockAgent(
    t,
    [toolUse("toolu_d1", "delete_note", { title: "groceries" }), textReply("Deleted groceries.")],
    { tools: [deleteNote(deleted, true)] },
  );
  const { inputFn, prompts } = feed(["delete my groceries note", "y", "/usage", "/new", "/nope"]);
  const { out, text } = output();
  await new Repl(agent, { session: "r1", out, inputFn }).run();

  assert.deepEqual(deleted, ["groceries"]);
  assert.ok(text().includes("session r1"));
  assert.ok(text().includes("tools: delete_note"));
  assert.ok(text().includes('⏸ Allow delete_note(title="groceries")?'));
  assert.equal(text().split('→ delete_note(title="groceries")').length, 2);
  assert.ok(text().includes('  ← {"deleted": "groceries"}'));
  assert.ok(text().includes("Deleted groceries."));
  assert.match(text(), /1 turn\(s\) · 110 in · 15 out/);
  assert.match(text(), /new session repl-[0-9a-f]{8}/);
  assert.ok(text().includes("unknown command /nope"));
  assert.ok(prompts.some((prompt) => prompt.startsWith("approve?")));
  assert.equal(bodies.length, 2);
});

test("undo and redo report turns and the effects that stay", async (t) => {
  const { agent, bodies } = await mockAgent(
    t,
    [
      toolUse("toolu_u1", "delete_note", { title: "milk" }),
      textReply("Deleted milk."),
      textReply("Fresh start."),
    ],
    { tools: [deleteNote([], false)] },
  );
  const { inputFn } = feed([
    "delete milk",
    "/undo 5",
    "/undo x",
    "/undo",
    "/redo",
    "/redo",
    "/undo",
    "hello again",
  ]);
  const { out, text } = output();
  await new Repl(agent, { session: "u1", out, inputFn }).run();

  assert.ok(text().includes("cannot undo: asked to undo 5 turns but 1 can be undone"), text());
  assert.ok(text().includes("usage: /undo [n]"));
  assert.equal(text().split("undid 1 turn").length, 3);
  assert.equal(text().split("delete_note ran and is not undone").length, 3);
  assert.ok(text().includes("redid 1 turn"));
  assert.ok(text().includes("cannot redo: nothing to redo"));
  assert.ok(text().includes("Fresh start."));
  assert.ok(!JSON.stringify(bodies.at(-1)).includes("delete milk"));
});

test("switches the model keeping history, and shows it", async (t) => {
  const { agent, bodies } = await mockAgent(
    t,
    [
      toolUse("toolu_m1", "get_weather", { city: "Oslo" }),
      textReply("Oslo is cold."),
      textReply("Still cold, says the bigger model."),
    ],
    { tools: [getWeather], switchableModels: ["anthropic_mock/claude-opus-4-5"] },
  );
  const { inputFn } = feed([
    "/model",
    "weather in Oslo?",
    "/model nope/x",
    "/model anthropic_mock/claude-opus-4-5 loud",
    "/model a b c",
    "/model anthropic_mock/claude-opus-4-5",
    "are you sure?",
    "/history",
    "/history 1",
    "/history 0",
    "/new",
    "/history",
  ]);
  const { out, text } = output();
  await new Repl(agent, { session: "m1", out, inputFn }).run();
  const status = await agent.session("m1").modelStatus();

  assert.equal(status.current.model, "claude-opus-4-5");
  assert.equal(status.overridden, true);
  assert.ok(text().includes("model anthropic_mock/claude-sonnet-4-5\n"));
  assert.ok(text().includes("  ▸ anthropic_mock/claude-sonnet-4-5"));
  assert.ok(text().includes("    anthropic_mock/claude-opus-4-5"));
  assert.ok(text().includes("cannot switch to nope/x"));
  assert.ok(text().includes("switchable"));
  assert.ok(text().includes("unknown reasoning effort 'loud'; expected one of none, low"));
  assert.ok(text().includes("usage: /model [NAME [effort]]"));
  assert.ok(text().includes("model anthropic_mock/claude-opus-4-5 from the next turn"));
  assert.equal(bodies[1]?.model, "claude-sonnet-4-5");
  assert.equal(bodies[2]?.model, "claude-opus-4-5");
  assert.ok(JSON.stringify(bodies[2]).includes("weather in Oslo?"));
  assert.ok(
    text().includes(
      "> weather in Oslo?\n" +
        '→ get_weather(city="Oslo")\n' +
        '  ← {"city": "Oslo", "temp_c": -3}\n' +
        "Oslo is cold.\n" +
        "\n" +
        "> are you sure?\n" +
        "Still cold, says the bigger model.\n" +
        "Still cold, says the bigger model.\n" +
        "new session repl-",
    ),
    text(),
  );
  assert.ok(text().trimEnd().endsWith("no history yet"));
});

test("a rejection and its reason reach the model", async (t) => {
  const deleted: string[] = [];
  const { agent, bodies } = await mockAgent(
    t,
    [toolUse("toolu_d2", "delete_note", { title: "taxes" }), textReply("Okay, I kept it.")],
    { tools: [deleteNote(deleted, true)] },
  );
  const { inputFn } = feed(["delete taxes", "n", "I still need it"]);
  const { out, text } = output();
  const repl = new Repl(agent, { out, inputFn });
  await repl.run();

  assert.deepEqual(deleted, []);
  assert.equal(repl.turns, 1);
  assert.ok(text().includes("Okay, I kept it."));
  assert.ok(JSON.stringify(bodies.at(-1)).includes("I still need it"));
});

test("runs a tool with the arguments the person edited", async (t) => {
  const deleted: string[] = [];
  const { agent } = await mockAgent(
    t,
    [toolUse("toolu_e1", "delete_note", { title: "taxes" }), textReply("Done.")],
    { tools: [deleteNote(deleted, true)] },
  );
  const { inputFn } = feed(["delete taxes", "maybe", "e", "{nope", "e", '{"title": "spam"}']);
  const { out, text } = output();
  await new Repl(agent, { out, inputFn }).run();

  assert.deepEqual(deleted, ["spam"]);
  assert.ok(text().includes("answer y, n or e"));
  assert.ok(text().includes("invalid JSON: "));
});

test("answers a question and survives a refused answer", async (t) => {
  const agent = await askingAgent(t);
  const { inputFn, prompts } = feed(["hi", "9", "2"]);
  const { out, text } = output();
  const repl = new Repl(agent, { session: "q1", out, inputFn });
  const answer = repl._decide.bind(repl);
  const decisions = [ResumeDecision.approve()];
  repl._decide = async (suspended: Suspended) => decisions.shift() ?? answer(suspended);
  await repl.run();

  assert.ok(text().includes("it can't be approved"), text());
  assert.ok(text().includes("Which colour?"));
  assert.ok(text().includes("2. Blue"));
  assert.ok(text().includes("choose one of the numbers shown"));
  assert.ok(text().includes("Blue it is."));
  assert.ok(!prompts.some((prompt) => prompt.startsWith("approve?")));
});

test("refuses digits that are not plain decimals", async (t) => {
  const agent = await askingAgent(t);
  const { inputFn } = feed(["/history ²", "/undo ²", "/redo ³", "hi", "²", "①", "2"]);
  const { out, text } = output();
  await new Repl(agent, { session: "sup1", out, inputFn }).run();

  assert.ok(text().includes("usage: /history [n]"));
  assert.ok(text().includes("usage: /undo [n]"));
  assert.ok(text().includes("usage: /redo"));
  assert.ok(text().split("choose one of the numbers shown").length > 2);
  assert.ok(text().includes("Blue it is."));
});

test("a failed turn is shown, counted and does not end the chat", async (t) => {
  const { agent } = await mockAgent(t, [
    { status: 400, body: { error: { type: "invalid_request_error", message: "bad" } } },
    textReply("Better."),
  ]);
  const { inputFn } = feed(["one", "two\\", "lines"]);
  const { out, text } = output();
  const repl = new Repl(agent, { out, inputFn });
  await repl.run();

  assert.match(text(), /error \(\w+\): /);
  assert.ok(text().includes("Better."));
  assert.equal(repl.turns, 2);
});

test("an interrupt cancels the running turn and keeps the chat", async (t) => {
  let started = () => {};
  const running = new Promise<void>((resolve) => {
    started = resolve;
  });
  const wait = tool({
    name: "wait",
    description: "Waits until it is cancelled.",
    run: (_args, { signal }) => {
      started();
      return new Promise((_resolve, reject) => {
        signal.addEventListener("abort", () => reject(signal.reason), { once: true });
      });
    },
  });
  const { agent } = await mockAgent(t, [toolUse("toolu_w1", "wait", {}), textReply("Back.")], {
    tools: [wait],
  });
  const { inputFn } = feed(["wait for it", "still there?"]);
  const { out, text } = output();
  const chat = new Repl(agent, { out, inputFn }).run();
  await running;
  process.emit("SIGINT");
  await chat;

  assert.ok(text().includes("interrupted\n"), text());
  assert.ok(text().includes("Back."), text());
  assert.equal(process.listenerCount("SIGINT"), 0);
});

function pipedChat(t: TestContext) {
  const script = `
    import { Agent } from ${JSON.stringify(new URL("../src/agent.ts", import.meta.url).href)};
    import { ProviderSpec } from ${JSON.stringify(new URL("../src/types.ts", import.meta.url).href)};
    const agent = new Agent({
      model: "anthropic/claude-sonnet-5-5",
      provider: ProviderSpec.scripted("anthropic", ["First.", "Second."]),
    });
    await agent.repl({ session: "piped" });
    console.log("after the chat");
  `;
  const child = spawn(process.execPath, ["--input-type=module", "-e", script], {
    stdio: ["pipe", "pipe", "inherit"],
    env: { ...process.env, NO_COLOR: "1", BORRILD_BIN },
  });
  t.after(() => child.kill("SIGKILL"));
  return child;
}

test("Ctrl-C at a prompt that reads a pipe exits with input left open", async (t) => {
  const child = pipedChat(t);
  let text = "";
  child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
    if (!text.includes("\n> ") && (text + chunk).includes("\n> ")) child.kill("SIGINT");
    text += chunk;
  });
  const [status] = await once(child, "exit", { signal: AbortSignal.timeout(20_000) });
  assert.equal(status, 0, text);
  assert.ok(text.endsWith("after the chat\n"), text);
});

test("reads piped lines that arrive together, and exits with input left open", async (t) => {
  const child = pipedChat(t);
  let text = "";
  child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
    text += chunk;
  });
  child.stdin.write("one\ntwo\n/usage\n/exit\nnever read\n");
  const [status] = await once(child, "exit");
  assert.equal(status, 0, text);
  assert.ok(text.includes("First.") && text.includes("Second."), text);
  assert.ok(text.includes("2 turn(s)"), text);
  assert.ok(text.endsWith("after the chat\n"), text);
});
