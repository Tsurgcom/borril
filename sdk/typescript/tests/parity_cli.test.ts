import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type Socket } from "node:net";
import { dirname, join } from "node:path";
import { text } from "node:stream/consumers";
import { type TestContext, test } from "node:test";
import { CLI_BIN, cliEnv, project } from "./cli-support.ts";
import { within } from "./support/daemon.ts";
import { type ModelResponse, modelServer, textReply, toolUse } from "./support/model.ts";

const NEEDS_CLI = { skip: existsSync(CLI_BIN) ? false : "build target/debug/borril first" };

const AGENT_FILE = `
import { Agent, ProviderSpec, s, tool } from "borril";

const deleteNote = tool({
  name: "delete_note",
  description: "Delete a note by title.",
  approval: true,
  params: { title: s.string() },
  run: ({ title }: { title: string }) => ({ deleted: title }),
});

export const agent = new Agent({
  model: "anthropic_mock/claude-sonnet-4-5",
  instructions: "Be concise.",
  tools: [deleteNote],
  provider: new ProviderSpec({
    id: "anthropic_mock",
    kind: "anthropic",
    baseUrl: process.env.MOCK_URL ?? "",
    apiKey: "sk-mock",
  }),
});
`;

interface Result {
  status: number | null;
  stdout: string;
  stderr: string;
}

type Json = Record<string, unknown>;

async function setup(t: TestContext, responses: readonly ModelResponse[]) {
  const dir = project(t);
  const file = join(dir, "notes_agent.ts");
  writeFileSync(file, AGENT_FILE);
  const { url, bodies } = await modelServer(t, responses);
  const borril = async (
    args: readonly string[],
    options: { stdin?: string; env?: Record<string, string> } = {},
  ): Promise<Result> => {
    const child = spawn(CLI_BIN, args, {
      cwd: dir,
      env: cliEnv(dir, { MOCK_URL: url, ...options.env }),
      timeout: 60_000,
    });
    child.stdin.on("error", () => undefined);
    child.stdin.end(options.stdin ?? "");
    const [stdout, stderr, [status]] = await Promise.all([
      text(child.stdout),
      text(child.stderr),
      once(child, "close"),
    ]);
    return { status: status as number | null, stdout, stderr };
  };
  return {
    dir,
    file,
    bodies,
    db: join(dir, "agent.db"),
    borril,
    run: (args: readonly string[], options?: { stdin?: string; env?: Record<string, string> }) =>
      borril(["run", file, ...args], options),
  };
}

function jsonLines({ stdout }: Result): Json[] {
  assert.ok(stdout.endsWith("\n"), stdout);
  return stdout
    .trimEnd()
    .split("\n")
    .map((line) => JSON.parse(line) as Json);
}

function eventType(line: Json): string {
  return (line.event as { type: string }).type;
}

function databases(dir: string): string[] {
  return readdirSync(dir).filter((name) => name.includes(".borril.db"));
}

test("another user's agent needs --write", NEEDS_CLI, async (t) => {
  const { run, bodies } = await setup(t, [textReply("Hi Bob.")]);
  const refused = await run(["-m", "hi", "--user", "bob"]);
  assert.equal(refused.status, 2, refused.stderr);
  assert.ok(refused.stderr.includes("pass --write"), refused.stderr);
  assert.equal(bodies.length, 0);
  const own = await run(["-m", "hi", "--user", "bob", "--write"]);
  assert.equal(own.status, 0, own.stderr);
  assert.equal(own.stdout, "Hi Bob.\n");
});

test("run loads an agent from a directory with a colon", NEEDS_CLI, async (t) => {
  const { dir, borril } = await setup(t, [textReply("From colon dir."), textReply("Named.")]);
  const file = join(dir, "runs/2026-12-20T10:00/notes_agent.ts");
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, AGENT_FILE);
  const first = await borril(["run", file, "-m", "hi", "--temp"]);
  assert.equal(first.status, 0, first.stderr);
  assert.equal(first.stdout, "From colon dir.\n");
  const second = await borril(["run", `${file}:agent`, "-m", "hi", "--temp"]);
  assert.equal(second.status, 0, second.stderr);
  assert.equal(second.stdout, "Named.\n");
});

