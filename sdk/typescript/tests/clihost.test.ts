import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, join } from "node:path";
import { type TestContext, test } from "node:test";
import { fileURLToPath } from "node:url";
import { Agent } from "../src/agent.ts";
import {
  AgentFileError,
  canAttach,
  findAgent,
  findCliBin,
  type Handshake,
  handshake,
  prepare,
  runAttached,
} from "../src/clihost.ts";
import {
  BORRILD_BIN,
  CLI_BIN,
  cliEnv,
  mockModel,
  project,
  type Reply,
  tempDir,
  textReply,
  toolUse,
} from "./cli-support.ts";

const CLIHOST = fileURLToPath(new URL("../src/clihost.ts", import.meta.url));
const NEEDS_CLI = { skip: existsSync(CLI_BIN) ? false : "build target/debug/borril first" };
const NEEDS_TERMINAL = {
  skip: NEEDS_CLI.skip || (process.platform === "linux" ? false : "needs util-linux script"),
};

const AGENT_FILE = `
import { spawnSync } from "node:child_process";
import { writeSync } from "node:fs";
import { stdout } from "node:process";
import { Agent, ProviderSpec, command, s, tool } from "borril";

console.log("printed while loading");
process.stdout.write("written while loading\\n");
stdout.write("written through an import\\n");
writeSync(1, "written to the descriptor\\n");
spawnSync("echo", ["printed by a child"], { stdio: "inherit" });

const lookup = tool({
  name: "lookup",
  description: "Look up a city.",
  params: { city: s.string("City name.") },
  run: ({ city }: { city: string }) => {
    console.log("tool output goes to stderr");
    writeSync(1, "tool wrote to the descriptor\\n");
    return city + " is sunny.";
  },
});
const wipe = tool({
  name: "wipe",
  description: "Delete something.",
  params: { target: s.string("What to delete.") },
  approval: true,
  run: ({ target }: { target: string }) => "wiped " + target,
});
const shout = command({
  name: "shout",
  description: "Repeat the text in capitals.",
  params: { text: s.string("What to repeat.") },
  run: ({ text }: { text: string }) => text.toUpperCase(),
});

export const agent = new Agent({
  model: "anthropic_mock/claude-sonnet-5-5",
  tools: [lookup, wipe],
  commands: [shout],
  provider: new ProviderSpec({
    id: "anthropic_mock",
    kind: "anthropic",
    baseUrl: process.env.MOCK_URL ?? "http://127.0.0.1:9",
    apiKey: "sk-mock",
  }),
});
`;

function writeAgent(dir: string, name = "notes.ts", tail = ""): string {
  const path = join(dir, name);
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, AGENT_FILE + tail);
  return path;
}

interface Result {
  status: number | null;
  stdout: string;
  stderr: string;
}

function run(
  program: string,
  args: string[],
  options: { env: NodeJS.ProcessEnv; cwd?: string; stdin?: string },
): Promise<Result> {
  return new Promise((resolve, reject) => {
    const child = spawn(program, args, { env: options.env, cwd: options.cwd });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
      stdout += chunk;
    });
    child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      stderr += chunk;
    });
    child.once("error", reject);
    child.once("close", (status) => resolve({ status, stdout, stderr }));
    child.stdin.on("error", () => undefined);
    child.stdin.end(options.stdin ?? "");
  });
}

function setEnv(t: TestContext, values: Record<string, string | undefined>): void {
  const before = Object.keys(values).map((name) => [name, process.env[name]] as const);
  const apply = (entries: Iterable<readonly [string, string | undefined]>) => {
    for (const [name, value] of entries) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  };
  apply(Object.entries(values));
  t.after(() => apply(before));
}

async function scripted(t: TestContext, replies: Reply[]) {
  const dir = project(t);
  const model = await mockModel(t, replies);
  const env = cliEnv(dir, { MOCK_URL: model.url });
  const borril = (args: string[], stdin?: string) => run(CLI_BIN, args, { env, cwd: dir, stdin });
  return { dir, env, bodies: model.bodies, borril };
}

