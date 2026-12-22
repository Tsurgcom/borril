import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { type TestContext, test } from "node:test";
import {
  Agent,
  type AgentOptions,
  type AnyTool,
  type BorrilClient,
  BorrilRpcError,
  Concurrency,
  McpServer,
  Plugin,
  Skill,
  s,
  tool,
  WasmPlugin,
} from "../src/index.ts";
import {
  bwrapWorks,
  caught,
  eventually,
  localClient,
  mockedAgent,
  REPO_ROOT,
  spawnBorrild,
  startAgent,
  tempDir,
} from "./support/daemon.ts";
import { noteToolFile, skillFile, writeFiles } from "./support/files.ts";
import {
  MOCK_MODEL,
  modelServer,
  systemText,
  textReply,
  toolNames,
  toolResults,
  toolUse,
  toolUses,
} from "./support/model.ts";

const WASM_FIXTURE = join(REPO_ROOT, "crates/borril-plugins/tests/fixtures/unit_convert.wasm");
const MCP_FIXTURE = join(REPO_ROOT, "crates/borril-runtime/tests/fixtures/mcp_stdio_server.py");

const addNote = tool({
  name: "add_note",
  description: "Save a note.",
  params: { text: s.string("The note.") },
  run: ({ text }) => `saved: ${text}`,
});

function fixtureServer(name = "fixture", tools: Record<string, "read" | "ask"> = { echo: "read" }) {
  return new McpServer(name, { command: "python3", args: [MCP_FIXTURE, "normal"], tools });
}

function countCalls(client: BorrilClient): (method: string) => number {
  const sent: string[] = [];
  const original = client._rpc.bind(client);
  client._rpc = (method, params, options) => {
    sent.push(method);
    return original(method, params, options);
  };
  return (method) => sent.filter((name) => name === method).length;
}

async function sharedClient(t: TestContext) {
  const client = localClient(t);
  await client.connect();
  return { client, count: countCalls(client) };
}

function on(client: BorrilClient, options: Partial<AgentOptions>): Promise<Agent> {
  return new Agent({ model: MOCK_MODEL, client, ...options }).start();
}

test("adding an edited plugin to a client replaces the first one", async (t) => {
  const root = writeFiles(join(tempDir(t), "notes"), {
    "plugin.ts": noteToolFile("saved: "),
    "INSTRUCTIONS.md": "Write things down.\n",
  });
  const client = localClient(t);
  client.addPlugin(await Plugin.fromPath(root));
  client.addPlugin(await Plugin.fromPath(root));
  const edited = new Plugin("notes", { instructions: "Something else." });
  client.addPlugin(edited);
  assert.equal(client._plugins.get("notes"), edited);
});

test("the built-in sandbox writes and runs a file", { skip: !bwrapWorks() }, async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [
      toolUse("toolu_w", "write_file", {
        path: "hello.sh",
        content: "echo hello from $(pwd)\n",
      }),
      toolUse("toolu_b", "bash", { command: "bash hello.sh" }),
      textReply("Ran it."),
    ],
    { instructions: "Code carefully.", plugins: ["sandbox"] },
  );
  assert.equal((await agent.run("Write and run a script.")).text, "Ran it.");
  const names = toolNames(server.bodies[0]);
  for (const expected of ["bash", "read_file", "write_file", "edit_file"]) {
    assert.ok(names.includes(expected), expected);
  }
  assert.ok(server.bodies[0]?.system[0]?.text.includes('<plugin name="sandbox">'));
  const results = toolResults(server.bodies.at(-1));
  assert.ok(JSON.stringify(results.get("toolu_w")).includes("bytes_written"));
  const ran = JSON.stringify(results.get("toolu_b"));
  assert.ok(ran.includes("hello from /workspace"));
  assert.ok(ran.includes("exit_code"));
  const listed = await agent.client.registryList({ include: ["plugins"] });
  assert.equal(listed.plugins?.find(({ name }) => name === "sandbox")?.source, "builtin");
});