test("the database sits beside the file or under BORRIL_HOME", NEEDS_CLI, async (t) => {
  const { dir, run, bodies } = await setup(
    t,
    ["A.", "B.", "C.", "D."].map((reply) => textReply(reply)),
  );
  const beside = join(dir, "notes_agent.borril.db");
  const first = await run(["-m", "hi"]);
  assert.equal(first.status, 0, first.stderr);
  assert.ok(existsSync(beside));
  assert.ok(first.stderr.includes(`created ${beside}`), first.stderr);
  assert.ok(first.stderr.includes("*.borril.db*"), first.stderr);
  const again = await run(["-m", "hi again"]);
  assert.ok(!again.stderr.includes("created"), again.stderr);
  assert.ok(JSON.stringify(bodies[1]).includes("hi"));

  const home = join(dir, "home");
  const moved = await run(["-m", "hi"], { env: { BORRIL_HOME: home } });
  assert.equal(moved.status, 0, moved.stderr);
  assert.ok(existsSync(join(home, "notes_agent.borril.db")));

  for (const name of databases(dir)) rmSync(join(dir, name), { recursive: true });
  const temp = await run(["-m", "hi", "--temp", "--user", "x"]);
  assert.equal(temp.status, 0, temp.stderr);
  assert.deepEqual(databases(dir), []);
});

test("agents reads what run stored", NEEDS_CLI, async (t) => {
  const { dir, file, run, borril } = await setup(t, [textReply("Noted: Miso.")]);
  const stored = await run(["-m", "My cat is Miso."]);
  assert.equal(stored.status, 0, stored.stderr);
  const listed = await borril(["agents", "list", file, "--json"]);
  assert.equal(listed.status, 0, listed.stderr);
  const rows = JSON.parse(listed.stdout) as { agent: string; user: string }[];
  assert.deepEqual(
    rows.map(({ agent, user }) => [agent, user]),
    [["notes_agent_agent", "ada"]],
  );
  const table = await borril(["agents", "list", file]);
  assert.ok(table.stdout.includes("notes_agent_agent"));
  const history = await borril(["agents", "history", file]);
  assert.equal(history.status, 0, history.stderr);
  assert.ok(history.stdout.includes("you: My cat is Miso."), history.stdout);
  assert.ok(history.stdout.includes("agent: Noted: Miso."), history.stdout);
  const db = join(dir, "notes_agent.borril.db");
  const show = await borril(["agents", "show", "notes_agent_agent", "--db", db]);
  assert.equal(show.status, 0, show.stderr);
  assert.ok(show.stdout.includes("user      ada"), show.stdout);
  const missing = await borril(["agents", "show", file, "--user", "zed"]);
  assert.equal(missing.status, 1);
  assert.ok(missing.stderr.includes("no agent"), missing.stderr);
});

test("one turn checks only an explicit theme flag", NEEDS_CLI, async (t) => {
  const { dir, run } = await setup(t, [textReply("Paris."), textReply("Paris.")]);
  const config = join(dir, "bad-ui.toml");
  writeFileSync(config, '[ui]\ntheme = "nope"\n');
  const ok = await run(["-m", "hi", "--json"], {
    env: { BORRIL_THEME: "nope", BORRIL_CONFIG: config },
  });
  assert.equal(ok.status, 0, ok.stdout + ok.stderr);
  assert.equal((JSON.parse(ok.stdout) as Json).text, "Paris.");
  const bad = await run(["-m", "hi", "--theme", "nope"]);
  assert.equal(bad.status, 2, bad.stdout + bad.stderr);
  assert.ok(bad.stderr.includes("--theme"), bad.stderr);
});

test("usage goes to stderr with tokens and cost", NEEDS_CLI, async (t) => {
  const { run } = await setup(t, [textReply("Paris.", { input_tokens: 70 })]);
  const result = await run(["-m", "Best picnic city?", "--usage"]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, "Paris.\n");
  assert.match(result.stderr, /in 70 out \d+ .* \$\d/);
});