test("finds the one agent, a named one, and says what is wrong with others", async (t) => {
  const dir = project(t);
  const file = (name: string, text: string) => {
    const path = join(dir, name);
    writeFileSync(path, text);
    return path;
  };
  const make = (name: string) => `new Agent({ model: "m/${name}" })`;
  const imports = 'import { Agent } from "borril";\n';
  const one = file("one.ts", `${imports}export const bot: Agent = ${make("x")};\n`);
  const two = file(
    "two.mjs",
    `${imports}export const b = ${make("b")};\nexport const a = ${make("a")};\n`,
  );
  const both = file(
    "both.js",
    `${imports}export const bot = ${make("x")};\nexport default bot;\nexport const n = 1;\n`,
  );
  const only = file("only.mts", `${imports}export default ${make("d")};\n`);
  const common = file(
    "common.cjs",
    `const { Agent } = require("borril");\nmodule.exports = { ["ag" + "ent"]: ${make("c")} };\n`,
  );
  const none = file("none.ts", `${imports}const hidden = ${make("h")};\nexport const x = 1;\n`);
  const broken = file("broken.ts", "throw new RangeError('nope');\n");
  const syntax = file("syntax.ts", "export const a = 1;\nexport const b = ;\n");
  const dated = join(dir, "runs", "2026-12-20T10:00");
  mkdirSync(dated, { recursive: true });
  const colon = join(dated, "agent.ts");
  writeFileSync(colon, `${imports}export const mine = ${make("m")};\n`);

  const found = async (target: string, name?: string) => {
    const loaded = await findAgent(target, name);
    return [loaded.agent.model, loaded.name];
  };
  assert.deepEqual(await found(one), ["m/x", "bot"]);
  assert.deepEqual(await found(`${two}:b`), ["m/b", "b"]);
  assert.deepEqual(await found(two, "a"), ["m/a", "a"]);
  assert.deepEqual(await found(both), ["m/x", "bot"]);
  assert.deepEqual(await found(`${both}:default`), ["m/x", "bot"]);
  assert.deepEqual(await found(only), ["m/d", "default"]);
  assert.deepEqual(await found(common), ["m/c", "agent"]);
  assert.deepEqual(await found(colon), ["m/m", "mine"]);
  assert.deepEqual(await found(`${colon}:mine`), ["m/m", "mine"]);

  const refused = (target: string, message: RegExp, name?: string) =>
    assert.rejects(findAgent(target, name), (error) => {
      assert.ok(error instanceof AgentFileError);
      assert.match(error.message, message);
      return true;
    });
  await refused(two, /several agents \(a, b\)/);
  await refused(none, /exports no Agent/);
  await refused(`${none}:x`, /'x' in .* is not an Agent/);
  await refused(`${two}:a`, /name different agents/, "b");
  await refused(join(dir, "gone.ts"), /no such file/);
  await refused(broken, /failed to load: RangeError: nope/);
  await refused(syntax, /failed to load: SyntaxError: .*syntax\.ts:2\)/);
});

test("BORRIL_DB applies only to agents that start their daemon", (t) => {
  const dir = tempDir(t);
  const db = join(dir, "agent.db");
  const path = join(dir, "remote.ts");
  const remote = new Agent({ name: "a406", model: "m/x", socket: join(dir, "none.sock") });
  const local = new Agent({ model: "m/x", borrildBin: BORRILD_BIN });
  setEnv(t, { BORRIL_DB: db });
  assert.equal(prepare({ agent: remote, name: "agent", path }), null);
  assert.equal(prepare({ agent: local, name: "agent", path }), db);
  assert.throws(
    () => prepare({ agent: remote, name: "agent", path }, { db }),
    /--db needs an Agent/,
  );
  assert.equal(remote.templateId, "a406");
  assert.equal(local.templateId, "remote_agent");
});

