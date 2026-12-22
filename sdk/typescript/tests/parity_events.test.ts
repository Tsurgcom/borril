import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import {
  BorrilConfirmationRequired,
  BorrilRpcError,
  ContentPart,
  DialogAnswer,
  type FileSent,
  NotebookConfig,
  Proactive,
  ReasoningEffort,
  ResumeDecision,
  s,
  TimeSettings,
  TOOL_DETAIL_TYPES,
  ToolResult,
  tool,
} from "../src/index.ts";
import {
  caught,
  collect,
  mockedAgent,
  scriptedAgent,
  startAgent,
  suspension,
} from "./support/daemon.ts";
import {
  type Block,
  type ModelBody,
  modelServer,
  streamedToolUse,
  textReply,
  toolUse,
} from "./support/model.ts";

const DIFF = { type: "diff", path: "a.rs", diff: "-DETAILS_MARKER\n+new\n" };
const PNG = Buffer.from("\x89PNG\r\n\x1a\n", "latin1");

const QUESTION = {
  title: "Which database?",
  questions: [
    {
      id: "db",
      text: "Which database should the service use?",
      options: [
        { id: "sqlite", label: "SQLite" },
        { id: "pg", label: "Postgres" },
      ],
      recommended: "sqlite",
      allow_free_text: true,
    },
  ],
};

function lastToolResultKinds(body: ModelBody | undefined): string[] {
  const content = body?.messages.at(-1)?.content;
  assert.ok(Array.isArray(content));
  assert.equal(content[0]?.type, "tool_result");
  const blocks = (content[0]?.content ?? []) as Block[];
  return blocks.map((block) => block.type);
}

test("tool arguments stream, details arrive and usage reports the context", async (t) => {
  const edit = tool({
    name: "edit",
    description: "Edit a file.",
    params: { path: s.string("File to edit.") },
    run: ({ path }) => new ToolResult({ content: `edited ${path}`, details: DIFF }),
  });
  const { agent, server } = await mockedAgent(
    t,
    [streamedToolUse("c1", "edit", ['{"path": ', '"a.rs"}']), textReply("Done.")],
    { name: "coder", tools: [edit] },
  );
  const session = agent.session("u1");
  const events = await collect(session.stream("Edit a.rs"));
  const history = await session.history();

  const deltas = events.filter((event) => event.type === "tool_args_delta");
  assert.equal(deltas.map((event) => event.delta).join(""), '{"path": "a.rs"}');
  assert.ok(deltas.every((event) => event.callId === "c1" && event.name === "edit"));
  const lastDelta = events.findLastIndex((event) => event.type === "tool_args_delta");
  assert.ok(lastDelta >= 0);
  assert.ok(lastDelta < events.findIndex((event) => event.type === "tool_call"));

  const result = events.find((event) => event.type === "tool_result");
  assert.deepEqual(result?.details, DIFF);
  assert.ok(TOOL_DETAIL_TYPES.has(DIFF.type));

  const usage = events.filter((event) => event.type === "call_usage");
  assert.equal(usage.length, 2);
  assert.equal(usage[0]?.provider, "anthropic_mock");
  assert.equal(usage[0]?.usage.inputTokens, 20);
  assert.equal(usage[0]?.context?.tokens, 25);
  assert.ok((usage[0]?.context?.contextWindow ?? 0) > 0);
  assert.equal(typeof usage[0]?.turnSpend?.spentMicrodollars, "number");

  const stored = history.entries.filter((entry) => {
    const kind = entry.kind as { ToolResult?: { call_id: string } };
    return kind.ToolResult?.call_id === "c1";
  });
  const metadata = stored[0]?.metadata as { tool_details: unknown } | undefined;
  assert.deepEqual(metadata?.tool_details, DIFF);
  assert.ok(!JSON.stringify(server.bodies).includes("DETAILS_MARKER"));
});

