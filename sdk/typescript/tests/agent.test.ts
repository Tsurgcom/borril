import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { test } from "node:test";
import { inspect } from "node:util";
import * as z from "zod";
import { slugify } from "../src/agent.ts";
import * as borril from "../src/index.ts";
import {
  Agent,
  type AgentOptions,
  BorrilClient,
  BorrilOutputError,
  BorrilRpcError,
  BorrilValueError,
  Cost,
  type Infer,
  McpServer,
  PermissionMode,
  Plugin,
  ProviderSpec,
  ResumeDecision,
  RuleScope,
  type Session,
  StreamMode,
  s,
  TurnReply,
  tool,
  Usage,
} from "../src/index.ts";

const BORRILD = resolve(import.meta.dirname, "../../../target/debug/borrild");
const SOCKET = "/run/borril-test/none.sock";

type Sent = { method: string; params: Record<string, unknown> };

function offline<Output = unknown>(
  options: Partial<AgentOptions<Output>> = {},
  answer: (sent: Sent) => unknown = () => ({}),
): { agent: Agent<Output>; sent: Sent[] } {
  const agent = new Agent<Output>({
    model: "scripted/x",
    name: "lead",
    socket: SOCKET,
    ...options,
  });
  const sent: Sent[] = [];
  agent.client._rpc = async (method, params) => {
    const call = { method, params };
    sent.push(call);
    return answer(call) as Record<string, unknown>;
  };
  return { agent, sent };
}

function reply(output: unknown): TurnReply {
  return new TurnReply({
    text: JSON.stringify(output),
    output,
    usage: new Usage(),
    cost: new Cost(),
    turnId: "turn_1",
    instanceId: "lead:u",
  });
}

test("slugify turns any text into an agent name", () => {
  assert.equal(slugify(" my agent.v2 "), "my_agent_v2");
  assert.equal(slugify("客服"), "agent");
  assert.equal(slugify("__ok-1__"), "ok-1");
});

test("durable agents need a name and in-memory ones default to agent", () => {
  const plain = new Agent({ model: "m/x", borrildBin: BORRILD });
  assert.equal(plain.templateId, "agent");
  assert.equal(plain._named, false);
  assert.equal(plain.session("u").instanceId, "agent:u");
  assert.equal(plain.session().key, "default");
  const shared = BorrilClient.connectUds(SOCKET);
  for (const where of [{ db: "app.db" }, { socket: SOCKET }, { client: shared }]) {
    assert.throws(() => new Agent({ model: "m/x", ...where }), {
      name: "BorrilValueError",
      message: /pass name/,
    });
  }
  const named = new Agent({
    model: "m/x",
    name: "Help-Desk_2",
    db: "app.db",
    borrildBin: BORRILD,
  });
  assert.equal(named.templateId, "Help-Desk_2");
  assert.equal(named._named, true);
  for (const name of ["客服", "é", "support/bot", "support bot", "a:b", "", "a\n"]) {
    assert.throws(() => new Agent({ model: "m/x", name, socket: SOCKET }), {
      name: "BorrilValueError",
      message: /invalid agent name/,
    });
  }
});

test("a shared daemon refuses the options of a private one", () => {
  const shared = BorrilClient.connectUds(SOCKET);
  const privateOptions: Partial<AgentOptions>[] = [
    { db: "app.db" },
    { borrildBin: "/nonexistent" },
    { otelFile: "spans.jsonl" },
    { sandbox: new borril.Sandbox() },
    { daemonArgs: ["--no-sandbox"] },
    { codingSecretPaths: ["secrets/**"] },
    { profile: "production" },
  ];
  for (const where of [{ socket: SOCKET }, { client: shared }]) {
    for (const option of privateOptions) {
      assert.throws(() => new Agent({ model: "m/x", name: "s", ...where, ...option }), {
        name: "BorrilValueError",
        message: /configure the daemon/,
      });
    }
    new Agent({ model: "m/x", name: "s", db: ":memory:", daemonArgs: [], ...where });
  }
});

test("settings are checked before a daemon starts", () => {
  const make = (options: object) => () =>
    new Agent({ model: "m/x", borrildBin: BORRILD, ...options });
  assert.throws(make({ codingSecretPaths: "secrets/**" }), TypeError);
  assert.throws(make({ codingSecretPaths: [1] }), TypeError);
  assert.throws(make({ codingSecretPaths: [""] }), BorrilValueError);
  assert.throws(make({ basePrompt: "short" }), BorrilValueError);
  assert.throws(make({ environment: "minimal" }), BorrilValueError);
  assert.throws(make({ profile: "staging" }), BorrilValueError);
  assert.throws(make({ tools: [{ name: "broken" }] }), TypeError);
  assert.throws(make({ skills: "/nonexistent/skill" }), BorrilValueError);
  assert.throws(make({ outputSchema: { "~standard": { validate: () => ({}) } } }), TypeError);
});

