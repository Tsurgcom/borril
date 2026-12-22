import assert from "node:assert/strict";
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import * as commandsA from "../src/commands.ts";
import * as pluginsA from "../src/plugins.ts";
import * as schemaA from "../src/schema.ts";
import * as skillsA from "../src/skills.ts";
import * as toolsA from "../src/tools.ts";
import type { ToolContext } from "../src/types.ts";

const root = mkdtempSync(join(tmpdir(), "borril-copies-"));
after(() => rmSync(root, { recursive: true, force: true }));
const copy = join(root, "borril");
cpSync(fileURLToPath(new URL("../src", import.meta.url)), join(copy, "src"), { recursive: true });
cpSync(fileURLToPath(new URL("../package.json", import.meta.url)), join(copy, "package.json"));

const urlB = (module: string): string => pathToFileURL(join(copy, "src", module)).href;
const commandsB: typeof commandsA = await import(urlB("commands.ts"));
const pluginsB: typeof pluginsA = await import(urlB("plugins.ts"));
const schemaB: typeof schemaA = await import(urlB("schema.ts"));
const skillsB: typeof skillsA = await import(urlB("skills.ts"));
const toolsB: typeof toolsA = await import(urlB("tools.ts"));

const CTX = {} as ToolContext;

function samples(copy: {
  commands: typeof commandsA;
  plugins: typeof pluginsA;
  schema: typeof schemaA;
  skills: typeof skillsA;
  tools: typeof toolsA;
}) {
  const { s } = copy.schema;
  const tool = copy.tools.tool({
    name: "echo",
    params: { text: s.string(), times: s.integer().default(2) },
    run: ({ text, times }) => text.repeat(times),
  });
  const skill = new copy.skills.Skill({ name: "tips", description: "D.", instructions: "I." });
  return {
    Tool: tool,
    Skill: skill,
    Schema: s.string(),
    ToolArgumentError: new copy.schema.ToolArgumentError("bad"),
    Command: copy.commands.Command.ui("theme"),
    Plugin: new copy.plugins.Plugin("notes", { tools: [tool], skills: [skill] }),
    WasmPlugin: new copy.plugins.WasmPlugin("x.wasm"),
    McpServer: new copy.plugins.McpServer("docs", { url: "http://x", tools: {} }),
  };
}

const fromA = samples({
  commands: commandsA,
  plugins: pluginsA,
  schema: schemaA,
  skills: skillsA,
  tools: toolsA,
});
const fromB = samples({
  commands: commandsB,
  plugins: pluginsB,
  schema: schemaB,
  skills: skillsB,
  tools: toolsB,
});

const CHECKS: Record<keyof typeof fromA, (value: unknown) => boolean> = {
  Tool: toolsA.isTool,
  Skill: skillsA.isSkill,
  Schema: schemaA.isSchema,
  ToolArgumentError: schemaA.isToolArgumentError,
  Command: commandsA.isCommand,
  Plugin: pluginsA.isPlugin,
  WasmPlugin: pluginsA.isWasmPlugin,
  McpServer: pluginsA.isMcpServer,
};
const NAMES = Object.keys(CHECKS) as (keyof typeof CHECKS)[];

test("each class is recognised from another copy, and only as itself", () => {
  assert.equal(fromB.Tool instanceof toolsA.Tool, false);
  assert.equal(fromB.Schema instanceof schemaA.Schema, false);
  for (const name of NAMES) {
    for (const other of NAMES) {
      assert.equal(CHECKS[name](fromA[other]), name === other, `${name} on ${other}`);
      assert.equal(CHECKS[name](fromB[other]), name === other, `${name} on ${other}`);
    }
    for (const value of [null, undefined, "x", 1, {}, [], () => 1]) {
      assert.equal(CHECKS[name](value), false);
    }
  }
});

test("a tool from another copy keeps its identity, options and checks", async () => {
  assert.equal(toolsA.normalizeTool(fromB.Tool), fromB.Tool);
  const renamed = toolsA.tool(fromB.Tool, { name: "again", approval: true });
  assert.equal(renamed.name, "again");
  assert.equal(renamed.permission, "ask");
  assert.deepEqual(renamed.paramsSchema, fromB.Tool.paramsSchema);
  const args = await renamed.validateAndCoerce({ text: "a" });
  assert.equal(await renamed.invoke(CTX, args), "aa");
  await assert.rejects(renamed.validateAndCoerce({ text: 1 }), schemaA.isToolArgumentError);
});

