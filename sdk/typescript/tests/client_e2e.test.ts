import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { after, before, describe, type TestContext, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { attach, BorrilClient, type LocalOptions } from "../src/client.ts";
import { attachSocketPath, type UpsertTemplateOptions } from "../src/connection.ts";
import { s } from "../src/schema.ts";
import { Proactive, TimeSettings } from "../src/timekeeping.ts";
import { type AnyTool, tool } from "../src/tools.ts";
import {
  type BorrilEvent,
  BorrilRpcError,
  Concurrency,
  ContentPart,
  NotebookConfig,
  Permission,
  PermissionMode,
  ProviderSpec,
  ResumeDecision,
  RuleScope,
  type WatchEvent,
} from "../src/types.ts";
import { BorrilNotFoundError } from "../src/wire.ts";

const BORRILD = resolve(import.meta.dirname, "../../../target/debug/borrild");

type Replies = Parameters<typeof ProviderSpec.scripted>[1];

interface Setup {
  replies: Replies;
  tools?: AnyTool[];
  template?: Partial<UpsertTemplateOptions>;
  db?: string;
  options?: LocalOptions;
}

async function connected(t: TestContext, setup: Setup): Promise<BorrilClient> {
  const client = BorrilClient.local(setup.db ?? ":memory:", {
    borrildBin: BORRILD,
    ...setup.options,
  });
  t.after(() => client.close());
  await client.connect();
  await client.registerProvider(ProviderSpec.scripted("scripted", setup.replies));
  for (const registered of setup.tools ?? []) await client.registerTool(registered);
  await client.upsertTemplate({
    id: "bot",
    model: "scripted/x",
    tools: setup.tools,
    ...setup.template,
  });
  return client;
}

async function collect<T>(events: AsyncIterable<T>): Promise<T[]> {
  const all: T[] = [];
  for await (const event of events) all.push(event);
  return all;
}

const ask = async (client: BorrilClient, instanceId: string, message: string) =>
  collect(client.dispatchStream(instanceId, "chat", { message }));

const textOf = (events: BorrilEvent[]) => events.map((event) => event.textDelta ?? "").join("");

function interactionOf(events: BorrilEvent[]): Record<string, unknown> {
  const last = events.at(-1);
  assert.equal(last?.type, "turn.suspended");
  return last.data.interaction as Record<string, unknown>;
}

async function eventually(check: () => Promise<boolean>, what: string): Promise<void> {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (await check()) return;
    await sleep(50);
  }
  assert.fail(`timed out waiting until ${what}`);
}

function noteTools(writes: string[]): AnyTool[] {
  return [
    tool({
      name: "write_note",
      description: "Write a note.",
      params: { text: s.string() },
      concurrency: Concurrency.EXCLUSIVE,
      permission: Permission.ASK,
      run: ({ text }) => {
        writes.push(text);
        return "written";
      },
    }) as AnyTool,
    tool({
      name: "erase_notes",
      description: "Erase every note.",
      concurrency: Concurrency.EXCLUSIVE,
      run: () => {
        writes.length = 0;
        return "erased";
      },
    }) as AnyTool,
  ];
}

const DAEMON_TESTS = {
  skip: existsSync(BORRILD) ? false : "build borrild: cargo build --bin borrild",
  timeout: 120_000,
};

