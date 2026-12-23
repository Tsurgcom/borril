import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import {
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { type StagedExamples, stageExamples } from "../scripts/stage-examples.ts";

type Fields = Record<string, unknown>;

const REPO = resolve(import.meta.dirname, "../../..");
const BORRILD = join(REPO, "target/debug/borrild");
const needsDaemon = existsSync(BORRILD) ? false : "build borrild: cargo build --bin borrild";

let staged: StagedExamples;

before(async () => {
  process.env.BORRILD_BIN = BORRILD;
  staged = await stageExamples();
});

after(() => staged?.remove());

function sse(...events: Fields[]): string {
  return events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join("");
}

function reply(stop: string, ...content: Fields[]): string {
  return sse(
    { type: "message_start", message: { usage: { input_tokens: 20 } } },
    ...content,
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta: { stop_reason: stop }, usage: { output_tokens: 5 } },
    { type: "message_stop" },
  );
}

function textReply(text: string): string {
  return reply(
    "end_turn",
    { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
    { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } },
  );
}

function toolUse(id: string, name: string, args: Fields): string {
  return reply(
    "tool_use",
    {
      type: "content_block_start",
      index: 0,
      content_block: { type: "tool_use", id, name, input: {} },
    },
    {
      type: "content_block_delta",
      index: 0,
      delta: { type: "input_json_delta", partial_json: JSON.stringify(args) },
    },
  );
}

function contentBlocks(body: Fields, role?: string): Fields[] {
  return (body.messages as Fields[])
    .filter((message) => role === undefined || message.role === role)
    .flatMap(({ content }) =>
      typeof content === "string" ? [{ type: "text", text: content }] : (content as Fields[]),
    );
}

function toolResult(body: Fields, id: string): string {
  const block = contentBlocks(body).find(
    ({ type, tool_use_id }) => type === "tool_result" && tool_use_id === id,
  );
  const content = block?.content;
  return Array.isArray(content) ? content.map(({ text }) => text ?? "").join("") : String(content);
}

interface Run {
  output: string;
  bodies: Fields[];
}

async function runScript(
  name: string,
  options: {
    args?: string[];
    stdin?: string;
    cwd?: string;
    env?: Record<string, string>;
    keepKeys?: boolean;
  } = {},
): Promise<string> {
  const inherited = Object.entries(process.env).filter(
    ([key]) => !/^(?:ANTHROPIC_|OPENAI_|BORRIL)/.test(key),
  );
  const child = spawn(process.execPath, [join(staged.examples, name), ...(options.args ?? [])], {
    cwd: options.cwd ?? staged.examples,
    env: {
      ...Object.fromEntries(inherited),
      BORRILD_BIN: BORRILD,
      NO_COLOR: "1",
      ...options.env,
    },
    stdio: ["pipe", "pipe", "pipe"],
    timeout: 60_000,
  });
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8");
    stream.on("data", (chunk: string) => {
      output += chunk;
    });
  }
  child.stdin.end(options.stdin ?? "");
  const [code, signal] = (await once(child, "close")) as [number | null, string | null];
  assert.deepEqual([code, signal], [0, null], output);
  return output;
}