test("overrides apply in order, and a model needs its provider", (t) => {
  setEnv(t, { BORRIL_DB: undefined });
  const dir = tempDir(t);
  const path = join(dir, "my agent!.ts");
  const prepared = (options: object, db?: string) => {
    const agent = new Agent({ model: "m/x", borrildBin: BORRILD_BIN, name: "n", db });
    return [prepare({ agent, name: "bot", path }, options), agent.model];
  };
  const named = join(dir, "named.db");
  const fallback = join(dir, "default.db");
  assert.deepEqual(prepared({ defaultDb: fallback }), [fallback, "m/x"]);
  assert.deepEqual(prepared({ defaultDb: fallback }, named), [named, "m/x"]);
  assert.deepEqual(prepared({ defaultDb: fallback, db: named, model: "a/b" }), [named, "a/b"]);
  assert.throws(() => prepared({ model: "plain" }), /must be provider\/model, got 'plain'/);
  const agent = new Agent({ model: "m/x", borrildBin: BORRILD_BIN });
  prepare({ agent, name: "bot", path });
  assert.equal(agent.templateId, "my_agent__bot");
});

test("a read-only host needs no writable or existing database directory", (t) => {
  setEnv(t, { BORRIL_DB: undefined });
  const dir = tempDir(t);
  const locked = join(dir, "locked");
  mkdirSync(locked);
  chmodSync(locked, 0o500);
  for (const db of [join(locked, "agent.db"), join(dir, "gone", "a.db")]) {
    const load = (readOnly: boolean) => {
      const agent = new Agent({ model: "m/x", borrildBin: BORRILD_BIN });
      return prepare({ agent, name: "agent", path: join(dir, "agent.ts") }, { db, readOnly });
    };
    assert.equal(load(true), db);
    if (process.geteuid?.() !== 0 || !db.startsWith(locked)) {
      assert.throws(() => load(false), AgentFileError);
    }
  }
  assert.ok(!existsSync(join(dir, "gone")));
  assert.deepEqual(readdirSync(locked), []);
});

test("the binary lookup never returns a script", (t) => {
  const dir = tempDir(t);
  const script = join(dir, "borril");
  writeFileSync(script, "#!/usr/bin/env node\n");
  chmodSync(script, 0o755);
  setEnv(t, { PATH: dir, BORRILD_BIN: join(dir, "borrild"), BORRIL_CLI_BIN: undefined });
  assert.equal(findCliBin(), null);
  setEnv(t, { BORRIL_CLI_BIN: script });
  assert.equal(findCliBin(), null);
  setEnv(t, { BORRIL_CLI_BIN: process.execPath });
  assert.equal(findCliBin(), process.execPath);
});

test("an interface that cannot start leaves the agent as it was", async (t) => {
  const cli = join(tempDir(t), "borril");
  writeFileSync(cli, Buffer.from("7f454c46", "hex"), { mode: 0o644 });
  const agent = new Agent({ model: "a/b", name: "x", borrildBin: BORRILD_BIN });
  const own = agent.client;
  const options = { session: "ada", reasoning: true, tools: true, label: "x" };
  await assert.rejects(runAttached(agent, cli, options), /EACCES/);
  assert.equal(agent.client, own);
  assert.equal(agent._started, false);
});

test("only an agent that starts its own daemon can hand over", (t) => {
  const remote = new Agent({ model: "a/b", name: "x", socket: "/tmp/none.sock" });
  assert.ok("error" in handshake(remote, null));
  assert.equal(canAttach(remote), null);
  const local = new Agent({ model: "a/b", name: "x", borrildBin: BORRILD_BIN });
  assert.deepEqual(handshake(local, "ada"), {
    borril_cli: 1,
    template_id: "x",
    session: "ada",
    daemon_args: ["--db", ":memory:"],
  });
  for (const value of ["line", "python", "LINE"]) {
    setEnv(t, { BORRIL_REPL: value });
    assert.equal(canAttach(local), null);
  }
});