test("a plugin is registered once for many agents", async (t) => {
  const server = await modelServer(t, [
    toolUses([
      ["toolu_n", "add_note", { text: "milk" }],
      ["toolu_s", "load_skill", { skill_id: "note-style" }],
    ]),
    textReply("Noted."),
    textReply("Second agent."),
  ]);
  const root = writeFiles(tempDir(t), {
    "note-style/SKILL.md": skillFile(
      "note-style",
      "How to write notes.",
      "NOTE-BODY: keep notes short.",
    ),
    "note-style/references/format.md": "FORMAT-CONTENT",
  });
  const notes = new Plugin("notes", {
    tools: [addNote],
    skills: [join(root, "note-style")],
    instructions: "NOTES-INSTRUCTIONS: write things down.",
    description: "Note taking.",
  });
  const { client, count } = await sharedClient(t);
  const first = await on(client, { name: "a370", plugins: [notes], provider: server.provider });
  const second = await on(client, { name: "a376", plugins: [notes] });
  assert.equal(count("registry.register_plugin"), 1);

  assert.equal((await first.run("Remember milk.")).text, "Noted.");
  assert.ok(toolNames(server.bodies[0]).includes("add_note"));
  assert.ok(systemText(server.bodies[0]).includes("NOTES-INSTRUCTIONS"));
  assert.ok(!systemText(server.bodies[0]).includes("NOTE-BODY"));
  const results = toolResults(server.bodies[1]);
  assert.ok(JSON.stringify(results.get("toolu_n")).includes("saved: milk"));
  const loaded = JSON.stringify(results.get("toolu_s"));
  assert.ok(loaded.includes("NOTE-BODY"));
  assert.ok(loaded.includes("references/format.md"));
  assert.ok(!loaded.includes("FORMAT-CONTENT"));

  assert.equal((await second.run("Hi.")).text, "Second agent.");
  assert.ok(systemText(server.bodies.at(-1)).includes("NOTES-INSTRUCTIONS"));
  const listed = await client.registryList({ include: ["plugins", "skills"] });
  const plugin = listed.plugins?.find(({ name }) => name === "notes");
  assert.equal(plugin?.source, "host");
  assert.deepEqual(plugin?.tools, ["add_note"]);
  assert.deepEqual(listed.skills?.find(({ id }) => id === "note-style")?.resources, [
    "references/format.md",
  ]);
});

test("agents sharing a client can use the same plugin directory", async (t) => {
  const server = await modelServer(t, [
    toolUse("toolu_1", "add_note", { text: "milk" }),
    textReply("One."),
    toolUse("toolu_2", "add_note", { text: "eggs" }),
    textReply("Two."),
  ]);
  const files = { "plugin.ts": noteToolFile("saved: ") };
  const root = writeFiles(join(tempDir(t), "notes"), files);
  const { client, count } = await sharedClient(t);
  const loaded = await Plugin.fromPath(root);
  const first = await on(client, { name: "a1", plugins: [root], provider: server.provider });
  const second = await on(client, { name: "a2", plugins: [loaded] });
  await on(client, { name: "a3", plugins: [loaded] });
  assert.equal(count("registry.register_plugin"), 1);
  await first.start();
  assert.equal((await first.run("Milk.")).text, "One.");
  writeFiles(root, { "plugin.ts": noteToolFile("kept: ") });
  await second.start();
  assert.equal((await second.run("Eggs.")).text, "Two.");
  const results = (index: number) => JSON.stringify([...toolResults(server.bodies[index])]);
  assert.ok(results(1).includes("saved: milk"));
  assert.ok(results(3).includes("kept: eggs"));

  const other = writeFiles(join(tempDir(t), "other"), files);
  for (const options of [{ plugins: [other] }, { tools: [addNote] }]) {
    await assert.rejects(on(client, { name: "a4", ...options }), {
      name: "BorrilValueError",
      message: /'add_note', from another agent/,
    });
  }
});

test("an edited plugin on a shared client is a new version", async (t) => {
  const server = await modelServer(t, [textReply("First."), textReply("Third.")]);
  const { client, count } = await sharedClient(t);
  const notes = (instructions: string, noteTool: AnyTool = addNote as AnyTool): Plugin =>
    new Plugin("notes", { tools: [noteTool], instructions });
  const first = await on(client, {
    name: "first",
    plugins: [notes("NOTES-v1")],
    provider: server.provider,
  });
  await on(client, { name: "second", plugins: [notes("NOTES-v2")] });
  const third = await on(client, { name: "third", plugins: [notes("NOTES-v2")] });
  assert.equal(count("registry.register_plugin"), 2);

  const exclusive = tool(addNote, { concurrency: Concurrency.EXCLUSIVE }) as AnyTool;
  await on(client, { name: "fourth", plugins: [notes("NOTES-v2", exclusive)] });
  assert.equal(count("registry.register_plugin"), 3);

  assert.equal((await first.run("Hi.")).text, "First.");
  assert.ok(systemText(server.bodies[0]).includes("NOTES-v1"));
  assert.equal((await third.run("Hi.")).text, "Third.");
  assert.ok(systemText(server.bodies[1]).includes("NOTES-v2"));
  assert.ok(!systemText(server.bodies[1]).includes("NOTES-v1"));
});