test("heartbeat text from a host tool is tool progress", async (t) => {
  const build = tool({
    name: "build",
    description: "Build a target.",
    params: { target: s.string("What to build.") },
    run: async ({ target }, ctx) => {
      await ctx.heartbeat("compiling 3 of 7");
      await sleep(50);
      return `built ${target}`;
    },
  });
  const { agent } = await mockedAgent(
    t,
    [streamedToolUse("c1", "build", ['{"target": "app"}']), textReply("Built.")],
    { name: "builder", tools: [build] },
  );
  const events = await collect(agent.session("u1").stream("Build it"));
  assert.deepEqual(
    events
      .filter((event) => event.type === "tool_progress")
      .map((event) => [event.callId, event.name, event.message]),
    [["c1", "build", "compiling 3 of 7"]],
  );
});

test("host tools return images and documents to the provider", async (t) => {
  const renderReport = tool({
    name: "render_report",
    description: "Render a screenshot and PDF report.",
    run: () =>
      new ToolResult({
        content: { status: "rendered" },
        attachments: [
          ContentPart.imageBytes(PNG, { mediaType: "image/png" }),
          ContentPart.documentBytes(Buffer.from("%PDF-1.7"), {
            mediaType: "application/pdf",
            filename: "report.pdf",
          }),
        ],
      }),
  });
  const captureFrame = tool({
    name: "capture_frame",
    description: "Capture one image frame directly.",
    run: () => ContentPart.imageBytes(PNG, { mediaType: "image/png" }),
  });
  const { agent, server } = await mockedAgent(
    t,
    [
      streamedToolUse("c_rep", "render_report", ["{}"]),
      streamedToolUse("c_frm", "capture_frame", ["{}"]),
      textReply("Looks good."),
    ],
    { name: "media_agent", tools: [renderReport, captureFrame] },
  );
  const reply = await agent.session("u1").run("Inspect the report and frame.");
  assert.equal(reply.text, "Looks good.");
  assert.deepEqual(lastToolResultKinds(server.bodies[1]), ["text", "image", "document"]);
  assert.deepEqual(lastToolResultKinds(server.bodies[2]), ["text", "image"]);
});

test("a question round-trips and an approval of it is refused", async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [toolUse("toolu_q1", "ask_user", QUESTION), textReply("Postgres it is.")],
    { askUser: true },
  );
  const session = agent.session("user-1");
  const { suspended } = await suspension(session.run("Set up storage."));
  const { dialog, interactionId } = suspended;
  assert.equal(dialog?.id, interactionId);
  assert.equal(dialog?.questions[0]?.recommended, "sqlite");
  assert.deepEqual(
    dialog?.questions[0]?.options.map((option) => option.label),
    ["SQLite", "Postgres"],
  );

  const refused = await caught(
    BorrilRpcError,
    session.resume(interactionId, ResumeDecision.approve()),
  );
  assert.match(refused.message, /can't be approved/);
  await assert.rejects(
    session.answer(interactionId, [DialogAnswer.choose("db", "mysql")]),
    BorrilRpcError,
  );

  const reply = await session.answer(interactionId, [
    new DialogAnswer({ questionId: "db", selected: ["pg"], text: "version 17" }),
  ]);
  assert.equal(reply.text, "Postgres it is.");
  const sent = JSON.stringify(server.bodies.at(-1)?.messages);
  assert.ok(sent.includes("Postgres"));
  assert.ok(sent.includes("version 17"));
});