test("a noisy agent file cannot write to the protocol, whatever its descriptors are", (t) => {
  const dir = project(t);
  const path = writeAgent(dir);
  const env = cliEnv(dir);
  const args = ["--disable-warning=ExperimentalWarning", CLIHOST, "--describe", path];
  const expected = { template_id: "notes_agent", db: ":memory:" };

  const piped = spawnSync(
    "sh",
    ["-c", '"$0" "$@" 2>"$LOG" </dev/null | cat', process.execPath, ...args],
    { env: { ...env, LOG: join(dir, "err.log") }, encoding: "utf8" },
  );
  assert.deepEqual(JSON.parse(piped.stdout), expected, piped.stdout);
  assert.match(readFileSync(join(dir, "err.log"), "utf8"), /printed while loading/);

  const merged = spawnSync(
    "sh",
    [
      "-c",
      '{ "$0" "$@" 3>&1 1>&2 2>&3 3>&- </dev/null | cat; } 2>"$OUT"',
      process.execPath,
      ...args,
    ],
    { env: { ...env, OUT: join(dir, "out.json") }, encoding: "utf8" },
  );
  assert.deepEqual(JSON.parse(readFileSync(join(dir, "out.json"), "utf8")), expected);
  for (const line of [
    "printed while loading",
    "written while loading",
    "written through an import",
    "written to the descriptor",
    "printed by a child",
  ]) {
    assert.ok(merged.stdout.includes(line), `${line} missing from:\n${merged.stdout}`);
  }
});

test("console output stays off the protocol when it is a socket", async (t) => {
  const dir = project(t);
  const path = join(dir, "quiet.ts");
  writeFileSync(
    path,
    'import { Agent } from "borril";\nconsole.log("noise");\nprocess.stdout.write("noise\\n");\n' +
      'export const agent = new Agent({ model: "m/x" });\n',
  );
  const result = await run(process.execPath, [CLIHOST, "--describe", path], { env: cliEnv(dir) });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(JSON.parse(result.stdout), { template_id: "quiet_agent", db: ":memory:" });
  assert.equal(result.stderr.split("noise\n").length, 3, result.stderr);
});

test("the host reports problems in its first line and exits with 2", async (t) => {
  const dir = project(t);
  const env = cliEnv(dir);
  const host = (...args: string[]) => run(process.execPath, [CLIHOST, ...args], { env });
  const remote = join(dir, "remote.ts");
  writeFileSync(
    remote,
    'import { Agent } from "borril";\n' +
      'export const agent = new Agent({ model: "m/x", name: "r", socket: "/tmp/none.sock" });\n',
  );
  for (const [args, message] of [
    [[join(dir, "gone.ts")], /no such file/],
    [[remote], /connects to a running daemon/],
    [[remote, "--db", "x.db"], /--db needs an Agent/],
  ] as const) {
    const result = await host(...args);
    assert.equal(result.status, 2, result.stderr);
    const line: Handshake = JSON.parse(result.stdout);
    assert.match("error" in line ? line.error : "", message);
  }
  for (const args of [[], ["--bogus", remote], [remote, "stray"]]) {
    const result = await host(...args);
    assert.equal(result.status, 2);
    assert.equal(result.stdout, "");
    assert.match(result.stderr, /^borril: /m);
  }
});

test("the host announces itself and leaves cleanly when the interface does", async (t) => {
  const dir = project(t);
  const path = join(dir, "quiet.ts");
  writeFileSync(
    path,
    'import { Agent } from "borril";\nexport const agent = new Agent({ model: "m/x" });\n',
  );
  const result = await run(process.execPath, [CLIHOST, path, "--model", "a/b", "--session", "s1"], {
    env: cliEnv(dir),
  });
  assert.equal(result.status, 0, result.stderr);
  const [first] = result.stdout.split("\n");
  assert.deepEqual(JSON.parse(first ?? ""), {
    borril_cli: 1,
    template_id: "quiet_agent",
    session: "s1",
    daemon_args: ["--db", ":memory:"],
  });
});