test("--json prints the final reply to a piped message", NEEDS_CLI, async (t) => {
  const { run, db, bodies } = await setup(t, [textReply("Paris.", { input_tokens: 70 })]);
  const result = await run(["--json", "--write", "--user", "s1", "--db", db], {
    stdin: "Best city?",
  });
  assert.equal(result.status, 0, result.stderr);
  const reply = JSON.parse(result.stdout) as Json;
  assert.equal(reply.status, "completed");
  assert.equal(reply.text, "Paris.");
  assert.equal(reply.user, "s1");
  assert.equal(reply.template_id, "notes_agent_agent");
  assert.equal(reply.instance_id, "notes_agent_agent:s1");
  assert.equal((reply.usage as Json).input_tokens, 70);
  assert.ok(reply.turn_id);
  assert.ok(JSON.stringify(bodies[0]).includes("Best city?"));
});

test("a failed turn exits with 1", NEEDS_CLI, async (t) => {
  const { run } = await setup(t, [
    { status: 400, body: '{"error":{"type":"invalid_request_error","message":"bad"}}' },
  ]);
  const result = await run(["-m", "hi", "--json"]);
  assert.equal(result.status, 1, result.stderr);
  const reply = JSON.parse(result.stdout) as Json;
  assert.equal(reply.status, "failed");
  assert.ok(reply.code);
  assert.ok(result.stderr.includes("turn failed"), result.stderr);
});

test("--jsonl streams events and ends on the --json report", NEEDS_CLI, async (t) => {
  const { dir, db, run } = await setup(t, [textReply("Paris."), textReply("Paris.")]);
  const ask = (path: string, flag: string) =>
    run(["-m", "Best city?", "--user", "s1", "--write", "--db", path, flag]);
  const streamed = await ask(db, "--jsonl");
  assert.equal(streamed.status, 0, streamed.stderr);
  const lines = jsonLines(streamed);
  const [start] = lines;
  const events = lines.slice(1, -1);
  assert.equal(start?.type, "start");
  assert.equal(start?.agent, "notes_agent_agent");
  assert.equal(start?.user, "s1");
  assert.ok(start?.model);
  assert.ok(start?.protocol_version);
  assert.ok(start?.borril_version);
  assert.ok(events.length > 0);
  assert.ok(events.every(({ type }) => type === "event"));
  const kinds = events.map(eventType);
  assert.ok(kinds.includes("message_delta"));
  assert.ok(kinds.indexOf("message_delta") < kinds.indexOf("turn_finished"));

  const reported = await ask(join(dir, "other.db"), "--json");
  assert.equal(reported.status, 0, reported.stderr);
  const { type, turn_id: streamedTurn, ...result } = lines.at(-1) ?? {};
  const { turn_id: reportedTurn, ...report } = JSON.parse(reported.stdout) as Json;
  assert.equal(type, "result");
  assert.ok(streamedTurn);
  assert.ok(reportedTurn);
  assert.deepEqual(result, report);

  const both = await run(["-m", "hi", "--json", "--jsonl"]);
  assert.equal(both.status, 2);
  assert.ok(both.stderr.includes("cannot be used with"), both.stderr);
});

test("--jsonl ends a paused turn on a suspended result", NEEDS_CLI, async (t) => {
  const { db, run } = await setup(t, [toolUse("toolu_c1", "delete_note", { title: "taxes" })]);
  const result = await run([
    ...["-m", "delete taxes", "--user", "s", "--write", "--db", db, "--jsonl"],
  ]);
  assert.equal(result.status, 3, result.stderr);
  const lines = jsonLines(result);
  assert.equal(lines[0]?.type, "start");
  const last = lines.at(-1);
  assert.equal(last?.type, "result");
  assert.equal(last?.status, "suspended");
  assert.equal(last?.kind, "tool_approval");
  assert.equal((last?.payload as Json | undefined)?.tool_name, "delete_note");
  assert.ok(lines.slice(1, -1).map(eventType).includes("suspended"));
});