describe("client against the daemon", DAEMON_TESTS, () => {
  let directory = "";
  const runtimeDirectory = process.env.XDG_RUNTIME_DIR;

  before(() => {
    directory = mkdtempSync(join(tmpdir(), "borril-client-e2e-"));
    const runtime = join(directory, "runtime");
    mkdirSync(runtime, { mode: 0o700 });
    process.env.XDG_RUNTIME_DIR = runtime;
  });

  after(() => {
    if (runtimeDirectory === undefined) delete process.env.XDG_RUNTIME_DIR;
    else process.env.XDG_RUNTIME_DIR = runtimeDirectory;
    rmSync(directory, { recursive: true, force: true });
  });

  test("a turn streams, runs its tool and is stored", async (t) => {
    const add = tool({
      name: "add",
      description: "Add two numbers.",
      params: { a: s.integer(), b: s.integer() },
      permission: Permission.ALLOW,
      run: ({ a, b }) => a + b,
    }) as AnyTool;
    const client = await connected(t, {
      replies: [[["add", { a: 2, b: 3 }]], "It is 5."],
      tools: [add],
    });
    const events = await ask(client, "bot:alice", "2 + 3?");
    assert.equal(textOf(events), "It is 5.");
    assert.equal(events.at(-1)?.type, "turn.completed");
    const turnId = events.at(-1)?.turnId ?? "";

    const record = await client.waitTurn("bot:alice", turnId, { timeoutMs: 5000 });
    assert.equal(record.type, "turn.completed");
    const { found, instance, activeSubagents } = await client.inspect("bot:alice");
    assert.equal(found, true);
    assert.equal(instance?.instanceId, "bot:alice");
    assert.equal(activeSubagents, 0);
    const history = await client.instanceHistory("bot:alice");
    assert.ok(history.entries.length >= 4);
    assert.deepEqual(
      (await client.listInstances({ templateId: "bot" })).map((state) => state.instanceId),
      ["bot:alice"],
    );
    assert.equal((await client.listInstances({ key: "nobody" })).length, 0);

    const metrics = await client.metricsSummary({ instanceId: "bot:alice", groupBy: "model" });
    assert.equal(metrics.totalCalls, 2);
    assert.equal(metrics.groups.length, 1);
    const traces = await client.queryTraces({ instanceId: "bot:alice" });
    assert.ok(traces.traces.length > 0);
    assert.equal(traces.traces[0]?.instanceId, "bot:alice");

    const stats = await client.daemonStats();
    assert.equal(stats.status, "ok");
    assert.equal(stats.registeredCounts.templates, 1);
    const listing = await client.registryList();
    assert.ok(listing.tools?.some(({ name }) => name === "add"));
    assert.equal(listing.templates?.[0]?.id, "bot");
    assert.equal(listing.templates?.[0]?.primaryModel.model, "x");
    assert.equal(listing.providers?.[0]?.kind, "scripted");
    assert.ok((await client.commandList({ templateId: "bot" })).length > 0);
    assert.deepEqual(await client.prewarm("bot:alice"), { status: "ready" });
    assert.equal((await client.cancel("bot:alice")).cancelled, false);
    assert.equal((await client.steer("bot:alice", "hm")).applied, false);
    assert.equal((await client.modelStatus("bot", "alice")).current.model, "x");
    assert.equal((await client.userDailySpend("alice")).key, "alice");
    assert.equal((await client.userSetDailySpendCap("alice", 2)).capUsd, 2);
  });

  test("undo, redo, edit and fork move the conversation", async (t) => {
    const client = await connected(t, { replies: ["One.", "Two.", "Two again."] });
    await ask(client, "bot:u", "first");
    const second = await ask(client, "bot:u", "second");
    const turnId = second.at(-1)?.turnId ?? "";
    const undone = await client.undo("bot:u");
    assert.deepEqual(undone.turnIds, [turnId]);
    assert.ok(undone.opId);
    assert.deepEqual((await client.redo("bot:u")).turnIds, [turnId]);
    const edited = await client.edit("bot:u", turnId, "chat", { message: "second, better" });
    assert.deepEqual(edited.undone.turnIds, [turnId]);
    assert.equal((await client.waitTurn("bot:u", edited.turnId)).type, "turn.completed");
    assert.deepEqual(await client.fork("bot:u", "bot:copy"), { ok: true });
    assert.equal((await client.inspect("bot:copy")).found, true);
    await assert.rejects(client.fork("bot:u", "bot:copy"), BorrilRpcError);
  });

  test("a line runs as a command or starts a turn", async (t) => {
    const client = await connected(t, { replies: ["Hi."] });
    const turn = await client.dispatchLine("bot:u", "chat", "hello");
    assert.equal(turn.command, null);
    assert.ok(turn.turnId);
    await client.waitTurn("bot:u", turn.turnId);
    const command = await client.dispatchLine("bot:u", "chat", "/undo");
    assert.equal(command.turnId, null);
    assert.equal(command.command?.name, "undo");
    assert.equal(command.command?.isError, false);
    await assert.rejects(client.dispatchLine("bot:u", "chat", "/nonsense"), BorrilRpcError);
  });

  test("a suspended session leaves memory and its resumed turn streams", async (t) => {
    const writes: string[] = [];
    const client = await connected(t, {
      replies: [[["write_note", { text: "hi" }]], "Noted."],
      tools: noteTools(writes),
      template: { idleEvictMs: 100 },
    });
    const interaction = interactionOf(await ask(client, "bot:u", "Write it."));
    assert.deepEqual(writes, []);
    await eventually(
      async () => (await client.inspect("bot:u")).instance?.resident === false,
      "the session leaves memory",
    );
    const { instance } = await client.inspect("bot:u");
    assert.equal(instance?.lifecycle, "suspended");
    const interactionId = String(interaction.interaction_id);
    const resumed = await collect(
      client.resumeStream("bot:u", interactionId, ResumeDecision.approve()),
    );
    assert.equal(textOf(resumed), "Noted.");
    assert.equal(resumed.at(-1)?.type, "turn.completed");
    assert.deepEqual(writes, ["hi"]);
  });

  test("cancelling a turn aborts its tool and fails its stream", async (t) => {
    const started = Promise.withResolvers<void>();
    const aborted = Promise.withResolvers<void>();
    const slow = tool({
      name: "slow_job",
      description: "Slow cancellable job.",
      timeoutMs: 10_000,
      permission: Permission.ALLOW,
      run: async (_args, ctx) => {
        started.resolve();
        ctx.signal.addEventListener("abort", () => aborted.resolve(), { once: true });
        await sleep(10_000, undefined, { signal: ctx.signal });
      },
    }) as AnyTool;
    const client = await connected(t, { replies: [[["slow_job", {}]]], tools: [slow] });
    const streaming = ask(client, "bot:u", "go");
    await started.promise;
    const cancelled = await client.cancel("bot:u");
    assert.equal(cancelled.cancelled, true);
    await aborted.promise;
    const last = (await streaming).at(-1);
    assert.equal(last?.type, "turn.failed");
    assert.equal(last?.data.code, "Cancelled");
  });

  test("idle streams stop on return() and on their signal, and the daemon drops them", async (t) => {
    const client = await connected(t, { replies: ["Still here."] });
    const sent: [string, Record<string, unknown>][] = [];
    const rpc = client._rpc.bind(client);
    client._rpc = async (method, params, options) => {
      const reply = await rpc(method, params, options);
      sent.push([method, reply]);
      return reply;
    };
    const opened: ((signal?: AbortSignal) => AsyncGenerator<unknown, void, undefined>)[] = [
      (signal) => client.subscribeStream("bot:idle", { idleTimeoutMs: null, signal }),
      (signal) => client.watch("bot:idle", { signal }),
    ];
    for (const open of opened) {
      const returned = open();
      const waiting = returned.next();
      await sleep(100);
      await returned.return();
      assert.deepEqual(await waiting, { done: true, value: undefined });

      const controller = new AbortController();
      const aborted = open(controller.signal);
      const pending = aborted.next();
      await sleep(100);
      const reason = new Error("browser closed the tab");
      controller.abort(reason);
      await assert.rejects(pending, (error) => error === reason);
    }
    const unsubscribed = () => sent.filter(([method]) => method === "instance.unsubscribe");
    await eventually(async () => unsubscribed().length === 4, "every subscription is cancelled");
    assert.ok(unsubscribed().every(([, reply]) => reply.removed === true));
    assert.equal(client._streams.size, 0);
    assert.equal(client._subscribers.size, 0);
    assert.equal(client._watches.size, 0);
    assert.equal(textOf(await ask(client, "bot:idle", "there?")), "Still here.");
  });

  test("a client joins the app that holds the database, and an observer only watches", async (t) => {
    const db = join(directory, "app.db");
    const app = await connected(t, { replies: ["From the app.", "From the client."], db });
    const socket = attachSocketPath(db);
    assert.ok(socket.startsWith(join(directory, "runtime")));
    assert.ok(existsSync(socket));

    const client = attach(db, { label: "notebook" });
    t.after(() => client.close());
    await client.connect();
    const seen: WatchEvent[] = [];
    const following = (async () => {
      let finished = 0;
      for await (const event of client.watch("bot:u1")) {
        seen.push(event);
        if (event.type === "turn_finished") finished += 1;
        if (finished === 2) return;
      }
    })();
    await sleep(200);
    assert.equal(textOf(await ask(app, "bot:u1", "hello")), "From the app.");
    assert.ok(await client.dispatch("bot:u1", "chat", { message: "hi" }));
    await following;
    assert.deepEqual(
      seen.filter((event) => event.type === "message_end").map((event) => event.data.text),
      ["From the app.", "From the client."],
    );
    assert.ok(seen.some((event) => event.type === "usage"));
    await assert.rejects(
      client.upsertTemplate({ id: "other", model: "scripted/x" }),
      (error) => error instanceof BorrilRpcError && /only the host/.test(error.message),
    );

    const viewer = attach(db, { readOnly: true });
    t.after(() => viewer.close());
    await viewer.connect();
    await assert.rejects(viewer.dispatch("bot:u1", "chat", { message: "no" }), BorrilRpcError);

    await viewer.close();
    await client.close();
    await app.close();
    assert.equal(existsSync(socket), false);
  });

  test("answers carry the principal they were given for", async (t) => {
    const client = await connected(t, {
      replies: [[["write_note", { text: "x" }]], "Done."],
      tools: noteTools([]),
    });
    const interaction = interactionOf(
      await collect(
        client.actingAs("alice").dispatchStream("bot:team", "chat", { message: "Write." }),
      ),
    );
    const { latestSeq } = await client.eventsSince("bot:team");
    const { turnId } = await client
      .actingAs("bob")
      .resume("bot:team", String(interaction.interaction_id), ResumeDecision.approve());
    await client.waitTurn("bot:team", turnId, { afterSeq: latestSeq });
    const { events } = await client.eventsSince("bot:team");
    const answered = events.filter((record) => record.type === "interaction.answered");
    assert.deepEqual(
      answered.map((record) => record.data.principal),
      ["bob"],
    );
    const { entries } = await client.instanceHistory("bot:team");
    const users = entries.filter((entry) => JSON.stringify(entry).includes('"UserInput"'));
    assert.equal(users.length, 1);
    assert.match(JSON.stringify(users[0]), /"principal":"alice"/);
  });

  test("sessions export and delete their data and subagents", async (t) => {
    const client = await connected(t, {
      replies: [
        [["spawn_subagent", { template_id: "researcher", brief: "Find the release date." }]],
        "It ships in May.",
        "The researcher says May.",
        "Hello again.",
      ],
      template: { subagents: ["researcher"], permissionMode: PermissionMode.ALLOW_ALL },
    });
    await client.upsertTemplate({ id: "researcher", model: "scripted/x" });
    const events = await ask(client, "bot:alice", "When does it ship?");
    assert.match(textOf(events), /The researcher says May\.$/);
    await client.vaultInsert({
      entryId: "v_alice",
      instanceId: "bot:alice",
      content: "alice prefers marmalade",
      sourceTurnId: "t1",
    });
    const [memory] = await client.vaultRecall("bot:alice", "marmalade");
    assert.equal(memory?.id, "v_alice");
    assert.deepEqual(await client.vaultRecordCitation("v_alice"), { ok: true });

    await client.notebookPut("bot:alice", "plan.md", "ship in May");
    const exported = await client.instanceExport("bot", "alice");
    assert.ok(exported);
    assert.deepEqual(
      exported.notebook.map(({ path, content }) => [path, content]),
      [["plan.md", "ship in May"]],
    );
    assert.equal(exported.instanceId, "bot:alice");
    assert.ok(exported.history.length > 0);
    assert.equal(exported.vault.length, 1);
    assert.ok((exported.vault[0]?.citationCount ?? 0) >= 1);
    assert.equal(exported.subagents.length, 1);
    assert.equal(exported.subagents[0]?.record.task, "Find the release date.");
    assert.ok((exported.subagents[0]?.export.history.length ?? 0) > 0);
    const [subagent] = await client.subagentList("bot", "alice");
    assert.equal(subagent?.task, "Find the release date.");

    const deleted = await client.instanceDelete("bot", "alice");
    assert.equal(deleted.existed, true);
    assert.equal(deleted.vaultEntries, 1);
    assert.equal(deleted.notebookDocuments, 1);
    assert.equal(deleted.subagents.length, 1);
    assert.equal(await client.instanceExport("bot", "alice"), null);
    assert.deepEqual(await client.subagentList("bot", "alice"), []);
    assert.deepEqual(await client.vaultRecall("bot:alice", "marmalade"), []);
    assert.equal((await client.instanceDelete("bot", "alice")).existed, false);

    assert.equal(textOf(await ask(client, "bot:alice", "Hello?")), "Hello again.");
    const fresh = await client.instanceExport("bot", "alice");
    assert.ok(fresh);
    assert.doesNotMatch(JSON.stringify(fresh.history), /When does it ship/);
  });

  test("deleting an agent or a user keeps everyone else's sessions", async (t) => {
    const client = await connected(t, { replies: ["1.", "2.", "3.", "4.", "5."] });
    await client.upsertTemplate({ id: "notes", model: "scripted/x" });
    for (const session of ["bot:alice", "bot:bob", "notes:alice", "notes:bob"]) {
      await ask(client, session, "Hello");
    }
    const { agent, deleted } = await client.deleteAgent("bot");
    assert.equal(agent, "bot");
    assert.deepEqual(
      deleted.map((report) => report.instanceId),
      ["bot:alice", "bot:bob"],
    );
    assert.equal(await client.instanceExport("bot", "bob"), null);
    assert.deepEqual((await client.deleteAgent("bot")).deleted, []);
    assert.deepEqual(
      (await client.instanceDeleteKey("alice")).map((report) => report.instanceId),
      ["notes:alice"],
    );
    assert.notEqual(await client.instanceExport("notes", "bob"), null);
    assert.equal(textOf(await ask(client, "bot:alice", "Hello?")), "5.");
  });

  test("notebook documents, uploads and sent files", async (t) => {
    const client = await connected(t, {
      replies: [
        [
          ["write", { path: "summary.md", content: "# Summary\nAll checks green.\n" }],
          ["send_file", { path: "%/summary.md", caption: "Final summary" }],
        ],
        "Done and delivered.",
      ],
      template: {
        notebook: new NotebookConfig({
          routeUploadsOverBytes: 64,
          expandMacros: true,
          sendFile: true,
        }),
      },
    });
    const seeded = await client.notebookPut("bot:ada", "heartbeat.md", "- check inbox\n", {
      pinned: true,
    });
    assert.equal(seeded.pinned, true);
    assert.equal(seeded.lastWriter, "user");
    await client.notebookPut("bot:ada", "checklist.md", "Verify all outputs.");
    const stored = await client.notebookGet("bot:ada", "heartbeat.md");
    assert.equal(stored?.content, "- check inbox\n");
    assert.equal(await client.notebookGet("bot:ada", "nothing.md"), null);
    assert.deepEqual(
      (await client.notebookPinned("bot:ada")).map((doc) => doc.path),
      ["heartbeat.md"],
    );
    assert.deepEqual(
      (await client.notebookList("bot:ada")).map((entry) => entry.path),
      ["checklist.md", "heartbeat.md"],
    );
    const usage = await client.notebookUsage("bot:ada");
    assert.equal(usage.fileCount, 2);
    assert.ok(usage.totalBytes > 0);

    const upload = ContentPart.fromText(
      `<file path="logs/run.log">\n${"INFO ok line\n".repeat(10)}</file>`,
    );
    await collect(
      client.dispatchStream(
        "bot:ada",
        "chat",
        { message: "Run %checklist on the attached log" },
        { attachments: [upload] },
      ),
    );
    const { events } = await client.eventsSince("bot:ada");
    const files = events.filter((record) => record.type === "file.sent");
    assert.equal(files.length, 1);
    assert.equal(files[0]?.data.filename, "summary.md");
    const artifactId = String(files[0]?.data.artifact_id);
    const { found, artifact } = await client.getArtifact(artifactId);
    assert.equal(found, true);
    assert.match(artifact?.content ?? "", /All checks green\./);
    const partial = await client.getArtifact(artifactId, { maxBytes: 4 });
    assert.equal(partial.artifact?.truncated, true);
    assert.ok(
      (await client.listArtifacts("bot:ada")).some((item) => item.artifactId === artifactId),
    );
    assert.equal((await client.getArtifact("art_missing")).found, false);

    await client.fork("bot:ada", "bot:ada-fork");
    const forked = await client.notebookGet("bot:ada-fork", "heartbeat.md");
    assert.equal(forked?.content, "- check inbox\n");
    assert.equal(forked?.pinned, true);
    const uploaded = await client.notebookGet("bot:ada", "uploads/run.log");
    assert.match(uploaded?.content ?? "", /INFO ok line/);

    for (const expectedRev of ["", "deadbeef"]) {
      await assert.rejects(
        client.notebookPut("bot:ada", "heartbeat.md", "no\n", { pinned: true, expectedRev }),
        BorrilRpcError,
      );
    }
    const updated = await client.notebookPut("bot:ada", "heartbeat.md", "- check alerts\n", {
      pinned: true,
      expectedRev: seeded.rev,
    });
    assert.match(updated.content, /check alerts/);
    assert.equal(await client.notebookDelete("bot:ada", "checklist.md"), true);
    assert.equal(await client.notebookDelete("bot:ada", "checklist.md"), false);
  });

  test("a proactive check skips an empty heartbeat document at no cost", async (t) => {
    const client = await connected(t, {
      replies: ['{"act": true, "message": "Check pending alert."}', "Alert handled."],
      template: {
        notebook: new NotebookConfig(),
        time: new TimeSettings({ proactive: new Proactive({ heartbeatDoc: "heartbeat.md" }) }),
      },
    });
    const missing = await client.proactiveCheck("bot", "ada");
    assert.equal(missing.outcome, "skipped");
    assert.equal(missing.reason, "empty_heartbeat");
    await client.notebookPut("bot:ada", "heartbeat.md", "  \n\t ", { pinned: true });
    assert.equal((await client.proactiveCheck("bot", "ada")).reason, "empty_heartbeat");
    await client.notebookPut("bot:ada", "heartbeat.md", "- Check pending alert\n", {
      pinned: true,
    });
    const acted = await client.proactiveCheck("bot", "ada");
    assert.equal(acted.outcome, "acted");
    assert.ok(acted.turnId);
  });

  test("the host sets permission modes and time zones", async (t) => {
    const client = await connected(t, {
      replies: [],
      tools: noteTools([]),
      template: { permissionMode: PermissionMode.ASK },
    });
    const listed = await client.registryList({ include: ["tools"] });
    const byName = new Map(listed.tools?.map((entry) => [entry.name, entry]));
    assert.equal(byName.get("erase_notes")?.permission, "ask_if_mutating");
    assert.equal(byName.get("write_note")?.approval, true);
    assert.equal(await client.templatePermissionMode("bot"), PermissionMode.ASK);
    assert.equal(await client.permissionMode("bot", "u"), PermissionMode.ASK);
    assert.equal(
      await client.setPermissionMode("bot", "u", PermissionMode.ALLOW_ALL),
      PermissionMode.ALLOW_ALL,
    );
    assert.equal(await client.setPermissionMode("bot", "u", null), PermissionMode.ASK);
    await client.setTemplatePermissionMode("bot", PermissionMode.PLAN);
    assert.equal(await client.permissionMode("bot", "u"), PermissionMode.PLAN);
    assert.equal(await client.setTimezone("bot", "u", "europe/berlin"), "Europe/Berlin");
    await assert.rejects(client.setTimezone("bot", "u", "Mars/Base"), BorrilRpcError);
  });

  test("the host adds rules, and a session grant skips later asks", async (t) => {
    const writes: string[] = [];
    const client = await connected(t, {
      replies: [
        [["write_note", { text: "one" }]],
        "First.",
        [["write_note", { text: "two" }]],
        "Second.",
        [["erase_notes", {}]],
        "Refused.",
      ],
      tools: noteTools(writes),
      template: { permissionMode: PermissionMode.ALLOW_ALL },
    });
    const developer = { scope: RuleScope.DEVELOPER };
    const rules = async () =>
      (await client.permissionRules("bot", "u")).map(({ scope, rule }) => `${scope} ${rule}`);
    assert.equal(await client.addPermissionRule("bot", "u", "erase_notes=deny", developer), true);
    assert.equal(await client.addPermissionRule("bot", "u", "write_note=ask"), true);
    assert.deepEqual(await rules(), ["conversation write_note=ask", "developer erase_notes=deny"]);
    await assert.rejects(client.addPermissionRule("bot", "u", "bash("), BorrilRpcError);

    const interaction = interactionOf(await ask(client, "bot:u", "Write one."));
    const interactionId = String(interaction.interaction_id);
    assert.equal(
      await client.suggestRule("bot", "u", "write_note", { text: "one" }, { interactionId }),
      "write_note=allow",
    );
    assert.equal(await client.removePermissionRule("bot", "u", "write_note=ask"), true);
    assert.equal(await client.removePermissionRule("bot", "u", "write_note=ask"), false);
    assert.deepEqual(await rules(), ["developer erase_notes=deny"]);
    const grant = ResumeDecision.approveForSession();
    await assert.rejects(client.resume("bot:u", "int_missing", grant), BorrilRpcError);
    const first = await collect(client.resumeStream("bot:u", interactionId, grant));
    assert.equal(textOf(first), "First.");
    assert.equal(textOf(await ask(client, "bot:u", "Write two.")), "Second.");
    assert.deepEqual(writes, ["one", "two"]);

    assert.equal(textOf(await ask(client, "bot:u", "Erase them.")), "Refused.");
    assert.deepEqual(writes, ["one", "two"]);
  });

  test("a message queued behind an approval outlives its idle timeout", async (t) => {
    const client = await connected(t, {
      replies: [[["write_note", { text: "A" }]], "Refund done.", "Second answered."],
      tools: noteTools([]),
    });
    const interaction = interactionOf(await ask(client, "bot:u", "Refund A."));
    const interactionId = String(interaction.interaction_id);
    let done = false;
    const second = collect(
      client.dispatchStream(
        "bot:u",
        "chat",
        { message: "Second message." },
        { idleTimeoutMs: 300 },
      ),
    ).finally(() => {
      done = true;
    });
    await sleep(1200);
    assert.equal(done, false);
    const first = await collect(
      client.resumeStream("bot:u", interactionId, ResumeDecision.approve()),
    );
    assert.equal(textOf(first), "Refund done.");
    assert.equal(textOf(await second), "Second answered.");
  });

  test("plan mode refuses writes until a person approves the plan", async (t) => {
    const writes: string[] = [];
    const client = await connected(t, {
      replies: [
        [["write_note", { text: "early" }]],
        [["propose_plan", { plan: "1. Write the note." }]],
        "Revising.",
        [["propose_plan", { plan: "1. Write it short." }]],
        [["write_note", { text: "short" }]],
        "Written.",
      ],
      tools: noteTools(writes),
      template: { tools: ["write_note", "propose_plan"] },
    });
    await client.setPermissionMode("bot", "u", PermissionMode.PLAN);
    const proposal = interactionOf(await ask(client, "bot:u", "Plan a note."));
    assert.equal((proposal.payload as Record<string, unknown>).plan, "1. Write the note.");
    assert.deepEqual(writes, []);
    const rejected = await collect(
      client.resumeStream(
        "bot:u",
        String(proposal.interaction_id),
        ResumeDecision.reject("Shorter."),
      ),
    );
    assert.equal(textOf(rejected), "Revising.");
    assert.equal(await client.permissionMode("bot", "u"), PermissionMode.PLAN);

    const shorter = interactionOf(await ask(client, "bot:u", "Try again."));
    const approved = await collect(
      client.resumeStream(
        "bot:u",
        String(shorter.interaction_id),
        ResumeDecision.approvePlan(PermissionMode.ALLOW_ALL),
      ),
    );
    assert.equal(textOf(approved), "Written.");
    assert.deepEqual(writes, ["short"]);
    assert.equal(await client.permissionMode("bot", "u"), PermissionMode.ALLOW_ALL);
  });

  test("schedules are created, listed, cancelled and fire", async (t) => {
    const client = await connected(t, {
      replies: ["Followed up."],
      template: { time: new TimeSettings({ scheduling: true }) },
    });
    const hourly = await client.scheduleCreate("bot", "planner", "Send the digest.", {
      every: "1h",
    });
    assert.equal(hourly.kind, "every");
    assert.equal(hourly.createdBy, "host");
    assert.equal(hourly.intervalMs, 3_600_000);
    assert.equal(hourly.instanceId, "bot:planner");
    assert.deepEqual(hourly.message, { message: "Send the digest." });
    const at = new Date(Date.now() + 7_200_000);
    const later = await client.scheduleCreate("bot", "planner", "Check the export.", { at });
    assert.equal(later.kind, "once");
    assert.equal(later.nextFireAtMs, at.getTime());
    assert.deepEqual(
      (await client.scheduleList("bot", "planner")).map((schedule) => schedule.id),
      [hourly.id, later.id],
    );
    assert.equal(await client.scheduleCancel("bot", "planner", later.id), true);
    assert.equal(await client.scheduleCancel("bot", "planner", later.id), false);
    assert.equal(await client.scheduleCancel("bot", "planner", hourly.id), true);
    await assert.rejects(
      client.scheduleCreate("bot", "planner", "x", { every: 10 }),
      BorrilRpcError,
    );

    const watching = collect(client.subscribeStream("bot:planner", { untilTerminal: true }));
    await sleep(200);
    const soon = await client.scheduleCreate("bot", "planner", "Follow up now.", { delay: 50 });
    const last = (await watching).at(-1);
    assert.equal(last?.type, "turn.completed");
    assert.ok(last?.turnId?.endsWith(`${soon.id}_1`));
    assert.deepEqual(await client.scheduleList("bot", "planner"), []);
  });

  test("a subscription sees scheduled turns after the session hibernates", async (t) => {
    const client = await connected(t, {
      replies: ["Hello.", "Checked."],
      template: { idleEvictMs: 300 },
    });
    await ask(client, "bot:watched", "Hello.");
    await eventually(
      async () => (await client.inspect("bot:watched")).instance?.lifecycle === "hibernated",
      "the session hibernates",
    );
    const { instance } = await client.inspect("bot:watched");
    const watching = collect(
      client.subscribeStream("bot:watched", {
        afterSeq: instance?.latestEventSeq,
        subscribeDeltas: false,
        untilTerminal: true,
        idleTimeoutMs: 10_000,
      }),
    );
    await sleep(200);
    const schedule = await client.scheduleCreate("bot", "watched", "Check.", { delay: 50 });
    assert.ok((await watching).at(-1)?.turnId?.endsWith(`${schedule.id}_1`));
  });

  test("a quiet turn outlives the stream's idle timeout", async (t) => {
    const slow = tool({
      name: "think",
      description: "Think for a while.",
      permission: Permission.ALLOW,
      run: async () => {
        await sleep(1000);
        return "thought";
      },
    }) as AnyTool;
    const client = await connected(t, {
      replies: [[["think", {}]], "Slow but done."],
      tools: [slow],
      options: { streamIdleTimeoutMs: 200 },
    });
    assert.equal(textOf(await ask(client, "bot:u", "Think.")), "Slow but done.");
  });

  test("a missing daemon is reported", async () => {
    const client = BorrilClient.connectUds(join(directory, "nothing.sock"), {
      autoReconnect: false,
    });
    await assert.rejects(client.connect(), BorrilNotFoundError);
    await client.close();
  });
});