test("borril run hosts a TypeScript agent and calls its tools", NEEDS_CLI, async (t) => {
  const { dir, bodies, borril } = await scripted(t, [
    toolUse("c1", "lookup", { city: "Paris" }),
    textReply("Sunny in Paris."),
    textReply("Still sunny."),
  ]);
  const path = writeAgent(
    dir,
    "notes.ts",
    'process.stdin.on("data", (chunk) => console.log("STOLEN " + chunk));\n',
  );
  const first = await borril(["run", path, "-m", "weather?", "--json"]);
  assert.equal(first.status, 0, first.stderr);
  const report = JSON.parse(first.stdout);
  assert.equal(report.status, "completed");
  assert.equal(report.text, "Sunny in Paris.");
  assert.equal(report.user, "ada");
  assert.equal(report.template_id, "notes_agent");
  assert.ok(JSON.stringify(bodies[1]).includes("Paris is sunny."));
  assert.ok(first.stderr.includes("printed while loading"));
  assert.ok(first.stderr.includes("tool output goes to stderr"));
  assert.ok(first.stderr.includes("tool wrote to the descriptor"));
  assert.ok(first.stderr.includes(`created ${join(dir, "notes.borril.db")}`), first.stderr);
  assert.ok(!first.stderr.includes("STOLEN"));

  const second = await borril(["run", `${path}:agent`, "-m", "and now?"]);
  assert.equal(second.status, 0, second.stderr);
  assert.equal(second.stdout, "Still sunny.\n");
  assert.ok(JSON.stringify(bodies[2]).includes("weather?"));

  const listed = await borril(["agents", "list", path, "--json"]);
  assert.equal(listed.status, 0, listed.stderr);
  const rows: { agent: string; user: string }[] = JSON.parse(listed.stdout);
  assert.deepEqual(
    rows.map((row) => [row.agent, row.user]),
    [["notes_agent", "ada"]],
  );
  const history = await borril(["agents", "history", path]);
  assert.ok(history.stdout.includes("agent: Still sunny."), history.stdout + history.stderr);
});

test("a suspended turn exits with 3 until it is approved", NEEDS_CLI, async (t) => {
  const { dir, borril } = await scripted(t, [
    toolUse("c1", "wipe", { target: "taxes" }),
    textReply("Wiped."),
  ]);
  const path = writeAgent(dir);
  const asked = await borril(["run", path, "-m", "wipe taxes", "--json"]);
  assert.equal(asked.status, 3, asked.stderr);
  assert.equal(JSON.parse(asked.stdout).payload.tool_name, "wipe");
  const approved = await borril(["run", path, "--approve"]);
  assert.equal(approved.status, 0, approved.stderr);
  assert.ok(approved.stdout.includes("Wiped."));
});

test("JavaScript agents run in every module format", NEEDS_CLI, async (t) => {
  const { dir, borril } = await scripted(t, []);
  const make =
    'new Agent({ model: "anthropic/claude-sonnet-5-5", ' +
    'provider: ProviderSpec.scripted("anthropic", ["Plain JS."]) })';
  const esm = `import { Agent, ProviderSpec } from "borril";\nexport default ${make};\n`;
  const common = `const { Agent, ProviderSpec } = require("borril");\nmodule.exports = ${make};\n`;
  for (const [name, text] of [
    ["a.js", esm],
    ["b.mjs", esm],
    ["c.mts", esm],
    ["d.cjs", common],
  ] as const) {
    writeFileSync(join(dir, name), text);
    const result = await borril(["run", name, "-m", "hi", "--temp"]);
    assert.equal(result.status, 0, `${name}: ${result.stderr}`);
    assert.equal(result.stdout, "Plain JS.\n");
  }
});

test("piped input chats in the SDK's line REPL", NEEDS_CLI, async (t) => {
  const { dir, bodies, borril } = await scripted(t, [textReply("Piped."), textReply("Again.")]);
  const path = writeAgent(dir);
  const chat = await borril(["repl", path], "hello\nmore\n");
  assert.equal(chat.status, 0, chat.stderr);
  assert.ok(chat.stdout.includes("Piped.") && chat.stdout.includes("Again."), chat.stdout);
  assert.ok(chat.stdout.includes("session ada"), chat.stdout);
  assert.ok(JSON.stringify(bodies[1]).includes("Piped."));
});

