import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, isAbsolute, join } from "node:path";
import { type TestContext, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { inspect, isDeepStrictEqual } from "node:util";
import {
  McpServer,
  type McpServerOptions,
  Plugin,
  pluginName,
  reloadEntries,
  reloadEntry,
  resolvePlugins,
  WasmPlugin,
  type WasmPluginOptions,
} from "../src/plugins.ts";
import { s } from "../src/schema.ts";
import { Skill } from "../src/skills.ts";
import type { ToolSource } from "../src/tools.ts";

const TOOLS = new URL("../src/tools.ts", import.meta.url).href;
const SCHEMA = new URL("../src/schema.ts", import.meta.url).href;
const PLUGINS = new URL("../src/plugins.ts", import.meta.url).href;

function tempDir(t: TestContext): string {
  const root = mkdtempSync(join(tmpdir(), "borril-plugins-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function write(root: string, files: Record<string, string>): string {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

function noteTool(reply: string): string {
  return `import { tool } from ${JSON.stringify(TOOLS)};
import { s } from ${JSON.stringify(SCHEMA)};

export const description: string = "Note taking\\n for agents.\\n\\nMore detail.";

export const addNote = tool({
  name: "add_note",
  description: "Save a note.",
  params: { text: s.string() },
  run: ({ text }) => ${JSON.stringify(reply)} + text,
});
export default addNote;

export function helper(): void {}
`;
}

test("a plugin checks its name and wraps its tools", () => {
  assert.throws(() => new Plugin("Not Valid"), { name: "BorrilValueError" });
  const plugin = new Plugin("glossary", {
    tools: [
      {
        name: "lookup",
        description: "Look a word up.",
        params: { word: s.string() },
        run: ({ word }) => word,
      },
    ],
    skills: [new Skill({ name: "terms", description: "Terms.", instructions: "Use terms." })],
    instructions: "  Check the glossary.  ",
    description: "Team words.",
  });
  assert.deepEqual(plugin.toWire(), {
    name: "glossary",
    description: "Team words.",
    tools: ["lookup"],
    skills: ["terms"],
    pinned_skills: [],
    instructions: "Check the glossary.",
  });
});

test("fromPath loads tools, instructions and skills", async (t) => {
  const tmp = tempDir(t);
  const root = write(join(tmp, "notes"), {
    "plugin.ts": noteTool("saved: "),
    "INSTRUCTIONS.md": "Write things\r\ndown.\n",
    "skills/note-style/SKILL.md":
      "---\nname: note-style\ndescription: Note style.\n---\nKeep notes short.",
    "skills/stray.txt": "ignored",
  });
  const plugin = await Plugin.fromPath(root);
  assert.equal(plugin.name, "notes");
  assert.equal(plugin.description, "Note taking for agents.");
  assert.deepEqual(
    plugin.tools.map((tool) => tool.name),
    ["add_note"],
  );
  assert.equal(plugin.instructions, "Write things\ndown.");
  assert.deepEqual(
    plugin.skills.map((skill) => skill.name),
    ["note-style"],
  );

  const resolved = await resolvePlugins(["sandbox", root]);
  assert.equal(resolved[0], "sandbox");
  assert.ok(resolved[1] instanceof Plugin);
  assert.ok((await resolvePlugins(pathToFileURL(root)))[0] instanceof Plugin);
  await assert.rejects(resolvePlugins([root, plugin]), /listed more than once/);
  await assert.rejects(resolvePlugins(["sandbox", "sandbox"]), /listed more than once/);
});

test("an exported plugin is returned as is", async (t) => {
  const tmp = tempDir(t);
  const source = (statement: string): string =>
    `import { Plugin } from ${JSON.stringify(PLUGINS)};\n${statement}\n`;
  const named = write(join(tmp, "explicit"), {
    "plugin.mjs": source('export const plugin = new Plugin("custom-name");'),
    "INSTRUCTIONS.md": "ignored",
  });
  const loaded = await Plugin.fromPath(named);
  assert.equal(loaded.name, "custom-name");
  assert.equal(loaded.instructions, "");
  const byDefault = write(join(tmp, "other"), {
    "plugin.js": source('export default new Plugin("by-default");'),
  });
  assert.equal((await Plugin.fromPath(byDefault)).name, "by-default");
});

test("a directory needs neither a module nor skills, but a valid name", async (t) => {
  const tmp = tempDir(t);
  const root = write(join(tmp, "words"), { "INSTRUCTIONS.md": "Be brief.", "skills/a": "" });
  const plugin = await Plugin.fromPath(root);
  assert.deepEqual([plugin.instructions, plugin.tools, plugin.skills], ["Be brief.", [], []]);
  await assert.rejects(Plugin.fromPath(join(tmp, "absent")), /not a plugin directory/);
  mkdirSync(join(tmp, "Bad Name"));
  await assert.rejects(Plugin.fromPath(join(tmp, "Bad Name")), /plugin name 'Bad Name'/);
  const broken = write(join(tmp, "broken"), { "plugin.mjs": 'throw new Error("boom");' });
  await assert.rejects(Plugin.fromPath(broken), /boom/);
  write(broken, { "plugin.mjs": "export const fixed = 1;" });
  assert.equal((await Plugin.fromPath(broken)).name, "broken");
});

test("reloading reads edited files again", async (t) => {
  const tmp = tempDir(t);
  const root = write(join(tmp, "notes"), {
    "plugin.ts": noteTool("one "),
    "skills/tips/SKILL.md": "---\nname: tips\ndescription: Tips.\n---\nOld.",
  });
  const plugin = await Plugin.fromPath(root);
  const same = await reloadEntry(plugin);
  assert.notEqual(same, plugin);
  assert.ok(isDeepStrictEqual(same._content(), plugin._content()));

  write(root, {
    "plugin.ts": noteTool("two "),
    "skills/tips/SKILL.md": "---\nname: tips\ndescription: Tips.\n---\nNew.",
  });
  const fresh = await reloadEntry(plugin);
  assert.equal(plugin.tools[0]?.call({ text: "x" }), "one x");
  assert.equal(fresh.tools[0]?.call({ text: "x" }), "two x");
  assert.equal(fresh.skills[0]?.instructions, "New.");
  assert.equal(isDeepStrictEqual(fresh._content(), plugin._content()), false);

  const skill = Skill.fromPath(join(root, "skills/tips"));
  write(root, { "skills/tips/SKILL.md": "---\nname: tips\ndescription: Tips.\n---\nNewer." });
  assert.equal((await reloadEntry(skill)).instructions, "Newer.");

  const inline = new Plugin("inline");
  assert.deepEqual(await reloadEntries(["sandbox", inline]), ["sandbox", inline]);
  rmSync(root, { recursive: true });
  await assert.rejects(reloadEntry(plugin), { name: "BorrilValueError" });
});

test("a CommonJS plugin is read again too", async (t) => {
  const source = (name: string): string =>
    `const { Plugin } = require(${JSON.stringify(PLUGINS.replace("file://", ""))});\n` +
    `exports.plugin = new Plugin(${JSON.stringify(name)});\n`;
  const root = write(join(tempDir(t), "common"), { "plugin.cjs": source("first") });
  const plugin = await Plugin.fromPath(root);
  assert.equal(plugin.name, "first");
  write(root, { "plugin.cjs": source("second") });
  assert.equal((await reloadEntry(plugin)).name, "second");
});

test("a CommonJS module's exports are all read, however they are written", async (t) => {
  const tmp = tempDir(t);
  const load = async (name: string, source: string) => {
    const preamble =
      `const { tool } = require(${JSON.stringify(fileURLToPath(TOOLS))});\n` +
      `const { Plugin } = require(${JSON.stringify(fileURLToPath(PLUGINS))});\n` +
      "const make = (name) => tool({ name, run: () => name });\n";
    const root = write(join(tmp, name), { "plugin.cjs": preamble + source });
    const plugin = await Plugin.fromPath(root);
    return [plugin.name, plugin.description, plugin.tools.map((tool) => tool.name).sort()];
  };
  assert.deepEqual(
    await load("object", 'module.exports = { a: make("a"), b: make("b"), description: "Two." };'),
    ["object", "Two.", ["a", "b"]],
  );
  assert.deepEqual(
    await load("assigned", 'exports.a = make("a"); Object.assign(exports, { b: make("b") });'),
    ["assigned", "", ["a", "b"]],
  );
  assert.deepEqual(
    await load("compiled", 'exports.__esModule = true; exports.default = make("a");'),
    ["compiled", "", ["a"]],
  );
  assert.deepEqual(await load("whole", 'module.exports = { ["plugin"]: new Plugin("custom") };'), [
    "custom",
    "",
    [],
  ]);
});

test("a CommonJS plugin behind a symlink is read again", async (t) => {
  const tmp = tempDir(t);
  const source = (reply: string): string =>
    `const { tool } = require(${JSON.stringify(fileURLToPath(TOOLS))});\n` +
    `exports.say = tool({ name: "say", run: () => ${JSON.stringify(reply)} });\n`;
  const real = write(join(tmp, "real"), { "plugin.cjs": source("old") });
  const link = join(tmp, "linked");
  symlinkSync(real, link);
  const plugin = await Plugin.fromPath(link);
  assert.equal(plugin.name, "linked");
  assert.equal(plugin.tools[0]?.call({}), "old");
  write(real, { "plugin.cjs": source("new") });
  assert.equal((await reloadEntry(plugin)).tools[0]?.call({}), "new");
});

test("paths ending in .wasm become WebAssembly plugins", async () => {
  const resolved = await resolvePlugins(["sandbox", "plugins/convert.wasm", "x.wasm"]);
  const [first, second, third] = resolved;
  assert.equal(first, "sandbox");
  assert.ok(second instanceof WasmPlugin && third instanceof WasmPlugin);
  assert.ok(isAbsolute(second.path));
  assert.ok(third.path.endsWith("/x.wasm"));
  assert.equal(new WasmPlugin("~/x.wasm").path, join(homedir(), "x.wasm"));
  await assert.rejects(resolvePlugins(["a.wasm", "./a.wasm"]), /listed more than once/);
  await assert.rejects(resolvePlugins([7 as unknown as string]), TypeError);
});

test("WebAssembly limits are checked and sent", () => {
  const plugin = new WasmPlugin("x.wasm", {
    fuel: 10,
    memoryMb: 2,
    timeoutMs: 1500,
    maxOutputBytes: 100,
    maxConcurrency: 3,
  });
  assert.deepEqual(plugin.toWire(), {
    path: plugin.path,
    limits: {
      fuel: 10,
      memory_bytes: 2 * 1024 * 1024,
      timeout_ms: 1500,
      max_output_bytes: 100,
      max_concurrent_calls: 3,
    },
  });
  assert.deepEqual(new WasmPlugin("x.wasm").toWire(), { path: plugin.path });
  assert.deepEqual(new WasmPlugin("x.wasm", { timeoutMs: 0.1 }).toWire().limits, {
    timeout_ms: 1,
  });
  for (const bad of [
    { fuel: 0 },
    { fuel: -1 },
    { fuel: 1.5 },
    { fuel: true },
    { memoryMb: 0 },
    { maxOutputBytes: 0 },
    { maxConcurrency: 0 },
    { timeoutMs: 0 },
    { timeoutMs: -2 },
    { timeoutMs: Number.POSITIVE_INFINITY },
    { timeoutMs: "5" },
  ]) {
    assert.throws(() => new WasmPlugin("x.wasm", bad as WasmPluginOptions), {
      name: "BorrilValueError",
    });
  }
});

test("an MCP server has its wire form and is checked", () => {
  const server = new McpServer("docs", {
    url: "https://mcp.example.com/mcp",
    headers: { Authorization: "Bearer t" },
    tools: { search: "read", publish: "ask" },
    timeoutMs: 2500,
  });
  assert.equal(server.pluginName, "mcp-docs");
  assert.deepEqual(server.toWire(), {
    id: "docs",
    transport: "http",
    tools: { search: "read", publish: "ask" },
    trust: "untrusted_external",
    url: "https://mcp.example.com/mcp",
    headers: { Authorization: "Bearer t" },
    timeout_secs: 3,
  });
  const local = new McpServer("local", {
    command: "server",
    args: ["--port", "1"],
    env: { TOKEN: "x" },
    cwd: "/srv",
    tools: {},
    trusted: true,
  });
  assert.deepEqual(local.toWire(), {
    id: "local",
    transport: "stdio",
    tools: {},
    trust: "trusted",
    command: "server",
    args: ["--port", "1"],
    env: { TOKEN: "x" },
    cwd: "/srv",
  });
  const refused: [string, unknown][] = [
    ["Docs", { url: "http://x", tools: {} }],
    ["x".repeat(33), { url: "http://x", tools: {} }],
    ["docs", { tools: {} }],
    ["docs", { url: "http://x", command: "y", tools: {} }],
    ["docs", { url: "http://x", tools: { t: "write" } }],
    ["docs", { url: "http://x", tools: {}, timeoutMs: 0 }],
  ];
  for (const [name, options] of refused) {
    assert.throws(() => new McpServer(name, options as McpServerOptions), {
      name: "BorrilValueError",
    });
  }
});

test("a missing name or tool list is named", () => {
  const BarePlugin = Plugin as unknown as new (name?: unknown) => Plugin;
  const BareServer = McpServer as unknown as new (name?: unknown, options?: unknown) => McpServer;
  assert.throws(() => new BarePlugin(), { name: "TypeError", message: /a plugin needs a name/ });
  assert.throws(() => new BarePlugin({ name: "x" }), /a plugin needs a name/);
  assert.throws(() => new BareServer(undefined, { url: "http://x", tools: {} }), {
    name: "TypeError",
    message: /an MCP server needs a name/,
  });
  for (const options of [undefined, { url: "http://x" }]) {
    assert.throws(() => new BareServer("docs", options), {
      name: "TypeError",
      message: /an MCP server needs tools/,
    });
  }
});

test("a plugin's tools must be a list", () => {
  const tools = { now: () => 1 } as unknown as ToolSource[];
  assert.throws(() => new Plugin("notes", { tools }), {
    name: "TypeError",
    message: "plugin tools must be an array, got { now: [Function: now] }",
  });
});

test("printing an MCP server shows no headers or environment", () => {
  const remote = new McpServer("docs", {
    url: "http://x",
    headers: { Authorization: "Bearer hidden" },
    tools: {},
  });
  assert.equal(inspect(remote), "McpServer('docs', 'http://x')");
  const local = new McpServer("docs", { command: "serve", env: { KEY: "hidden" }, tools: {} });
  assert.equal(inspect(local), "McpServer('docs', 'serve')");
});

test("each entry has the name templates enable it by", () => {
  assert.equal(pluginName("sandbox"), "sandbox");
  assert.equal(pluginName(new Plugin("notes")), "notes");
  assert.equal(pluginName(new McpServer("docs", { url: "http://x", tools: {} })), "mcp-docs");
  const wasm = new WasmPlugin("x.wasm");
  assert.throws(() => pluginName(wasm), /has not been loaded/);
  wasm.name = "convert";
  assert.equal(pluginName(wasm), "convert");
});