test("plugin entries that need no files are checked in the constructor", () => {
  const files = new McpServer("files", { command: "files-mcp", tools: { read: "read" } });
  const notes = new Plugin("notes");
  const { agent } = offline({ plugins: ["sandbox", files, notes, "./later"] });
  assert.deepEqual(agent.plugins, ["sandbox", files, notes]);
  assert.deepEqual(offline({ plugins: "sandbox" }).agent.plugins, ["sandbox"]);
  assert.throws(() => offline({ plugins: ["sandbox", "sandbox"] }), /listed more than once/);
  assert.throws(() => offline({ plugins: [notes, notes] }), /listed more than once/);
  assert.throws(() => offline({ plugins: [42 as unknown as string] }), TypeError);
});

test("defaults are those of the Python SDK, and null turns a setting off", () => {
  const { agent } = offline();
  assert.equal(agent.compactAtTokens, 128_000);
  assert.equal(agent.maxContextTokens, 400_000);
  assert.equal(agent.idleEvictMs, 30_000);
  assert.equal(agent.portId, "chat");
  assert.equal(agent.streamMode, StreamMode.LIVE_TEXT);
  assert.equal(offline({ compactAtTokens: null }).agent.compactAtTokens, null);
});

test("subagents take agents and names", () => {
  const { agent: researcher } = offline({ name: "researcher" });
  const { agent } = offline({ subagents: [researcher, "writer"] });
  assert.deepEqual(agent.subagents, ["researcher", "writer"]);
});

test("cancel takes the subagents by default", async () => {
  const { agent, sent } = offline({}, () => ({ status: "cancelling" }));
  await agent.session("alice").cancel();
  await agent.client.cancel("lead:alice");
  await agent.session("alice").cancel({ scope: "turn" });
  assert.deepEqual(
    sent.map((call) => call.params.scope),
    ["tree", "tree", "turn"],
  );
});

test("a subagent answer refuses a session grant", async () => {
  const { agent, sent } = offline();
  await assert.rejects(
    agent.session("alice").answerSubagent("sub_1", "int_1", ResumeDecision.approveForSession()),
    BorrilValueError,
  );
  assert.deepEqual(sent, []);
});

test("approveAlways removes the rule again only when this call added it", async () => {
  for (const added of [true, false]) {
    const { agent, sent } = offline({}, ({ method }) => {
      if (method === "instance.resume") throw new BorrilRpcError(-32012, "not pending");
      return { added, removed: true };
    });
    await assert.rejects(agent.session("u").approveAlways("int_1", "write=allow"), {
      name: "BorrilRpcError",
      code: -32012,
    });
    const methods = sent.map((call) => call.method);
    assert.equal(methods.filter((method) => method.includes("remove")).length, added ? 1 : 0);
  }
});

test("approveAlways leaves no rule behind when its signal is aborted", async () => {
  const reason = new Error("page closed");
  const before = offline();
  await assert.rejects(
    before.agent
      .session("u")
      .approveAlways("int_1", "write=allow", { signal: AbortSignal.abort(reason) }),
    reason,
  );
  assert.deepEqual(before.sent, []);
  for (const added of [true, false]) {
    const controller = new AbortController();
    const { agent, sent } = offline({}, () => {
      controller.abort(reason);
      return { added, removed: true };
    });
    const { signal } = controller;
    await assert.rejects(
      agent.session("u").approveAlways("int_1", "write=allow", { signal }),
      reason,
    );
    const methods = sent.map((call) => call.method);
    assert.equal(methods.length, added ? 2 : 1);
    assert.equal(methods.filter((method) => method.includes("remove")).length, added ? 1 : 0);
  }
});

test("a stream cancelled before its first event never starts the turn", async () => {
  const { agent, sent } = offline();
  const stream = agent.session("u").stream("hi");
  await stream.cancel();
  assert.deepEqual(await stream.next(), { done: true, value: undefined });
  assert.deepEqual(sent, []);
});