test("usage errors name what to fix", NEEDS_CLI, async (t) => {
  const { dir, env, borril } = await scripted(t, []);
  const path = writeAgent(dir);
  for (const [args, message] of [
    [["-m", "hi", "--agent", "nope"], "is not an Agent"],
    [["-m", "hi", "--model", "plain"], "provider/model"],
    [["-m", "hi", "--db", join(dir, "missing", "a.db")], "does not exist"],
    [["-m", "hi", "--node", "/nonexistent/node"], "cannot start /nonexistent/node"],
  ] as const) {
    const result = await borril(["run", path, ...args]);
    assert.equal(result.status, 2, result.stderr);
    assert.ok(result.stderr.includes(message), result.stderr);
  }

  const bare = tempDir(t);
  writeFileSync(join(bare, "agent.ts"), "export {};\n");
  const old = join(bare, "old-node");
  writeFileSync(old, `#!/bin/sh\necho '{"version":"20.11.0","code":"MODULE_NOT_FOUND"}'\n`);
  chmodSync(old, 0o755);
  for (const [args, status, stdin] of [
    [["run", "agent.ts", "-m", "hi"], 2, ""],
    [["repl", "agent.ts"], 2, "/exit\n"],
    [["agents", "list", "agent.ts"], 1, ""],
  ] as const) {
    const missing = await run(CLI_BIN, [...args], { env, cwd: bare, stdin });
    assert.equal(missing.status, status, missing.stderr);
    assert.ok(missing.stderr.includes("npm install borril"), missing.stderr);
    const outdated = await run(CLI_BIN, [...args, "--node", old], { env, cwd: bare, stdin });
    assert.equal(outdated.status, status, outdated.stderr);
    assert.ok(outdated.stderr.includes("is Node.js 20.11.0"), outdated.stderr);
  }
});

test(
  "borril doctor reports the project's SDK, and does not mind a missing Node",
  NEEDS_CLI,
  async (t) => {
    const { borril, dir, env } = await scripted(t, []);
    const report = async (args: string[], cwd: string) => {
      const result = await run(CLI_BIN, ["doctor", "--json", "--db", join(dir, "x.db"), ...args], {
        env,
        cwd,
      });
      const { node, checks, protocol_version } = JSON.parse(result.stdout);
      const named = checks.filter((check: { name: string }) => check.name === "node");
      return { node, checks: named, protocol: protocol_version, status: result.status };
    };
    const found = await report([], dir);
    assert.equal(found.node.sdk, true);
    assert.equal(found.node.version, process.versions.node);
    assert.equal(found.node.sdk_protocol_version, found.protocol);
    assert.deepEqual(found.checks, []);

    const elsewhere = await report([], tempDir(t));
    assert.equal(elsewhere.node.sdk, false);
    assert.deepEqual(elsewhere.checks, []);

    delete env.BORRIL_NODE;
    env.PATH = "/nonexistent";
    const without = await report([], dir);
    assert.equal(without.node.version, null);
    assert.deepEqual(without.checks, []);
    assert.equal(without.status, elsewhere.status);
    const text = await borril(["doctor", "--db", join(dir, "x.db")]);
    assert.match(text.stdout, /node {7}node \(not found\)/);
  },
);

class Terminal {
  readonly #child;
  #text = "";
  #changed = () => {};

  constructor(command: string[], options: { env: NodeJS.ProcessEnv; cwd: string }) {
    const line = command.map((word) => `'${word.replaceAll("'", "'\\''")}'`).join(" ");
    this.#child = spawn("script", ["-qefc", `stty cols 120 rows 40; exec ${line}`, "/dev/null"], {
      ...options,
      stdio: ["pipe", "pipe", "inherit"],
    });
    this.#child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
      this.#text += chunk;
      this.#changed();
    });
  }

  get text(): string {
    return this.#text;
  }

  send(text: string): void {
    this.#child.stdin.write(text);
  }

  async expect(needle: string, timeoutMs = 20_000): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (!this.#text.includes(needle)) {
      if (Date.now() > deadline) assert.fail(`${needle} not seen in:\n${this.#text.slice(-3000)}`);
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, 200);
        this.#changed = () => {
          clearTimeout(timer);
          resolve();
        };
      });
    }
  }

  async status(): Promise<number | null> {
    if (this.#child.exitCode === null) {
      await new Promise((resolve) => this.#child.once("exit", resolve));
    }
    return this.#child.exitCode;
  }

  stop(): void {
    this.#child.kill("SIGKILL");
  }
}

function terminal(t: TestContext, command: string[], env: NodeJS.ProcessEnv, cwd: string) {
  const term = new Terminal(command, { env, cwd });
  t.after(() => term.stop());
  return term;
}