test("start reads skill and plugin paths again", async (t) => {
  const server = await modelServer(t, [
    toolUse("toolu_1", "add_note", { text: "milk" }),
    textReply("One."),
    toolUse("toolu_2", "add_note", { text: "eggs" }),
    textReply("Two."),
  ]);
  const root = tempDir(t);
  const write = (version: string) =>
    writeFiles(root, {
      "pinned/house-style/SKILL.md": skillFile("house-style", "Style.", `PINNED-${version}`),
      "skills/guide/SKILL.md": skillFile("guide", `Guide ${version}.`, `GUIDE-${version}`),
      "notes/INSTRUCTIONS.md": `NOTES-${version}`,
      "notes/plugin.ts": noteToolFile(`saved-${version}: `),
    });
  const { client } = await sharedClient(t);
  write("v0");
  const agent = new Agent({
    model: MOCK_MODEL,
    name: "noter",
    skills: [join(root, "skills")],
    pinnedSkills: [Skill.fromPath(join(root, "pinned/house-style"))],
    plugins: [await Plugin.fromPath(join(root, "notes"))],
    provider: server.provider,
    client,
  });
  write("v1");
  await agent.start();
  assert.equal((await agent.session("u1").run("Remember milk.")).text, "One.");
  const first = JSON.stringify(server.bodies[0]);
  for (const marker of ["PINNED-v1", "NOTES-v1", "Guide v1."]) assert.ok(first.includes(marker));
  assert.ok(!first.includes("v0"));
  const saved = toolResults(server.bodies[1]).get("toolu_1");
  assert.ok(JSON.stringify(saved).includes("saved-v1: milk"));

  await agent.close();
  write("v2");
  writeFiles(root, { "skills/extra/SKILL.md": skillFile("extra", "Added later.", "EXTRA") });
  await agent.start();
  assert.equal((await agent.session("u2").run("Remember eggs.")).text, "Two.");
  const second = JSON.stringify(server.bodies[2]);
  for (const marker of ["PINNED-v2", "NOTES-v2", "Guide v2.", "Added later."]) {
    assert.ok(second.includes(marker), marker);
  }
  assert.ok(!second.includes("v1"));
  const again = toolResults(server.bodies[3]).get("toolu_2");
  assert.ok(JSON.stringify(again).includes("saved-v2: eggs"));
});

test("a WebAssembly plugin from a path is shared and called", async (t) => {
  const server = await modelServer(t, [
    toolUse("toolu_c", "convert", { value: 10, from: "kg", to: "lb" }),
    textReply("About 22 lb."),
    textReply("Second agent."),
  ]);
  const { client, count } = await sharedClient(t);
  const first = await on(client, {
    name: "a582",
    plugins: [WASM_FIXTURE],
    provider: server.provider,
  });
  const second = await on(client, { name: "a588", plugins: [new WasmPlugin(WASM_FIXTURE)] });
  assert.equal(count("registry.load_wasm_plugin"), 2);
  assert.equal((first.plugins[0] as WasmPlugin).name, "unit-convert");
  assert.equal((second.plugins[0] as WasmPlugin).name, "unit-convert");

  assert.equal((await first.run("How many pounds is 10 kg?")).text, "About 22 lb.");
  assert.ok(toolNames(server.bodies[0]).includes("convert"));
  assert.ok(systemText(server.bodies[0]).includes("Use the convert tool"));
  const converted = JSON.stringify(toolResults(server.bodies[1]).get("toolu_c"));
  assert.ok(converted.includes("22.046226218"));
  assert.equal((await second.run("Hi.")).text, "Second agent.");

  const listed = await client.registryList({ include: ["plugins"] });
  const plugin = listed.plugins?.find(({ name }) => name === "unit-convert");
  assert.equal(plugin?.source, "wasm");
  assert.deepEqual(plugin?.tools, ["convert", "list_units"]);
  const bogus = join(tempDir(t), "bogus.wasm");
  writeFileSync(bogus, "not wasm");
  await assert.rejects(client.loadWasmPlugin(bogus), BorrilRpcError);
});