test("a large model switch names the option that confirms it", async (t) => {
  const { agent } = await mockedAgent(t, [textReply("Hello.")], {
    switchableModels: ["anthropic_mock/claude-opus-4-5"],
    daemonArgs: ["--switch-confirm-context-tokens", "1"],
  });
  const session = agent.session("user-1");
  await session.run("Hello.");
  const required = await caught(BorrilConfirmationRequired, session.switchModel("claude-opus-4-5"));
  assert.ok(required.dialog.body.includes("uncached"));
  assert.equal(required.confirmOption, "switch");
  assert.equal((await session.modelStatus()).current.model, "claude-sonnet-4-5");
  const kept = await caught(
    BorrilRpcError,
    session.switchModel("claude-opus-4-5", null, { confirm: required.confirm("keep") }),
  );
  assert.ok(!(kept instanceof BorrilConfirmationRequired));
  const switched = await session.switchModel("claude-opus-4-5", null, {
    confirm: required.confirm(),
  });
  assert.equal(switched.current.model, "claude-opus-4-5");
  const back = await caught(BorrilConfirmationRequired, session.resetModel());
  assert.equal((await session.resetModel({ confirm: back.confirm() })).overridden, false);
});

test("a session switches model and effort and goes back", async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [textReply("From sonnet."), textReply("From opus."), textReply("Back.")],
    { switchableModels: ["anthropic_mock/claude-opus-4-5"] },
  );
  const session = agent.session("user-1");
  const status = await session.modelStatus();
  assert.equal(status.current.model, "claude-sonnet-4-5");
  assert.equal(status.overridden, false);
  assert.deepEqual(
    status.allowed.map(({ model }) => model),
    ["claude-sonnet-4-5", "claude-opus-4-5"],
  );

  await session.run("Hello.");
  const refused = await caught(
    BorrilRpcError,
    session.switchModel("anthropic_mock/claude-haiku-4-5"),
  );
  assert.match(refused.message, /does not allow/);

  const switched = await session.switchModel("claude-opus-4-5");
  assert.equal(switched.previous.model, "claude-sonnet-4-5");
  assert.equal(switched.current.model, "claude-opus-4-5");
  assert.equal(switched.overridden, true);
  assert.ok((switched.coldPrefixTokens ?? 0) > 0);
  assert.equal(typeof switched.context?.contextWindow, "number");

  const effort = await session.setReasoningEffort(ReasoningEffort.HIGH);
  assert.equal(effort.current.reasoningEffort, "high");
  assert.equal(effort.coldPrefixTokens, 0);

  assert.equal((await session.run("Again.")).text, "From opus.");
  assert.equal(server.bodies.at(-1)?.model, "claude-opus-4-5");
  const raw = (await session.inspect()).instance?.raw as {
    model: { model: string };
    model_override: { reasoning_effort: string };
  };
  assert.equal(raw.model.model, "claude-opus-4-5");
  assert.equal(raw.model_override.reasoning_effort, "high");

  assert.equal((await session.resetModel()).overridden, false);
  assert.equal((await session.run("And now?")).text, "Back.");
  assert.equal(server.bodies.at(-1)?.model, "claude-sonnet-4-5");
});