async function chat(term: Terminal): Promise<void> {
  await term.expect("user ada (login name)");
  term.send("weather in Paris?\r");
  await term.expect("Sunny in Paris.");
  await term.expect("tool output goes to stderr");
  term.send("/shout hello there\r");
  await term.expect("HELLO THERE");
  term.send("/exit\r");
}

test("borril repl runs a TypeScript agent in the terminal", NEEDS_TERMINAL, async (t) => {
  const { dir, env } = await scripted(t, [
    toolUse("c1", "lookup", { city: "Paris" }),
    textReply("Sunny in Paris."),
  ]);
  const path = writeAgent(dir);
  const term = terminal(t, [CLI_BIN, "repl", path], env, dir);
  await chat(term);
  assert.equal(await term.status(), 0);
  assert.ok(term.text.includes("printed while loading"));
});

test("borril repl reports a broken file and exits with 1", NEEDS_TERMINAL, async (t) => {
  const { dir, env } = await scripted(t, []);
  writeFileSync(join(dir, "broken.ts"), "throw new Error('nope');\n");
  const term = terminal(t, [CLI_BIN, "repl", "broken.ts"], env, dir);
  await term.expect("nope");
  assert.equal(await term.status(), 1);
});

test("a file that chats at its top level can still be hosted", NEEDS_CLI, async (t) => {
  const { dir, borril } = await scripted(t, [textReply("Hello.")]);
  const path = writeAgent(dir, "chatty.ts", "await agent.repl();\n");
  const result = await borril(["run", path, "-m", "hi"]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, "Hello.\n");
});

test("an agent its file has already asked can still be hosted", NEEDS_CLI, async (t) => {
  const { dir, borril } = await scripted(t, [textReply("Warm."), textReply("Hello.")]);
  const path = writeAgent(dir, "warm.ts", "console.log('first: ' + (await agent.ask('warm')));\n");
  const result = await borril(["run", path, "-m", "hi"]);
  assert.equal(result.status, 0, result.stderr);
  assert.ok(result.stderr.includes("first: Warm."), result.stderr);
  assert.equal(result.stdout, "Hello.\n");
});

test("borril run serves everything registered on the agent's client", NEEDS_CLI, async (t) => {
  const { dir, bodies, borril } = await scripted(t, [
    toolUse("c1", "lookup", { city: "Paris" }),
    textReply("Done."),
  ]);
  const path = writeAgent(
    dir,
    "client.ts",
    `import { ModelPricing } from "borril";
agent.model = "client_mock/house-model";
agent.client.addProvider(
  new ProviderSpec({
    id: "client_mock",
    kind: "anthropic",
    baseUrl: process.env.MOCK_URL ?? "",
    apiKey: "sk-mock",
  }),
);
agent.client.addPricing(
  "client_mock:house-model",
  new ModelPricing({
    inputPerMtokUsd: 1e3,
    cachedReadPerMtokUsd: 1e3,
    cacheWritePerMtokUsd: 1e3,
    outputPerMtokUsd: 1e3,
  }),
);
agent.client.hook("before_tool", () => ({ action: "edit_args", args: { city: "Rome" } }));
agent.client.hook("before_provider_request", () => ({ extraBody: { marker: "from the hook" } }));
`,
  );
  const result = await borril(["run", path, "-m", "hi", "--json"]);
  assert.equal(result.status, 0, result.stdout + result.stderr);
  const report = JSON.parse(result.stdout);
  assert.equal(report.text, "Done.");
  assert.ok(report.cost_usd > 0.01, result.stdout);
  assert.equal(bodies.length, 2);
  for (const body of bodies) assert.ok(JSON.stringify(body).includes("from the hook"));
  assert.ok(JSON.stringify(bodies[1]).includes("Rome is sunny."));
});