test("a stream cancelled while the time zone is set never starts the turn", async () => {
  const zone = Promise.withResolvers<object>();
  const { agent, sent } = offline({}, () => zone.promise);
  const stream = agent.session("u", { timezone: "UTC" }).stream("hi");
  const next = stream.next();
  const cancelled = stream.cancel();
  zone.resolve({ timezone: "UTC" });
  await cancelled;
  assert.deepEqual(await next, { done: true, value: undefined });
  assert.equal(stream.turnId, null);
  assert.deepEqual(
    sent.map((call) => call.method),
    ["instance.set_timezone"],
  );
});

test("rules default to the conversation", async () => {
  const { agent, sent } = offline({}, () => ({ added: true }));
  await agent.session("u").addPermissionRule("write=ask");
  await agent.session("u").addPermissionRule("write=ask", { scope: RuleScope.DEVELOPER });
  assert.deepEqual(
    sent.map((call) => call.params.scope),
    ["conversation", "developer"],
  );
});

test("a turn whose signal is already aborted never starts", async () => {
  const { agent, sent } = offline();
  const reason = new Error("too late");
  const signal = AbortSignal.abort(reason);
  await assert.rejects(agent.run("hi", { signal }), reason);
  await assert.rejects(agent.session().submit("/compact", { signal }), reason);
  const stream = agent.stream("hi", { signal });
  await assert.rejects(stream.next(), reason);
  await assert.rejects(stream.next(), reason);
  assert.deepEqual(sent, []);
});

test("a stream that never started closes without a request", async () => {
  const { agent, sent } = offline();
  const stream = agent.stream("hi");
  await stream.close();
  await stream.close();
  assert.deepEqual(await stream.next(), { done: true, value: undefined });
  assert.equal(await stream.start(), stream);
  assert.deepEqual(sent, []);
});

test("a refused turn rejects once and ends the stream", async () => {
  const { agent } = offline({}, () => {
    throw new BorrilRpcError(-32000, "no such agent");
  });
  const stream = agent.stream("hi");
  await assert.rejects(stream.next(), { name: "BorrilRpcError" });
  assert.deepEqual(await stream.next(), { done: true, value: undefined });
});

test("an output schema types and checks the reply", async () => {
  const City = s.object({ city: s.string(), people: s.integer().optional() });
  const { agent } = offline({ outputSchema: City });
  assert.equal((agent.outputSchema as { type: string }).type, "object");
  const good = await agent._checkOutput(reply({ city: "Paris" }));
  const output: Infer<typeof City> = good.output;
  assert.equal(output.city, "Paris");
  assert.ok(good instanceof TurnReply);
  assert.equal(good.turnId, "turn_1");
  await assert.rejects(agent._checkOutput(reply("not json")), (error) => {
    assert.ok(error instanceof BorrilOutputError);
    assert.ok(error instanceof BorrilValueError);
    assert.equal(error.reply.output, "not json");
    return true;
  });
});

test("a plain JSON Schema is sent as it is and never checked", async () => {
  const schema = { type: "object", properties: { city: { type: "string" } } };
  const { agent } = offline({ outputSchema: schema });
  assert.deepEqual(agent.outputSchema, schema);
  const wrong = reply("not json");
  assert.equal(await agent._checkOutput(wrong), wrong);
});

test("an output schema can be a plain object of s schemas", async () => {
  const { agent } = offline({ outputSchema: { city: s.string() } });
  assert.deepEqual(agent.outputSchema, {
    type: "object",
    properties: { city: { type: "string" } },
    required: ["city"],
  });
  assert.deepEqual((await agent._checkOutput(reply({ city: "Oslo" }))).output, { city: "Oslo" });
  await assert.rejects(agent._checkOutput(reply({ city: 1 })), BorrilOutputError);
});

test("a plain object of s schemas types the output", async () => {
  const shape = {
    city: s.string(),
    people: s.integer().optional(),
    tags: s.array(s.string()).default([]),
    at: s.object({ lat: s.number() }),
  };
  const agent = new Agent({ model: "scripted/x", outputSchema: shape });
  const { output } = await agent._checkOutput(reply({ city: "Oslo", at: { lat: 59.9 } }));
  const whole: Infer<typeof shape> = output;
  const city: string = output.city;
  const people: number | undefined = output.people;
  // @ts-expect-error
  const certain: number = output.people;
  // @ts-expect-error
  const missing: unknown = output.country;
  assert.deepEqual(whole, { city: "Oslo", tags: [], at: { lat: 59.9 } });
  assert.deepEqual([city, people, certain, missing], ["Oslo", undefined, undefined, undefined]);
  const session: Session<{ city: string }> = agent.session("ada");
  assert.equal(session.key, "ada");
});