test("an error before the turn is one line or one object", NEEDS_CLI, async (t) => {
  const { run } = await setup(t, []);
  const lines = await run(["-m", "hi", "--user", "bob", "--jsonl"]);
  assert.equal(lines.status, 2, lines.stderr);
  const [line, ...rest] = jsonLines(lines);
  assert.deepEqual(rest, []);
  assert.equal(line?.type, "error");
  assert.ok(String(line?.message).includes("pass --write"));
  const object = await run(["-m", "hi", "--user", "bob", "--json"]);
  assert.equal(object.status, 2, object.stderr);
  assert.ok(object.stderr.includes("pass --write"), object.stderr);
  assert.deepEqual(JSON.parse(object.stdout), line);
});

test("a suspended turn exits with 3 until it is resolved", NEEDS_CLI, async (t) => {
  const { db, run, bodies } = await setup(t, [
    toolUse("toolu_c1", "delete_note", { title: "taxes" }),
    textReply("Deleted taxes."),
  ]);
  const session = ["--write", "--user", "s", "--db", db];
  const asked = await run(["-m", "delete taxes", ...session]);
  assert.equal(asked.status, 3, asked.stderr);
  assert.ok(asked.stderr.includes("⏸ "), asked.stderr);
  assert.ok(asked.stderr.includes("delete_note"), asked.stderr);
  assert.ok(asked.stderr.includes("resume it with --approve or --reject"), asked.stderr);

  const again = await run(["-m", "hello?", ...session, "--json"]);
  assert.equal(again.status, 3, again.stderr);
  const pending = JSON.parse(again.stdout) as Json;
  assert.equal(pending.status, "suspended");
  assert.equal(pending.kind, "tool_approval");
  assert.equal((pending.payload as Json).tool_name, "delete_note");
  assert.equal(bodies.length, 1);

  const both = await run(["-m", "hello?", ...session, "--approve"]);
  assert.equal(both.status, 2);
  assert.ok(both.stderr.includes("cannot be used with"), both.stderr);

  const approved = await run([...session, "--approve"]);
  assert.equal(approved.status, 0, approved.stderr);
  assert.ok(approved.stdout.includes("Deleted taxes."));
  assert.ok(!JSON.stringify(bodies).includes("hello?"));

  const nothing = await run([...session, "--reject", "no"]);
  assert.equal(nothing.status, 2);
  assert.ok(nothing.stderr.includes("has no suspended turn"), nothing.stderr);
});

for (const wholeGroup of [false, true]) {
  const target = wholeGroup ? "its process group" : "the CLI alone";
  test(`an interrupt of ${target} cancels the turn and exits with 130`, NEEDS_CLI, async (t) => {
    const { dir, file, db } = await setup(t, []);
    const listener = createServer();
    const sockets: Socket[] = [];
    const called = new Promise<void>((resolve) => {
      listener.on("connection", (socket) => {
        sockets.push(socket.on("error", () => undefined));
        resolve();
      });
    });
    t.after(() => {
      for (const socket of sockets) socket.destroy();
      listener.close();
    });
    await new Promise<void>((resolve) => {
      listener.listen(0, "127.0.0.1", resolve);
    });
    const address = listener.address();
    assert.ok(typeof address === "object" && address !== null);
    const child = spawn(CLI_BIN, ["run", file, "-m", "hi", "--json", "--db", db], {
      cwd: dir,
      env: cliEnv(dir, { MOCK_URL: `http://127.0.0.1:${address.port}` }),
      stdio: ["ignore", "pipe", "pipe"],
      detached: true,
      timeout: 60_000,
    });
    const finished = Promise.all([text(child.stdout), text(child.stderr), once(child, "close")]);
    await within(called, 30_000);
    assert.ok(child.pid !== undefined);
    process.kill(wholeGroup ? -child.pid : child.pid, "SIGINT");
    const [stdout, stderr, [status]] = await within(finished, 30_000);
    assert.equal(status, 130, stderr);
    assert.equal((JSON.parse(stdout) as Json).status, "interrupted");
  });
}