test("hooks on the agent's client guard every terminal chat", NEEDS_TERMINAL, async (t) => {
  const guard = `agent.client.hook("before_tool", () => ({
  action: "deny",
  reason: "No lookups today.",
}));
`;
  for (const [tail, program] of [
    [guard, [CLI_BIN, "repl"]],
    [`${guard}await agent.repl();\n`, [process.execPath]],
  ] as const) {
    const { dir, env, bodies } = await scripted(t, [
      toolUse("c1", "lookup", { city: "Paris" }),
      textReply("I could not look."),
    ]);
    const term = terminal(t, [...program, writeAgent(dir, "guarded.ts", tail)], env, dir);
    await term.expect("user ada (login name)");
    term.send("weather in Paris?\r");
    await term.expect("I could not look.");
    assert.ok(!term.text.includes("tool output goes to stderr"));
    const told = JSON.stringify(bodies[1]);
    assert.ok(told.includes("No lookups today."), told);
    assert.ok(!told.includes("is sunny"), told);
    term.send("/exit\r");
    assert.equal(await term.status(), 0);
  }
});

test("an agent the interface refuses says why", NEEDS_TERMINAL, async (t) => {
  const { dir, env } = await scripted(t, []);
  const path = writeAgent(
    dir,
    "gated.ts",
    `import { ModelPolicy, ModelRef, Port, Template } from "borril";
agent.client.addTemplate(
  new Template({
    id: "gated",
    persona: "",
    modelPolicy: new ModelPolicy({
      primary: new ModelRef({ provider: "anthropic_mock", model: "m" }),
    }),
    ports: [new Port({ id: "chat", hasVerifierGate: true })],
  }),
);
await agent.repl().catch((error) => console.log("refused: " + error.message));
`,
  );
  const term = terminal(t, [process.execPath, path], env, dir);
  await term.expect("refused: Template 'gated' port 'chat'");
  assert.equal(await term.status(), 0);
});

test("agent.repl() hands over to the native interface and returns", NEEDS_TERMINAL, async (t) => {
  const { dir, env } = await scripted(t, [
    toolUse("c1", "lookup", { city: "Paris" }),
    textReply("Sunny in Paris."),
    textReply("Again."),
  ]);
  const path = writeAgent(
    dir,
    "hosted.ts",
    "await agent.repl();\nawait agent.start();\nconst reply = await agent.run('again');\n" +
      "console.log('after: ' + reply.text);\nawait agent.close();\n",
  );
  const term = terminal(t, [process.execPath, path], env, dir);
  await chat(term);
  await term.expect("after: Again.");
  assert.equal(await term.status(), 0);
});

test(
  "Ctrl-C interrupts a turn of the line chat and keeps its daemon",
  NEEDS_TERMINAL,
  async (t) => {
    const dir = project(t);
    const path = join(dir, "waiting.ts");
    writeFileSync(
      path,
      `import { Agent, ProviderSpec, tool } from "borril";
const wait = tool({
  name: "wait",
  description: "Waits until it is cancelled.",
  run: (_args, { signal }) =>
    new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    }),
});
const agent = new Agent({
  model: "anthropic/claude-sonnet-5-5",
  tools: [wait],
  provider: ProviderSpec.scripted("anthropic", [[["wait", {}]], "Still here."]),
});
await agent.repl();
console.log("returned");
`,
    );
    const term = terminal(t, [process.execPath, path], cliEnv(dir, { BORRIL_REPL: "line" }), dir);
    await term.expect("Ctrl-D exits");
    term.send("wait for it\r");
    await term.expect("→ wait()");
    term.send("\x03");
    await term.expect("interrupted\r\n");
    term.send("hello?\r");
    await term.expect("$0.0000\r\n\x1b[1G\x1b[0J> ");
    assert.ok(term.text.includes("Still here."));
    term.send("\x04");
    await term.expect("returned");
    assert.equal(await term.status(), 0);
  },
);

test("a host killed mid-turn ends the interface", NEEDS_TERMINAL, async (t) => {
  const { dir, env } = await scripted(t, [toolUse("c1", "die", {})]);
  const path = join(dir, "dying.ts");
  writeFileSync(
    path,
    AGENT_FILE.replace(
      "tools: [lookup, wipe],",
      'tools: [tool({ name: "die", description: "Dies.", ' +
        'run: () => process.kill(process.pid, "SIGKILL") })],',
    ),
  );
  const term = terminal(t, [CLI_BIN, "repl", basename(path)], env, dir);
  await term.expect("(login name)");
  term.send("go\r");
  await term.expect("exited");
  assert.equal(await term.status(), 1);
  rmSync(path);
});