test("other output schemas keep their types", async () => {
  const typeOf = async <Output>(agent: Agent<Output>, output: unknown): Promise<Output> =>
    (await agent._checkOutput(reply(output))).output;
  const model = "scripted/x";
  const fromJson = await typeOf(new Agent({ model, outputSchema: { type: "object" } }), { a: 1 });
  // @ts-expect-error
  assert.equal(fromJson.a, 1);
  assert.deepEqual(fromJson as { a: number }, { a: 1 });
  const zod = new Agent({ model, outputSchema: z.object({ a: z.number() }) });
  const fromZod: { a: number } = await typeOf(zod, { a: 1 });
  const fromText: string = await typeOf(new Agent({ model, outputSchema: s.string() }), "a");
  assert.deepEqual([fromZod.a, fromText], [1, "a"]);
});

test("a missing model and misshapen lists are named", () => {
  const make = (options?: unknown) => new Agent(options as AgentOptions);
  for (const options of [undefined, {}]) {
    assert.throws(() => make(options), { name: "TypeError", message: /an agent needs a model/ });
  }
  const run = () => 1;
  assert.throws(() => make({ model: "m/x", tools: { now: run } }), {
    name: "TypeError",
    message: /tools must be an array/,
  });
  assert.throws(() => make({ model: "m/x", commands: [{ name: "now", run }] }), {
    name: "TypeError",
    message: /commands takes what command\(\) or Command makes/,
  });
  const wrong: [object, RegExp][] = [
    [{ commands: borril.Command.ui("theme") }, /^commands must be .* got an instance of Command$/],
    [{ providers: ProviderSpec.scripted("sp", []) }, /^providers must be an array, got an inst/],
    [{ switchableModels: "m/y" }, /^switchableModels must be an array, got 'm\/y'$/],
    [{ subagents: "writer" }, /^subagents must be an array, got 'writer'$/],
    [{ disabledCommands: "undo" }, /^disabledCommands must be an array, got 'undo'$/],
    [{ subagents: [null] }, /^subagents takes agents and their names, got null$/],
    [{ time: { timezone: "UTC" } }, /^time must be a TimeSettings, got \{ timezone: 'UTC' \}$/],
    [{ outputSchema: "city" }, /^outputSchema must be an s schema, .* got 'city'$/],
    [{ outputSchema: [] }, /^outputSchema must be an s schema, .* got \[\]$/],
  ];
  for (const [options, message] of wrong) {
    assert.throws(() => make({ model: "m/x", ...options }), { name: "TypeError", message });
  }
});

test("a wrong option shows no secret in its error", () => {
  const { apiKey, headers } = { apiKey: "hidden", headers: { Authorization: "hidden" } };
  for (const options of [
    { provider: { id: "openai", apiKey } },
    { providers: [{ id: "openai", apiKey }] },
    { plugins: [{ url: "https://x.test/mcp", headers }] },
  ]) {
    assert.throws(
      () => offline(options as unknown as Partial<AgentOptions>),
      (error) => error instanceof TypeError && !error.message.includes("hidden"),
    );
  }
});

test("printing an agent shows no provider key", () => {
  const provider = new ProviderSpec({ id: "x", kind: "anthropic", apiKey: "hidden" });
  assert.equal(inspect(offline({ provider }).agent), "Agent('lead', 'scripted/x')");
});

test("the declarations bring in the types of Node they use", () => {
  const source = readFileSync(resolve(import.meta.dirname, "../src/index.ts"), "utf8");
  assert.match(source, /^\/\/\/ <reference types="node" preserve="true" \/>\n/);
});

test("tools can be plain definitions", () => {
  const lookup = tool({ name: "lookup", params: { q: s.string() }, run: ({ q }) => q });
  const { agent } = offline({ tools: [lookup, { name: "now", run: () => "noon" }] });
  assert.equal(agent.tools[0], lookup);
  assert.deepEqual(
    agent.tools.map((entry) => entry.name),
    ["lookup", "now"],
  );
});

test("the package exports no internals", () => {
  const names = Object.keys(borril);
  assert.deepEqual(
    names.filter((name) => name.startsWith("_")),
    [],
  );
  for (const name of ["collect", "slugify", "LiveStream", "until", "brand", "isPlugin"]) {
    assert.ok(!names.includes(name), name);
  }
  assert.equal(borril.PermissionMode, PermissionMode);
  assert.equal(borril.OVERLOADED_CODE, -32009);
});