test("a session's notebook takes uploads, expands macros and sends files", async (t) => {
  const agent = await scriptedAgent(
    t,
    [
      [
        ["write", { path: "summary.md", content: "# Summary\nAll checks green.\n" }],
        ["send_file", { path: "%/summary.md", caption: "Final summary" }],
      ],
      "Done and delivered.",
    ],
    {
      name: "notebook_ts",
      instructions: "Manage notes and deliver reports.",
      notebook: new NotebookConfig({
        routeUploadsOverBytes: 64,
        expandMacros: true,
        sendFile: true,
      }),
    },
  );
  const session = agent.session("ada");
  const seeded = await session.notebookPut("heartbeat.md", "- check inbox\n", { pinned: true });
  assert.equal(seeded.pinned, true);
  assert.equal(seeded.lastWriter, "user");
  await session.notebookPut("checklist.md", "Verify all outputs.", { pinned: false });
  assert.equal((await session.notebookGet("heartbeat.md"))?.content, "- check inbox\n");
  assert.deepEqual(
    (await session.notebookPinned()).map(({ path }) => path),
    ["heartbeat.md"],
  );
  assert.deepEqual(
    (await session.notebookList()).map(({ path }) => path),
    ["checklist.md", "heartbeat.md"],
  );
  const usage = await session.notebookUsage();
  assert.equal(usage.fileCount, 2);
  assert.ok(usage.totalBytes > 0);

  const upload = ContentPart.fromText(
    `<file path="logs/run.log">\n${"INFO ok line\n".repeat(10)}</file>`,
  );
  const events = await collect(
    session.stream("Run %checklist on the attached log", { attachments: [upload] }),
  );
  const sent = events.filter((event): event is FileSent => event.type === "file_sent");
  assert.equal(sent.length, 1);
  const [file] = sent;
  assert.equal(file?.path, "%/summary.md");
  assert.equal(file?.filename, "summary.md");
  assert.equal(file?.encoding, "utf-8");
  assert.equal(file?.caption, "Final summary");
  const artifact = await session.getArtifact(file?.artifactId ?? "");
  assert.ok(artifact?.content.includes("All checks green."));

  const page = await agent.client.eventsSince(session.instanceId, { afterSeq: 0 });
  const durable = page.events.filter((record) => record.type === "file.sent");
  assert.equal(durable.length, 1);
  assert.equal(durable[0]?.data.artifact_id, file?.artifactId);
  assert.equal(durable[0]?.data.filename, "summary.md");
  assert.equal(durable[0]?.data.encoding, "utf-8");

  const forked = await session.fork("ada-fork");
  const copied = await forked.notebookGet("heartbeat.md");
  assert.equal(copied?.content, "- check inbox\n");
  assert.equal(copied?.pinned, true);
  assert.ok((await session.notebookGet("uploads/run.log"))?.content.includes("INFO ok line"));

  await assert.rejects(
    session.notebookPut("heartbeat.md", "duplicate create\n", { pinned: true, expectedRev: "" }),
    BorrilRpcError,
  );
  await assert.rejects(
    session.notebookPut("heartbeat.md", "stale update\n", {
      pinned: true,
      expectedRev: "deadbeef",
    }),
    BorrilRpcError,
  );
  const updated = await session.notebookPut("heartbeat.md", "- check inbox\n- check alerts\n", {
    pinned: true,
    expectedRev: seeded.rev,
  });
  assert.ok(updated.content.includes("- check alerts"));
  assert.equal(await session.notebookDelete("checklist.md"), true);
  assert.equal(await session.notebookDelete("checklist.md"), false);
});

test("a session's proactive check skips an empty heartbeat document", async (t) => {
  const agent = await scriptedAgent(
    t,
    ['{"act": true, "message": "Check pending alert."}', "Alert handled."],
    {
      name: "heartbeat_ts",
      instructions: "Monitor heartbeat items.",
      notebook: new NotebookConfig(),
      time: new TimeSettings({ proactive: new Proactive({ heartbeatDoc: "heartbeat.md" }) }),
    },
  );
  const session = agent.session("ada");
  const missing = await session.checkProactive();
  assert.equal(missing.outcome, "skipped");
  assert.equal(missing.reason, "empty_heartbeat");
  await session.notebookPut("heartbeat.md", "  \n\t ", { pinned: true });
  const blank = await session.checkProactive();
  assert.equal(blank.outcome, "skipped");
  assert.equal(blank.reason, "empty_heartbeat");
  await session.notebookPut("heartbeat.md", "- Check pending alert\n", { pinned: true });
  assert.equal((await session.checkProactive()).outcome, "acted");
});

test("a quiet turn outlives the stream idle timeout while the model is slow", async (t) => {
  const server = await modelServer(t, [textReply("Slow but done.")], { delayMs: 1_200 });
  const agent = await startAgent(t, {
    provider: server.provider,
    streamIdleTimeoutMs: 300,
  });
  assert.equal((await agent.run("Think for a while.")).text, "Slow but done.");
});