async function runExample(
  name: string,
  responses: string[],
  options: { args?: string[]; stdin?: string; cwd?: string } = {},
): Promise<Run> {
  const bodies: Fields[] = [];
  const queue = [...responses];
  const server = createServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk);
    if (chunks.length > 0) bodies.push(JSON.parse(Buffer.concat(chunks).toString()) as Fields);
    response.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
    response.end(queue.shift() ?? "");
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address() as AddressInfo;
  try {
    const output = await runScript(name, {
      ...options,
      env: {
        ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
        ANTHROPIC_API_KEY: "sk-mock",
      },
    });
    return { output, bodies };
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

function temporaryDirectory(t: { after: (fn: () => void) => void }): string {
  const directory = mkdtempSync(join(tmpdir(), "borril-example-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  return directory;
}

function commit(repository: string, subject: string): void {
  if (!existsSync(join(repository, ".git")))
    execFileSync("git", ["init", "-q"], { cwd: repository });
  const identity = ["-c", "user.name=Example", "-c", "user.email=example@example.com"];
  execFileSync("git", [...identity, "commit", "-q", "--allow-empty", "-m", subject], {
    cwd: repository,
  });
}

function count(output: string, part: string): number {
  return output.split(part).length - 1;
}

const bwrapWorks =
  spawnSync("bwrap", ["--unshare-all", "--ro-bind", "/", "/", "true"]).status === 0;

test("every example exports an agent without starting it", async () => {
  const scripts = readdirSync(staged.examples).filter((name) => /^\d\d-.*\.[jt]s$/.test(name));
  assert.ok(scripts.length >= 7, String(scripts));
  for (const script of scripts) {
    const module = (await staged.load(script)) as { agent?: unknown };
    assert.ok(module.agent instanceof staged.sdk.Agent, script);
  }
});

test("the release-notes skill is the one the Python example uses", () => {
  const skill = "examples/skills/release-notes/SKILL.md";
  assert.equal(
    readFileSync(join(REPO, "sdk/typescript", skill), "utf8"),
    readFileSync(join(REPO, "sdk/python", skill), "utf8"),
  );
});

describe("running the examples", { skip: needsDaemon }, () => {
  test("the minimal agent answers both questions", async () => {
    const { output } = await runExample("00-minimal-agent.ts", [
      toolUse("c1", "get_weather", { city: "Paris" }),
      textReply("Tokyo is sunnier."),
      textReply("Bring sunglasses."),
    ]);
    assert.match(output, /Tokyo is sunnier\./);
    assert.match(output, /Bring sunglasses\./);
  });

  test("the minimal agent runs offline without a key", async () => {
    const output = await runScript("00-minimal-agent.ts");
    assert.equal(count(output, 'get_weather(city="Paris")'), 1, output);
    assert.match(output, /"condition": ?"sunny"/);
    assert.match(output, /Tokyo: sunny/);
    assert.match(output, /sunglasses/);
  });

  test("release notes reads git and offers the skill", async (t) => {
    const cwd = temporaryDirectory(t);
    commit(cwd, "Start");
    execFileSync("git", ["tag", "v1.0.0"], { cwd });
    commit(cwd, "Add CSV export");
    commit(cwd, "Fix crash on empty input");
    const { bodies } = await runExample(
      "01-release-notes.ts",
      [
        toolUse("c1", "list_commits", { since: "v1.0.0" }),
        textReply("**New**\n- Added CSV export."),
      ],
      { args: ["v1.0.0"], cwd },
    );
    assert.match(JSON.stringify(bodies[0]), /release-notes/);
    const commits = toolResult(bodies.at(-1) as Fields, "c1");
    assert.match(commits, /Add CSV export/);
    assert.match(commits, /Fix crash on empty input/);
    assert.doesNotMatch(commits, /Start/);
  });

  test("the personal assistant remembers a user across restarts", async (t) => {
    const cwd = temporaryDirectory(t);
    const first = await runExample(
      "02-personal-assistant.ts",
      [toolUse("c1", "add_todo", { task: "Buy milk" }), textReply("Noted.")],
      {
        args: ["--user", "alice", "--timezone", "Europe/Berlin"],
        stdin: "Put buy milk on my list\n",
        cwd,
      },
    );
    assert.equal(count(first.output, 'add_todo(task="Buy milk")'), 1, first.output);
    assert.equal(count(first.output, "Noted."), 1, first.output);
    const { bodies } = await runExample(
      "02-personal-assistant.ts",
      [toolUse("c2", "list_todos", {}), textReply("Buy milk.")],
      { args: ["--user", "alice"], stdin: "What is on my list?\n", cwd },
    );
    const last = bodies.at(-1) as Fields;
    assert.match(toolResult(last, "c2"), /Buy milk/);
    const said = contentBlocks(last, "user")
      .filter(({ type }) => type === "text")
      .map(({ text }) => String(text));
    assert.match(said.join(" "), /Put buy milk on my list/);
    assert.match(said[0] ?? "", /Europe\/Berlin/);
    assert.doesNotMatch(said.at(-1) ?? "", /time zone/);
    assert.match(JSON.stringify(last.tools), /schedule_wakeup/);
  });

  test("the custom plugin's tool and instructions reach the model", async () => {
    const { output, bodies } = await runExample("04-custom-plugin.ts", [textReply("Read it.")], {
      args: ["https://example.com"],
    });
    assert.match(output, /Read it\./);
    assert.match(JSON.stringify(bodies[0]?.tools), /read_page/);
    assert.match(JSON.stringify(bodies[0]?.system), /Name the URL/);
  });

  test("the plain JavaScript example runs offline", async () => {
    const output = await runScript("06-plain-javascript.js");
    assert.match(output, /\[add_block\] \{ minutes: 50, topic: 'Read the chapter' \}/);
    assert.match(output, /Read for 50 minutes, then practise for 40\./);
    assert.match(output, /Practice problems/);
  });

  test("the coding agent runs commands in its workspace", {
    skip: bwrapWorks ? false : "bubblewrap is not available",
  }, async (t) => {
    const cwd = temporaryDirectory(t);
    const { bodies } = await runExample(
      "03-coding-agent.ts",
      [toolUse("c1", "bash", { command: "echo hi > a.txt && cat a.txt" }), textReply("Done.")],
      { args: ["demo"], stdin: "Write a file\n", cwd },
    );
    assert.ok(statSync(join(cwd, "coder.db.sandbox")).isDirectory());
    const result = toolResult(bodies.at(-1) as Fields, "c1");
    assert.match(result.replaceAll(" ", ""), /"exit_code":0/);
    assert.match(result, /left\]/);
  });
});

test("the git tools reject arguments that look like options", async (t) => {
  const repository = temporaryDirectory(t);
  commit(repository, "Start");
  commit(repository, "Add feature");
  const head = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repository, encoding: "utf8" });
  const target = join(repository, "precious.txt");
  const fresh = join(repository, "should-not-exist.txt");
  writeFileSync(target, "keep me");
  const { listCommits, showCommit } = (await staged.load(
    "01-release-notes.ts",
  )) as typeof import("../examples/01-release-notes.ts");
  const ctx = {} as Parameters<typeof showCommit.invoke>[0];
  const old = process.cwd();
  process.chdir(repository);
  try {
    const refused = { message: /must be a git ref/ };
    for (const path of [target, fresh]) {
      const args = { commit: `--output=${path}` };
      await assert.rejects(async () => showCommit.invoke(ctx, args), refused);
    }
    for (const args of [
      { since: `--output=${target}`, until: "HEAD" },
      { since: "HEAD~1", until: `--output=${target}` },
    ]) {
      await assert.rejects(async () => listCommits.invoke(ctx, args), refused);
    }
    assert.match(String(await showCommit.invoke(ctx, { commit: head.trim() })), /Add feature/);
    const listed = await listCommits.invoke(ctx, { since: "HEAD~1", until: "HEAD" });
    assert.match(String(listed), /Add feature/);
  } finally {
    process.chdir(old);
  }
  assert.equal(readFileSync(target, "utf8"), "keep me");
  assert.equal(existsSync(fresh), false);
});

test("the page reader keeps only visible text", async () => {
  const { visibleText } = (await staged.load(
    "04-custom-plugin.ts",
  )) as typeof import("../examples/04-custom-plugin.ts");
  assert.equal(
    visibleText(
      "<html><style>p { color: red }</style><!-- <b>no</b> --><h1>Fish &amp; chips</h1>" +
        "<script>if (1 < 2) alert('no')</script><p>caf&#233; &#x2014; open</p>",
    ),
    "Fish & chips café — open",
  );
  assert.equal(visibleText("text <script>never closed"), "text");
  assert.equal(visibleText("&unknown; <b"), "&unknown;");
});