test("schemas of two copies nest in one another", async () => {
  const { s } = schemaA;
  const mixed = toolsA.tool({
    name: "mixed",
    params: {
      either: s.union([schemaB.s.integer(), s.string()]),
      place: schemaB.s.object({ city: s.string(), zoom: schemaB.s.integer().default(3) }),
      maybe: s.nullable(schemaB.s.nullable(schemaB.s.boolean())).optional(),
    },
    run: (args) => args,
  });
  assert.deepEqual(await mixed.validateAndCoerce({ either: "x", place: { city: "Oslo" } }), {
    either: "x",
    place: { city: "Oslo", zoom: 3 },
  });
  await assert.rejects(mixed.validateAndCoerce({ either: 1.5, place: { city: "Oslo" } }), {
    message: /^argument 'either' did not match any allowed type: .*integer.*; .*string/,
  });
  assert.deepEqual(
    schemaA.inferToolParamsSchema(schemaB.s.object({ n: schemaB.s.number().default(1) })),
    { type: "object", properties: { n: { type: "number", default: 1 } } },
  );
  assert.deepEqual(schemaA.jsonSchemaOf({ n: schemaB.s.number() }), {
    type: "object",
    properties: { n: { type: "number" } },
    required: ["n"],
  });
});

test("skills and plugin entries of another copy resolve as this copy's do", async () => {
  assert.deepEqual(skillsA.resolveSkills(fromB.Skill, [fromA.Skill]), [[], [fromA.Skill]]);
  const { Plugin, WasmPlugin, McpServer } = fromB;
  const entries = [Plugin, WasmPlugin, McpServer];
  assert.deepEqual(await pluginsA.resolvePlugins(entries), entries);
  assert.deepEqual(await pluginsA.resolvePlugins(McpServer), [McpServer]);
  assert.equal(pluginsA.pluginName(McpServer), "mcp-docs");
  await assert.rejects(pluginsA.resolvePlugins([Plugin, fromA.Plugin]), /more than once/);
});

test("a plugin directory that uses another copy keeps its tools", async () => {
  const write = (name: string, source: string): string => {
    const dir = join(root, name);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "plugin.ts"), source);
    return dir;
  };
  const imports =
    `import { tool } from ${JSON.stringify(urlB("tools.ts"))};\n` +
    `import { Plugin } from ${JSON.stringify(urlB("plugins.ts"))};\n`;
  const exported = 'tool({ name: "ping", run: () => "one" })';
  const loose = await pluginsA.Plugin.fromPath(
    write("loose", `${imports}export const ping = ${exported};`),
  );
  assert.deepEqual(
    loose.tools.map((tool) => tool.name),
    ["ping"],
  );
  const whole = write(
    "whole",
    `${imports}export const plugin = new Plugin("whole", { tools: [${exported}] });`,
  );
  const plugin = await pluginsA.Plugin.fromPath(whole);
  assert.equal(plugin instanceof pluginsA.Plugin, false);
  assert.equal(plugin.tools[0]?.name, "ping");
  write("whole", `${imports}export const plugin = new Plugin("whole", { instructions: "New." });`);
  assert.equal((await pluginsA.reloadEntry(plugin)).instructions, "New.");
});

test("a brand version this copy does not know is an error, never skipped", async () => {
  for (const name of NAMES) {
    const newer = Object.create(fromB[name], {
      [Symbol.for(`borril.${name}`)]: { value: 2 },
    }) as unknown;
    assert.throws(() => CHECKS[name](newer), {
      name: "BorrilError",
      message: new RegExp(
        `two incompatible copies of the borril package .* this ${name} .*version 2.*version 1`,
      ),
    });
  }
  const dir = join(root, "newer");
  mkdirSync(dir);
  writeFileSync(
    join(dir, "plugin.mjs"),
    'export const ping = { name: "ping", [Symbol.for("borril.Tool")]: 2 };',
  );
  await assert.rejects(pluginsA.Plugin.fromPath(dir), /two incompatible copies/);
});

test("the brand stays out of wire forms and comparisons", () => {
  for (const name of ["Skill", "Command", "Plugin", "WasmPlugin", "McpServer"] as const) {
    const wire = fromB[name].toWire();
    assert.deepEqual(Object.getOwnPropertySymbols(wire), []);
    assert.ok(isDeepStrictEqual(wire, fromA[name].toWire()));
  }
  for (const name of NAMES) {
    assert.deepEqual(Object.getOwnPropertySymbols(fromB[name]), []);
  }
  assert.ok(isDeepStrictEqual(fromA.Plugin._content(), fromB.Plugin._content()));
});
