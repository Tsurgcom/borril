import assert from "node:assert/strict";
import { test } from "node:test";
import {
  Agent,
  type AgentOptions,
  BudgetPolicy,
  Command,
  ContentPart,
  command,
  DialogAnswer,
  GateResult,
  McpServer,
  ModelRef,
  NotebookConfig,
  Plugin,
  Proactive,
  ProviderSpec,
  Repl,
  ResumeDecision,
  Sandbox,
  Skill,
  s,
  TerminalPrinter,
  TimeSettings,
  tool,
  WasmPlugin,
} from "../src/index.ts";
import {
  type ConstructorOptions,
  type MethodOptionNames,
  type OptionNames,
  refuseUnknownOptions,
} from "../src/options.ts";

const MODEL = "scripted/x";
const SOCKET = "/run/borril-test/none.sock";

function offline(): Agent {
  const agent = new Agent({ model: MODEL, name: "lead", socket: SOCKET });
  agent.client._rpc = async (method) => assert.fail(`called ${method}`);
  return agent;
}

function misspelled(options: Record<string, unknown>): never {
  return options as never;
}

const echo = tool({ name: "echo", params: { text: s.string() }, run: ({ text }) => text });

test("a misspelled option is named with the closest valid one", () => {
  const cases: [() => unknown, string][] = [
    [
      () => new Agent(misspelled({ model: MODEL, permisionMode: "ask" })),
      "Agent has no option 'permisionMode'; did you mean 'permissionMode'?",
    ],
    [
      () => new Agent(misspelled({ modle: MODEL })),
      "Agent has no option 'modle'; did you mean 'model'?",
    ],
    [
      () => new Agent(misspelled({ model: MODEL, max_steps_per_turn: 3 })),
      "Agent has no option 'max_steps_per_turn'; did you mean 'maxStepsPerTurn'?",
    ],
    [
      () => new Agent(misspelled({ model: MODEL, systemPrompt: "Be brief." })),
      "Agent has no option 'systemPrompt'",
    ],
    [
      () => tool(misspelled({ name: "t", run: () => 1, timeout: 5 })),
      "tool 't' has no option 'timeout'; did you mean 'timeoutMs'?",
    ],
    [
      () => tool(echo, misspelled({ premission: "ask" })),
      "tool has no option 'premission'; did you mean 'permission'?",
    ],
    [
      () => command(misspelled({ name: "c", run: () => 1, args_hint: "[x]" })),
      "command 'c' has no option 'args_hint'; did you mean 'argHint'?",
    ],
    [
      () => Command.ui("c", misspelled({ descripton: "x" })),
      "Command.ui has no option 'descripton'; did you mean 'description'?",
    ],
    [
      () => new Plugin("p", misspelled({ tool: [] })),
      "Plugin has no option 'tool'; did you mean 'tools'?",
    ],
    [
      () => new WasmPlugin("p.wasm", misspelled({ memoryMib: 1 })),
      "WasmPlugin has no option 'memoryMib'; did you mean 'memoryMb'?",
    ],
    [
      () => new McpServer("m", misspelled({ tools: {}, url: "http://x", header: {} })),
      "McpServer has no option 'header'; did you mean 'headers'?",
    ],
    [
      () => new Skill(misspelled({ name: "n", description: "d", instructions: "i", resource: {} })),
      "Skill has no option 'resource'; did you mean 'resources'?",
    ],
    [
      () => new Sandbox(misspelled({ memoryMb: 512 })),
      "Sandbox has no option 'memoryMb'; did you mean 'memoryMib'?",
    ],
    [
      () => new TimeSettings(misspelled({ timeZone: "UTC", timezon: "UTC" })),
      "TimeSettings has no option 'timeZone'; did you mean 'timezone'?",
    ],
    [
      () => new Proactive(misspelled({ evry: "2h" })),
      "Proactive has no option 'evry'; did you mean 'every'?",
    ],
    [
      () => new BudgetPolicy(misspelled({ maxTurnSpendUSDs: 1 })),
      "BudgetPolicy has no option 'maxTurnSpendUSDs'; did you mean 'maxTurnSpendUsd'?",
    ],
    [
      () => new NotebookConfig(misspelled({ maxFile: 1 })),
      "NotebookConfig has no option 'maxFile'; did you mean 'maxFiles'?",
    ],
    [
      () => new ModelRef(misspelled({ provider: "p", model: "m", effort: "low" })),
      "ModelRef has no option 'effort'; it takes provider, model, reasoningEffort",
    ],
    [
      () => ContentPart.imageUrl("http://x", misspelled({ mimeType: "image/gif" })),
      "ContentPart.imageUrl has no option 'mimeType'; it takes mediaType",
    ],
    [
      () => GateResult.fail("no", misspelled({ retriable: false })),
      "GateResult.fail has no option 'retriable'; did you mean 'retryable'?",
    ],
    [
      () => ResumeDecision.reject("no", misspelled({ by: "ada" })),
      "ResumeDecision.reject has no option 'by'; it takes source",
    ],
    [
      () => new DialogAnswer(misspelled({ questionId: "q", select: ["a"] })),
      "DialogAnswer has no option 'select'; did you mean 'selected'?",
    ],
    [
      () => new TerminalPrinter(null, misspelled({ colour: false })),
      "TerminalPrinter has no option 'colour'; did you mean 'color'?",
    ],
    [
      () => new Repl(offline(), misspelled({ sesion: "ada" })),
      "Repl has no option 'sesion'; did you mean 'session'?",
    ],
  ];
  for (const [make, message] of cases) assert.throws(make, { name: "TypeError", message });
});