test("a WebAssembly plugin's limits reach the daemon", async (t) => {
  const server = await modelServer(t, [
    toolUse("toolu_l", "list_units", {}),
    textReply("Too many units."),
    toolUse("toolu_m", "list_units", {}),
    textReply("Plenty of units."),
  ]);
  const { client, count } = await sharedClient(t);
  const limits = {
    fuel: 500_000_000,
    memoryMb: 32,
    timeoutMs: 5_000,
    maxOutputBytes: 100,
    maxConcurrency: 2,
  };
  const limited = new WasmPlugin(WASM_FIXTURE, limits);
  const agent = await on(client, {
    name: "a653",
    plugins: [limited],
    provider: server.provider,
  });
  assert.equal(limited.name, "unit-convert");
  assert.equal((await agent.run("Which units do you know?")).text, "Too many units.");
  const listed = JSON.stringify(toolResults(server.bodies[1]).get("toolu_l"));
  assert.ok(listed.includes("more than the 100 byte limit"));

  const same = new WasmPlugin(WASM_FIXTURE, limits);
  await client.loadWasmPlugin(same);
  assert.equal(same.name, "unit-convert");
  const relaxed = await client.loadWasmPlugin(new WasmPlugin(WASM_FIXTURE));
  assert.equal(relaxed.name, "unit-convert");
  assert.equal(count("registry.load_wasm_plugin"), 3);
  const later = await on(client, { name: "a680", plugins: [new WasmPlugin(WASM_FIXTURE)] });
  assert.equal((await later.run("Which units now?")).text, "Plenty of units.");
  const units = JSON.stringify(toolResults(server.bodies[3]).get("toolu_m"));
  assert.ok(units.includes("km"));
  assert.ok(!units.includes("byte limit"));
  const absurd = await caught(
    BorrilRpcError,
    client.loadWasmPlugin(new WasmPlugin(WASM_FIXTURE, { fuel: 10 ** 15 })),
  );
  assert.match(absurd.message, /fuel must be between/);
});

test("a mounted MCP server gives the agent untrusted tools", async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [toolUse("toolu_e", "mcp__fixture__echo", { value: "from typescript" }), textReply("Echoed.")],
    { instructions: "Use the fixture.", plugins: [fixtureServer()] },
  );
  assert.equal((await agent.run("Echo something.")).text, "Echoed.");
  assert.ok(toolNames(server.bodies[0]).includes("mcp__fixture__echo"));
  const result = JSON.stringify(toolResults(server.bodies.at(-1)).get("toolu_e"));
  assert.ok(result.includes("from typescript"));
  assert.ok(result.includes("untrusted_data"));

  assert.equal((await agent.client.registerMcpServer(fixtureServer())).changed, false);
  const [mount] = (await agent.client.registryList({ include: ["mounts"] })).mounts ?? [];
  assert.equal(mount?.id, "fixture");
  assert.deepEqual(mount?.tools, ["mcp__fixture__echo"]);
  assert.equal(mount?.trusted, false);
  await assert.rejects(
    agent.client.registerMcpServer(fixtureServer("absent", { missing: "read" })),
    BorrilRpcError,
  );
});

test("available and pinned skills reach the model", async (t) => {
  const root = writeFiles(tempDir(t), {
    "pdf-forms/SKILL.md": skillFile(
      "pdf-forms",
      "Fill in PDF forms.",
      "LAZY-BODY: read every field first.",
    ),
  });
  const { agent, server } = await mockedAgent(
    t,
    [
      toolUse("toolu_s1", "load_skill", { skill_id: "pdf-forms" }),
      textReply("Filled."),
      textReply("Switched."),
    ],
    {
      instructions: "Be concise.",
      skills: [root],
      pinnedSkills: [
        new Skill({
          name: "house-style",
          description: "House writing style.",
          instructions: "PINNED-BODY: answer in one sentence.",
        }),
      ],
      switchableModels: ["anthropic_mock/claude-haiku-4-5"],
    },
  );
  const session = agent.session("user-1");
  assert.equal((await session.run("Fill this form.")).text, "Filled.");
  const first = JSON.stringify(server.bodies[0]);
  assert.ok(first.includes("pdf-forms"));
  assert.ok(first.includes("Fill in PDF forms."));
  assert.ok(!first.includes("LAZY-BODY"));
  assert.ok(first.includes("PINNED-BODY"));
  assert.ok(toolNames(server.bodies[0]).includes("load_skill"));
  assert.ok(JSON.stringify(server.bodies[1]).includes("LAZY-BODY"));
  const listed = await agent.client.registryList({ include: ["skills"] });
  assert.deepEqual(listed.skills?.map(({ id }) => id).sort(), ["house-style", "pdf-forms"]);

  await session.switchModel("anthropic_mock/claude-haiku-4-5");
  assert.equal((await session.run("Again.")).text, "Switched.");
  const last = JSON.stringify(server.bodies.at(-1));
  assert.ok(last.includes("PINNED-BODY"));
  assert.ok(last.includes("Fill in PDF forms."));
  assert.equal(server.bodies.at(-1)?.model, "claude-haiku-4-5");
});