test("a model override keeps the conversation", NEEDS_CLI, async (t) => {
  const { db, run, bodies } = await setup(t, [
    textReply("Noted: Miso."),
    textReply("Miso, says Opus."),
  ]);
  const session = ["--write", "--user", "m", "--db", db];
  const first = await run(["-m", "My cat is Miso.", ...session]);
  assert.equal(first.status, 0, first.stderr);
  const second = await run([
    ...["-m", "What is my cat called?", ...session],
    ...["--model", "anthropic_mock/claude-opus-4-5", "--json"],
  ]);
  assert.equal(second.status, 0, second.stderr);
  assert.deepEqual(
    bodies.map(({ model }) => model),
    ["claude-sonnet-4-5", "claude-opus-4-5"],
  );
  assert.ok(JSON.stringify(bodies[1]).includes("Noted: Miso."));
});

test("a start the daemon refuses always says why", NEEDS_CLI, async (t) => {
  const { run } = await setup(t, []);
  for (let attempt = 0; attempt < 5; attempt += 1) {
    const result = await run(["-m", "hi", "--temp", "--model", "no_such_provider/x"]);
    assert.equal(result.status, 2, result.stderr);
    assert.ok(result.stderr.includes("is not registered"), result.stderr);
  }
});

test("usage errors exit with 2", NEEDS_CLI, async (t) => {
  const { dir, run, borril } = await setup(t, []);
  for (const [args, expected] of [
    [["-m", "hi", "--model", "plain"], "provider/model"],
    [["-m", "hi", "--db", join(dir, "missing", "a.db")], "does not exist"],
    [[], "message is empty"],
    [["-m", "hi", "--agent", "nope"], "is not an Agent"],
  ] as const) {
    const result = await run(args);
    assert.equal(result.status, 2, `${args.join(" ")}: ${result.stderr}`);
    assert.ok(result.stderr.includes(expected), result.stderr);
  }
  const missing = await borril(["run", join(dir, "nope.ts"), "-m", "hi"]);
  assert.equal(missing.status, 2);
  assert.ok(missing.stderr.includes("no such file"), missing.stderr);

  const two = join(dir, "two.ts");
  writeFileSync(
    two,
    'import { Agent } from "borril";\n' +
      'export const a = new Agent({ model: "m/a" });\n' +
      'export const b = new Agent({ model: "m/b" });\n',
  );
  const several = await borril(["run", two, "-m", "hi"]);
  assert.equal(several.status, 2);
  assert.ok(several.stderr.includes("several agents (a, b)"), several.stderr);
  assert.equal((await borril(["run"])).status, 2);
});

test("the same user and database continue the conversation", NEEDS_CLI, async (t) => {
  const { db, run, bodies } = await setup(t, [
    textReply("Noted: your cat is Miso."),
    textReply("Your cat is Miso."),
    textReply("I don't know."),
  ]);
  const as = (user: string) => ["--write", "--user", user, "--db", db];
  const first = await run(["-m", "My cat is Miso.", ...as("u1"), "--json"]);
  assert.equal(first.status, 0, first.stderr);
  const second = await run(["-m", "What is my cat called?", ...as("u1")]);
  assert.equal(second.status, 0, second.stderr);
  assert.equal(second.stdout, "Your cat is Miso.\n");
  const other = await run(["-m", "What is my cat called?", ...as("u2")]);
  assert.equal(other.status, 0, other.stderr);
  const sent = bodies.map((body) => JSON.stringify(body));
  assert.ok(sent[1]?.includes("My cat is Miso."));
  assert.ok(sent[1]?.includes("Noted: your cat is Miso."));
  assert.equal(sent.length, 3);
  assert.ok(!sent[2]?.includes("Miso"));
});

test("repl and run share a session", NEEDS_CLI, async (t) => {
  const { file, db, run, borril, bodies } = await setup(t, [
    textReply("Noted: Miso."),
    textReply("Your cat is Miso."),
  ]);
  const session = ["--write", "--user", "r", "--db", db];
  const repl = await borril(["repl", file, ...session], { stdin: "My cat is Miso.\n" });
  assert.equal(repl.status, 0, repl.stderr);
  assert.ok(repl.stdout.includes("Noted: Miso."), repl.stdout);
  const then = await run(["-m", "What is my cat called?", ...session]);
  assert.equal(then.status, 0, then.stderr);
  assert.equal(then.stdout, "Your cat is Miso.\n");
  assert.ok(JSON.stringify(bodies[1]).includes("Noted: Miso."));
});