test("a call with a misspelled option never reaches the daemon", async () => {
  const agent = offline();
  const session = agent.session("ada");
  const calls: [() => Promise<unknown>, string][] = [
    [
      () => agent.run("hi", misspelled({ sessionId: "ada" })),
      "Agent.run has no option 'sessionId'; did you mean 'session'?",
    ],
    [
      () => agent.ask("hi", misspelled({ sesion: "ada" })),
      "Agent.ask has no option 'sesion'; did you mean 'session'?",
    ],
    [
      () => session.run("hi", misspelled({ atachments: [] })),
      "Session.run has no option 'atachments'; did you mean 'attachments'?",
    ],
    [
      () => session.restoreFiles(misspelled({ dryrun: true })),
      "Session.restoreFiles has no option 'dryrun'; did you mean 'dryRun'?",
    ],
    [
      () => session.notebookPut("a.md", "x", misspelled({ expectedRevision: "1" })),
      "Session.notebookPut has no option 'expectedRevision'; did you mean 'expectedRev'?",
    ],
    [
      () => session.approveAlways("int_1", "bash(ls)", misspelled({ scpe: "developer" })),
      "Session.approveAlways has no option 'scpe'; did you mean 'scope'?",
    ],
  ];
  for (const [call, message] of calls) await assert.rejects(call, { name: "TypeError", message });
  assert.throws(() => session.stream("hi", misspelled({ timeout: 1 })), {
    name: "TypeError",
    message: "Session.stream has no option 'timeout'; did you mean 'timeoutMs'?",
  });
});

test("an unknown option never shows its value", () => {
  const key = "sk-very-secret";
  assert.throws(
    () => new ProviderSpec(misspelled({ id: "openai", kind: "openai", api_keys: key })),
    (error) => {
      assert.ok(error instanceof TypeError);
      assert.match(error.message, /did you mean 'apiKey'\?$/);
      assert.ok(!error.message.includes(key));
      return true;
    },
  );
});

test("a known option may be undefined", () => {
  const options: AgentOptions = { model: MODEL, instructions: undefined, tools: undefined };
  assert.equal(new Agent(options).instructions, "");
  assert.equal(tool({ name: "t", run: () => 1, timeoutMs: undefined }).timeoutMs, 60_000);
});

test("objects meant for free keys stay open", () => {
  const provider = new ProviderSpec({
    id: "local",
    kind: "openai_compat",
    baseUrl: "http://localhost:1",
    extraBody: { top_k: 40, chat_template_kwargs: { thinking: true } },
  });
  assert.deepEqual(provider.extraBody.top_k, 40);
  const server = new McpServer("m", {
    command: "server",
    env: { ANY_NAME: "1" },
    tools: { any_tool: "read" },
  });
  assert.deepEqual(server.env, { ANY_NAME: "1" });
  const agent = new Agent({ model: MODEL, projectInstructions: { "AGENTS.md": "Be brief." } });
  assert.deepEqual(agent.projectInstructions, { "AGENTS.md": "Be brief." });
});

test("a tool definition that is an instance of a class may have fields of its own", () => {
  class Lookup {
    readonly name = "lookup";
    readonly rows = ["a", "b"];
    run(): number {
      return this.rows.length;
    }
  }
  assert.equal(tool(new Lookup()).call({}), 2);
});

test("names inherited by every object are unknown too", () => {
  const names: OptionNames<{ a?: number }> = { a: true };
  assert.throws(() => refuseUnknownOptions("f", { toString: 1 }, names), TypeError);
  assert.throws(() => refuseUnknownOptions("f", JSON.parse('{"__proto__": 1}'), names), TypeError);
  for (const other of [undefined, null, "text", [1]]) refuseUnknownOptions("f", other, names);
});

test("a list of names that does not match the options does not compile", () => {
  interface Options {
    limit?: number;
    after?: string;
  }
  class Reader {
    readonly limit: number;
    constructor(path: string, options: Options = {}) {
      this.limit = options.limit ?? path.length;
    }
    read(_from: string, options: { deep?: boolean } = {}): boolean {
      return options.deep ?? false;
    }
    close(_reason: string): void {}
  }
  const complete: OptionNames<ConstructorOptions<typeof Reader>> = { limit: true, after: true };
  // @ts-expect-error
  const missing: OptionNames<Options> = { limit: true };
  // @ts-expect-error
  const extra: OptionNames<Options> = { limit: true, after: true, before: true };
  const methods: MethodOptionNames<Reader> = { read: { deep: true } };
  // @ts-expect-error
  const missingMethod: MethodOptionNames<Reader> = {};
  // @ts-expect-error
  const extraMethod: MethodOptionNames<Reader> = { read: { deep: true }, close: {} };
  assert.equal([complete, missing, extra, methods, missingMethod, extraMethod].length, 6);
});