test("a restarted agent registers edited skills as new versions", async (t) => {
  const server = await modelServer(t, [
    textReply("One."),
    toolUse("toolu_v2", "load_skill", { skill_id: "guide" }),
    textReply("Two."),
    textReply("Three."),
  ]);
  const { socket } = await spawnBorrild(t);
  const root = tempDir(t);
  const write = (version: string) =>
    writeFiles(root, {
      "skills/guide/SKILL.md": skillFile("guide", "Guides.", `LAZY-${version}`),
      "pinned/house-style/SKILL.md": skillFile("house-style", "Style.", `PINNED-${version}`),
      "notes/INSTRUCTIONS.md": `NOTES-${version}`,
      "notes/skills/note-tips/SKILL.md": skillFile("note-tips", "Note tips.", `TIPS-${version}`),
    });
  const start = () =>
    startAgent(t, {
      name: "versioned-writer",
      skills: [join(root, "skills")],
      pinnedSkills: [join(root, "pinned")],
      plugins: [join(root, "notes")],
      idleEvictMs: 600_000,
      socket,
      provider: server.provider,
    });

  write("v1");
  const first = await start();
  assert.ok(first.plugins[0] instanceof Plugin);
  assert.equal((await first.session("u1").run("Hi")).text, "One.");
  await first.close();
  const old = JSON.stringify(server.bodies[0]);
  for (const marker of ["PINNED-v1", "NOTES-v1"]) assert.ok(old.includes(marker), marker);

  write("v2");
  const second = await start();
  assert.equal((await second.session("u2").run("Hi")).text, "Two.");
  const fresh = JSON.stringify(server.bodies[1]);
  for (const marker of ["PINNED-v2", "NOTES-v2", "Note tips."]) {
    assert.ok(fresh.includes(marker), marker);
  }
  assert.ok(!fresh.includes("PINNED-v1"));
  assert.ok(!fresh.includes("NOTES-v1"));
  assert.ok(JSON.stringify(server.bodies[2]).includes("LAZY-v2"));
  const listed = await second.client.registryList({ include: ["skills"] });
  assert.equal(
    listed.skills?.find(({ id }) => id === "house-style")?.sha256,
    Skill.fromPath(join(root, "pinned/house-style")).sha256,
  );

  assert.equal((await second.session("u1").run("Again")).text, "Three.");
  const loaded = JSON.stringify(server.bodies[3]);
  assert.ok(loaded.includes("PINNED-v1"));
  assert.ok(!loaded.includes("PINNED-v2"));
});

test("a reconnect registers files edited since the start", async (t) => {
  const server = await modelServer(t, [textReply("One."), textReply("Two.")]);
  const { socket } = await spawnBorrild(t);
  const root = tempDir(t);
  const write = (version: string) =>
    writeFiles(root, {
      "pinned/house-style/SKILL.md": skillFile("house-style", "Style.", `PINNED-${version}`),
      "notes/INSTRUCTIONS.md": `NOTES-${version}`,
    });
  write("v1");
  const agent = await startAgent(t, {
    name: "rereader",
    pinnedSkills: [
      Skill.fromPath(join(root, "pinned/house-style")),
      new Skill({ name: "inline", description: "Inline.", instructions: "INLINE-v1" }),
    ],
    plugins: [join(root, "notes")],
    idleEvictMs: 600_000,
    socket,
    provider: server.provider,
  });
  assert.equal((await agent.session("u1").run("Hi")).text, "One.");
  const old = JSON.stringify(server.bodies[0]);
  for (const marker of ["PINNED-v1", "NOTES-v1", "INLINE-v1"]) assert.ok(old.includes(marker));

  const { client } = agent;
  const stop = new AbortController();
  const follower = (async () => {
    for await (const _ of client.subscribeStream("rereader:u1", { signal: stop.signal }));
  })().catch(() => undefined);
  await eventually(() => client._subscribers.get("rereader:u1")?.length || undefined);
  write("v2");
  const connection = client.connId;
  client._writer?.destroy();
  await eventually(() => (client.connId === connection ? undefined : true));

  assert.equal((await agent.session("u2").run("Hi")).text, "Two.");
  const fresh = JSON.stringify(server.bodies[1]);
  for (const marker of ["PINNED-v2", "NOTES-v2", "INLINE-v1"]) {
    assert.ok(fresh.includes(marker), marker);
  }
  assert.ok(!fresh.includes("PINNED-v1"));
  assert.ok(!fresh.includes("NOTES-v1"));
  stop.abort();
  await follower;
});
