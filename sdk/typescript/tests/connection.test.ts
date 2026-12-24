import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { connect as connectTo, createServer, type Server, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { describe, type TestContext, test } from "node:test";
import { setImmediate as nextTurn, setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { BorrilClient } from "../src/client.ts";
import {
  _findBorrildBin,
  _overloadRetryDelayMs,
  _verifySameSocket,
  _verifySocketOwner,
  AsyncQueue,
  attachSocketPath,
  type BeforeToolInput,
  type ConnectionOptions,
  type ConnectionScope,
  principalStorage,
  QueueReader,
  StreamClosed,
  SubscriberSlot,
  WatchSlot,
} from "../src/connection.ts";
import { ToolResult } from "../src/events.ts";
import { Plugin } from "../src/plugins.ts";
import type { ProactiveEvent } from "../src/proactive.ts";
import { Skill } from "../src/skills.ts";
import { type AnyTool, tool } from "../src/tools.ts";
import {
  BorrilConnectionLost,
  BorrilEvent,
  BorrilProtocolError,
  BorrilRpcError,
  ContentPart,
  GateResult,
  ModelPolicy,
  ModelPricing,
  ModelRef,
  Port,
  ProviderSpec,
  SuspendResult,
  Template,
} from "../src/types.ts";
import {
  BorrilError,
  BorrilNotFoundError,
  BorrilPermissionError,
  BorrilTimeoutError,
  BorrilValueError,
  defaultLogger,
  encodeFrame,
  type Logger,
  MIN_PROTOCOL_VERSION,
  OVERLOADED_CODE,
  PROTOCOL_VERSION,
  readFrame,
  WireError,
} from "../src/wire.ts";

type Wire = Record<string, unknown>;
type Answer = (params: Wire, peer: Peer) => Wire | undefined | Promise<Wire | undefined>;

const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const BORRILD = join(REPO_ROOT, "target/debug/borrild");
const PROBE = join(REPO_ROOT, "crates/borril-plugins/tests/fixtures/probe.wasm");
const CLIENT_MODULE = new URL("../src/client.ts", import.meta.url).href;
const needsDaemon = existsSync(BORRILD) ? false : "target/debug/borrild is not built";
const INSTANCE = "a:u";

class Refusal extends Error {
  readonly code: number;
  readonly data: unknown;

  constructor(code: number, message: string, data: unknown = null) {
    super(message);
    this.code = code;
    this.data = data;
  }
}

class Peer {
  readonly socket: Socket;
  readonly requests: { method: string; params: Wire; principal: unknown }[] = [];
  readonly notifications: { method: string; params: Wire }[] = [];
  readonly replies: Wire[] = [];
  stalled: Promise<void> = Promise.resolve();

  constructor(socket: Socket) {
    this.socket = socket;
    socket.on("error", () => {});
  }

  send(...frames: Wire[]): void {
    this.socket.write(
      Buffer.concat(frames.map((frame) => encodeFrame({ jsonrpc: "2.0", ...frame }))),
    );
  }

  notify(method: string, params: Wire): void {
    this.send({ method, params });
  }

  methods(): string[] {
    return this.requests.map(({ method }) => method);
  }

  async reply(id: unknown): Promise<Wire> {
    await until(() => this.replies.some((frame) => frame.id === id));
    return this.replies.find((frame) => frame.id === id) as Wire;
  }
}

class FakeDaemon {
  readonly directory = mkdtempSync(join(tmpdir(), "borril-ts-conn-"));
  readonly socket = join(this.directory, "d.sock");
  readonly peers: Peer[] = [];
  readonly answers = new Map<string, Answer>();
  hello: Wire = {};
  #server: Server | null = null;

  static async start(t: TestContext): Promise<FakeDaemon> {
    const daemon = new FakeDaemon();
    t.after(async () => {
      await daemon.stop();
      rmSync(daemon.directory, { recursive: true, force: true });
    });
    await daemon.listen();
    return daemon;
  }

  async listen(): Promise<void> {
    const server = createServer((socket) => {
      const peer = new Peer(socket);
      this.peers.push(peer);
      this.#serve(peer).catch(() => {});
    });
    this.#server = server;
    await new Promise<void>((resolve) => {
      server.listen(this.socket, resolve);
    });
  }

  async stop(): Promise<void> {
    const server = this.#server;
    this.#server = null;
    for (const peer of this.peers) peer.socket.destroy();
    if (server === null) return;
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
    });
  }

  peer(index = -1): Peer {
    const peer = this.peers.at(index);
    assert.ok(peer);
    return peer;
  }

  async #serve(peer: Peer): Promise<void> {
    for (;;) {
      const frame = await readFrame(peer.socket);
      await peer.stalled;
      if (frame === null) return;
      const { id, method, params, principal } = frame;
      if (typeof method !== "string") peer.replies.push(frame);
      else if (id === undefined) peer.notifications.push({ method, params: params as Wire });
      else {
        peer.requests.push({ method, params: params as Wire, principal });
        this.#answer(peer, id, method, params as Wire).catch(() => {});
      }
    }
  }

  async #answer(peer: Peer, id: unknown, method: string, params: Wire): Promise<void> {
    const answer = this.answers.get(method) ?? (() => this.#standard(method, params));
    try {
      const result = await answer(params, peer);
      if (result !== undefined) peer.send({ id, result });
    } catch (error) {
      if (!(error instanceof Refusal)) throw error;
      peer.send({ id, error: { code: error.code, message: error.message, data: error.data } });
    }
  }

  #standard(method: string, params: Wire): Wire {
    if (method !== "host.hello") return { ok: true, id: params.id ?? params.name };
    return {
      protocol_version: PROTOCOL_VERSION,
      server_protocol_version: PROTOCOL_VERSION,
      min_protocol_version: MIN_PROTOCOL_VERSION,
      host_id: params.host_id,
      role: params.role,
      conn_id: this.peers.length,
      daemon_boot_id: "boot",
      event_log: "log-1",
      reaped_orphans: [],
      max_inflight_requests: null,
      capabilities: { features: ["x"] },
      ...(params.scope !== undefined && { scope: params.scope }),
      ...this.hello,
    };
  }
}

function recorder(): { logger: Logger; lines: [string, string][]; fields: unknown[] } {
  const lines: [string, string][] = [];
  const fields: unknown[] = [];
  const write = (level: string) => (message: string, extra?: unknown) => {
    lines.push([level, message]);
    fields.push(extra);
  };
  const logger: Logger = {
    debug: write("debug"),
    info: write("info"),
    warn: write("warn"),
    error: write("error"),
  };
  return { logger, lines, fields };
}

async function until(ready: () => boolean, timeoutMs = 5000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!ready()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${ready}`);
    await sleep(5);
  }
}

async function within<T>(work: Promise<T>, milliseconds: number): Promise<T> {
  const stop = new AbortController();
  const late = sleep(milliseconds, undefined, { signal: stop.signal }).then(
    () => {
      throw new Error(`not settled within ${milliseconds} ms`);
    },
    () => undefined as never,
  );
  try {
    return await Promise.race([work, late]);
  } finally {
    stop.abort();
  }
}

async function open(
  t: TestContext,
  daemon: FakeDaemon,
  options: ConnectionOptions = {},
  setUp: (client: BorrilClient) => void = () => {},
): Promise<BorrilClient> {
  const client = new BorrilClient({
    socket: daemon.socket,
    logger: recorder().logger,
    ...options,
  });
  t.after(() => client.close({ drainTimeoutMs: 50 }));
  setUp(client);
  await client.connect();
  return client;
}

function stub(answer: (method: string, params: Wire) => Wire | Promise<Wire> = () => ({})) {
  const client = new BorrilClient();
  const calls: [string, Wire][] = [];
  client._writer = new PassThrough();
  client._rpc = async (method, params) => {
    calls.push([method, params]);
    return answer(method, params);
  };
  return { client, calls };
}

function capture(client: BorrilClient): Wire[] {
  const sent: Wire[] = [];
  client._writer = new PassThrough();
  client._writeFrame = async (_writer, payload) => {
    encodeFrame(payload);
    sent.push(payload);
  };
  return sent;
}

function event(type: string, data: Wire = {}): BorrilEvent {
  return new BorrilEvent({ type, instanceId: INSTANCE, turnId: "t1", data });
}

function drain(slot: SubscriberSlot): (BorrilEvent | StreamClosed)[] {
  const items: (BorrilEvent | StreamClosed)[] = [];
  for (let item = slot.queue.tryGet(); item !== undefined; item = slot.queue.tryGet()) {
    items.push(item);
  }
  return items;
}

function typeOf(item: BorrilEvent | StreamClosed): string {
  return item instanceof BorrilEvent ? item.type : "closed";
}

function lookup(): AnyTool {
  return tool({
    name: "lookup",
    description: "Looks up a path.",
    paramsSchema: { type: "object", properties: { path: { type: "string" } } },
    run: (args) => args.path,
  });
}

function template(id: string, options: { gate?: boolean; provider?: string } = {}): Template {
  return new Template({
    id,
    persona: "Test",
    modelPolicy: new ModelPolicy({
      primary: new ModelRef({ provider: options.provider ?? "sp", model: "m" }),
    }),
    ports: [new Port({ id: "chat", hasVerifierGate: options.gate ?? false })],
  });
}

describe("subscriptions after a reconnect", () => {
  test("resubscribing uses each slot's cursor and options", async () => {
    let count = 0;
    const { client, calls } = stub(() => {
      count += 1;
      return { subscription_id: `sub-${count}` };
    });
    const first = new SubscriberSlot({
      turnId: "t1",
      subscribeDeltas: false,
      untilTerminal: true,
      afterSeq: 5,
    });
    const second = new SubscriberSlot();
    client._subscribeSlot(INSTANCE, first);
    client._subscribeSlot(INSTANCE, second);
    client._enqueueSubscriberEvent(second, event("turn.completed", { event_seq: 7 }));
    assert.deepEqual([first.afterSeq, second.afterSeq], [5, 7]);
    await client._resubscribe();
    assert.deepEqual(calls[0], [
      "instance.subscribe",
      {
        instance_id: INSTANCE,
        after_seq: 5,
        turn_id: "t1",
        subscribe_deltas: false,
        until_terminal: true,
        stream_id: first.streamId,
      },
    ]);
    assert.equal(calls[1]?.[1].after_seq, 7);
    assert.deepEqual([first.subscriptionId, second.subscriptionId], ["sub-1", "sub-2"]);
  });

  test("only the slot whose cursor expired ends", async () => {
    const { client } = stub((_method, params) => {
      if (params.instance_id === "a:gone") throw new BorrilRpcError(-32016, "cursor expired", null);
      return { subscription_id: "sub-kept" };
    });
    const gone = new SubscriberSlot({ afterSeq: 1 });
    const kept = new SubscriberSlot({ afterSeq: 2 });
    client._subscribeSlot("a:gone", gone);
    client._subscribeSlot("a:kept", kept);
    await client._resubscribe();
    assert.equal(client._subscribers.has("a:gone"), false);
    assert.equal(client._streams.has(gone.streamId), false);
    const [closed] = drain(gone);
    assert.ok(closed instanceof StreamClosed);
    assert.ok(closed.error instanceof BorrilRpcError);
    assert.equal(closed.error.code, -32016);
    assert.equal(kept.subscriptionId, "sub-kept");
  });

  test("a reconnect during a turn reports a gap", async () => {
    let running: string | null = "t1";
    const { client } = stub(() => ({ subscription_id: "sub", active_turn_id: running }));
    const followsAll = new SubscriberSlot();
    const followsIt = new SubscriberSlot({ turnId: "t1", untilTerminal: true });
    const others = [
      new SubscriberSlot({ turnId: "t2" }),
      new SubscriberSlot({ subscribeDeltas: false }),
    ];
    for (const slot of [followsAll, followsIt, ...others]) client._subscribeSlot(INSTANCE, slot);
    await client._resubscribe();
    for (const slot of [followsAll, followsIt]) {
      const [gap] = drain(slot);
      assert.ok(gap instanceof BorrilEvent);
      assert.deepEqual([gap.type, gap.turnId], ["stream.gap", "t1"]);
      assert.equal(gap.data.kind, "reconnected");
    }
    for (const slot of others) assert.deepEqual(drain(slot), []);
    running = null;
    await client._resubscribe();
    assert.deepEqual(drain(followsAll), []);
  });

  test("events of a failed resubscribe are kept", async () => {
    const slot = new SubscriberSlot();
    const { client } = stub(() => {
      client._enqueueSubscriberEvent(slot, event("turn.completed", { event_seq: 4 }));
      throw new BorrilConnectionLost("lost again");
    });
    client._subscribeSlot(INSTANCE, slot);
    await assert.rejects(client._resubscribe(), BorrilConnectionLost);
    assert.deepEqual(drain(slot).map(typeOf), ["turn.completed"]);
    assert.equal(slot.afterSeq, 4);
  });

  test("other errors fail the attempt and keep the slot", async () => {
    const { client } = stub(() => {
      throw new BorrilRpcError(-32603, "internal", null);
    });
    client._subscribeSlot(INSTANCE, new SubscriberSlot());
    await assert.rejects(client._resubscribe(), BorrilRpcError);
    assert.ok(client._subscribers.has(INSTANCE));
  });

  test("a watch closed in flight is unsubscribed, one still being opened is left alone", async () => {
    const watch = new WatchSlot({ watchId: "watch-old" });
    const { client, calls } = stub((method) => {
      if (method === "instance.watch") client._watches.set(INSTANCE, []);
      return { watch_id: "watch-new" };
    });
    client._watches.set(INSTANCE, [watch]);
    client._watches.set("a:opening", [new WatchSlot()]);
    await client._resubscribe();
    assert.deepEqual(calls, [
      ["instance.watch", { instance_id: INSTANCE }],
      ["instance.unsubscribe", { subscription_id: "watch-new" }],
    ]);
  });

  test("a new event log resets the cursors", () => {
    const client = new BorrilClient();
    const slot = new SubscriberSlot({ afterSeq: 9 });
    client._subscribeSlot(INSTANCE, slot);
    client._eventLog = "log-1";
    client._proactiveCursors.set("tpl", 3);
    client._adoptEventLog("log-1");
    assert.equal(slot.afterSeq, 9);
    client._adoptEventLog("log-2");
    assert.equal(slot.afterSeq, 0);
    assert.equal(client._proactiveCursors.size, 0);
  });
});

describe("subscriber queues", () => {
  test("a cursor that expires mid-stream ends the slot", () => {
    const client = new BorrilClient();
    const slot = new SubscriberSlot({ afterSeq: 4 });
    slot.subscriptionId = "sub-1";
    client._subscribeSlot(INSTANCE, slot);
    client._enqueueSubscriberEvent(
      slot,
      event("stream.gap", { kind: "events", skipped: 0, event_seq: 4 }),
    );
    assert.equal(client._subscribers.has(INSTANCE), false);
    assert.equal(slot.subscriptionId, null);
    const [closed, ...rest] = drain(slot);
    assert.ok(closed instanceof StreamClosed && closed.error instanceof BorrilRpcError);
    assert.equal(closed.error.code, -32016);
    assert.deepEqual(closed.error.data, { after_seq: 4 });
    assert.deepEqual(rest, []);
  });

  test("a full queue skips deltas, reports them and keeps other events", () => {
    const client = new BorrilClient();
    const slot = new SubscriberSlot({ limit: 16 });
    client._subscribeSlot(INSTANCE, slot);
    for (let seq = 1; seq <= 30; seq += 1) {
      client._enqueueSubscriberEvent(slot, event("tool.finished", { event_seq: seq }));
    }
    for (let i = 0; i < 3; i += 1) client._enqueueSubscriberEvent(slot, event("stream.delta"));
    const seqs: (number | null)[] = [];
    while (slot.queue.size > 1) seqs.push((slot.queue.tryGet() as BorrilEvent).eventSeq);
    assert.deepEqual(
      seqs,
      Array.from({ length: 29 }, (_, index) => index + 1),
    );
    client._enqueueSubscriberEvent(slot, event("turn.completed", { event_seq: 31 }));
    client._failPendingAndCloseSubscribers(new BorrilError("closed"));
    const rest = drain(slot);
    assert.deepEqual(rest.map(typeOf), ["tool.finished", "stream.gap", "turn.completed", "closed"]);
    assert.equal((rest[1] as BorrilEvent).data.skipped, 3);
    assert.equal((rest[1] as BorrilEvent).data.kind, "client_queue_full");
  });

  test("a waiting reader that gave up loses no item", async () => {
    const queue = new AsyncQueue<number>();
    const never = new AbortController().signal;
    const impatient = new QueueReader(queue, never, 10);
    for (let attempt = 0; attempt < 2; attempt += 1) {
      await assert.rejects(
        async () => impatient.next(),
        (error) => error instanceof BorrilTimeoutError && error.message.includes("0.01 seconds"),
      );
    }
    impatient.close();
    const stop = new AbortController();
    const stopped = new QueueReader(queue, stop.signal);
    const aborted = stopped.next();
    stop.abort(new Error("stop"));
    await assert.rejects(async () => aborted, /stop/);
    await assert.rejects(async () => stopped.next(), /stop/);
    queue.put(1);
    queue.put(2);
    const reader = new QueueReader(queue, never);
    assert.deepEqual([await reader.next(), await reader.next(), queue.size], [1, 2, 0]);
  });

  test("the idle timeout counts from the start of each wait", async () => {
    const queue = new AsyncQueue<number>();
    const reader = new QueueReader(queue, new AbortController().signal, 200);
    for (let item = 0; item < 4; item += 1) {
      const waiting = reader.next();
      await sleep(80);
      queue.put(item);
      assert.equal(await waiting, item);
    }
    const started = performance.now();
    await assert.rejects(async () => reader.next(), BorrilTimeoutError);
    assert.ok(performance.now() - started >= 195);
    reader.close();
  });

  test("the queue stays in order past its compaction threshold", () => {
    const queue = new AsyncQueue<number>();
    for (let i = 0; i < 5000; i += 1) queue.put(i);
    for (let i = 0; i < 5000; i += 1) {
      assert.equal(queue.tryGet(), i);
      queue.put(5000 + i);
    }
    for (let i = 5000; i < 10_000; i += 1) assert.equal(queue.tryGet(), i);
    assert.equal(queue.size, 0);
  });
});

describe("definitions kept for a reconnect", () => {
  test("one lost to a dropped connection is kept", async () => {
    const { client } = stub(() => {
      throw new BorrilConnectionLost("connection lost");
    });
    await assert.rejects(client.registerTool(lookup()), BorrilConnectionLost);
    const pricing = new ModelPricing({
      inputPerMtokUsd: 1,
      cachedReadPerMtokUsd: 0.1,
      cacheWritePerMtokUsd: 1.25,
      outputPerMtokUsd: 5,
    });
    await assert.rejects(client.registerPricing("m", pricing), BorrilConnectionLost);
    const plugin = new Plugin("lookups", { tools: [lookup()] });
    await assert.rejects(client.registerPlugin(plugin), BorrilConnectionLost);
    assert.ok(client._tools.has("lookup"));
    assert.ok(client._pricing.has("m"));
    assert.ok(client._plugins.has("lookups"));
  });

  test("one the daemon rejected is not", async () => {
    const { client } = stub(() => {
      throw new BorrilRpcError(-32602, "invalid", null);
    });
    await assert.rejects(client.registerTool(lookup()), BorrilRpcError);
    const plugin = new Plugin("lookups", { tools: [lookup()] });
    await assert.rejects(client.registerPlugin(plugin), BorrilRpcError);
    assert.equal(client._tools.size, 0);
    assert.equal(client._plugins.size, 0);
  });

  test("a plugin is sent once per connection until it changes", async () => {
    const { client, calls } = stub((_method, params) => ({
      ok: true,
      name: params.name,
      changed: true,
    }));
    const shared = lookup();
    const plugin = () => new Plugin("lookups", { tools: [shared] });
    assert.equal((await client.registerPlugin(plugin())).changed, true);
    const sent = calls.length;
    assert.deepEqual(await client.registerPlugin(plugin()), {
      ok: true,
      name: "lookups",
      changed: false,
    });
    assert.equal(calls.length, sent);
    const note = new Skill({ name: "notes", description: "Notes.", instructions: "Take notes." });
    await client.registerPlugin(new Plugin("lookups", { tools: [shared], skills: [note] }));
    assert.ok(calls.length > sent);
  });

  test("skills are read from disk again, or kept with a warning", async (t) => {
    const directory = mkdtempSync(join(tmpdir(), "borril-ts-skill-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    const path = join(directory, "notes");
    mkdirSync(path);
    const write = (body: string) =>
      writeFileSync(join(path, "SKILL.md"), `---\nname: notes\ndescription: Notes.\n---\n${body}`);
    write("First.");
    const { logger, lines } = recorder();
    const client = new BorrilClient({ logger });
    client.addSkill(Skill.fromPath(path));
    write("Second.");
    await client._reloadFromDisk();
    assert.match(client._skills.get("notes")?.instructions ?? "", /Second/);
    rmSync(path, { recursive: true });
    await client._reloadFromDisk();
    assert.match(client._skills.get("notes")?.instructions ?? "", /Second/);
    assert.equal(lines.length, 1);
    assert.match(lines[0]?.[1] ?? "", /^keeping skill notes as last read: /);
  });

  test("an edited plugin cannot take the name of another skill", async (t) => {
    const directory = mkdtempSync(join(tmpdir(), "borril-ts-plugin-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    const root = join(directory, "extras");
    const write = (name: string) => {
      mkdirSync(join(root, "skills", name), { recursive: true });
      writeFileSync(
        join(root, "skills", name, "SKILL.md"),
        `---\nname: ${name}\ndescription: From the plugin.\n---\nPlugin.`,
      );
    };
    write("extra");
    const { logger, lines } = recorder();
    const client = new BorrilClient({ logger });
    const own = new Skill({ name: "notes", description: "Notes.", instructions: "Own." });
    client.addSkill(own);
    const plugin = await Plugin.fromPath(root);
    client.addPlugin(plugin);
    write("notes");
    await client._reloadFromDisk();
    assert.equal(client._skills.get("notes"), own);
    assert.equal(client._plugins.get(plugin.name), plugin);
    assert.match(lines[0]?.[1] ?? "", /skill named 'notes', but a different one already has/);
  });
});

describe("overload", () => {
  const overloaded = (retryAfterMs: number) =>
    new BorrilRpcError(OVERLOADED_CODE, "overloaded", { retry_after_ms: retryAfterMs });

  test("the delay grows from what the daemon asks for up to five seconds", () => {
    assert.equal(_overloadRetryDelayMs(overloaded(20), 0), 20);
    assert.equal(_overloadRetryDelayMs(overloaded(20), 1), 30);
    assert.equal(_overloadRetryDelayMs(overloaded(4000), 5), 5000);
    assert.equal(_overloadRetryDelayMs(new BorrilRpcError(OVERLOADED_CODE, "x", null), 0), 100);
  });

  test("a request is retried until its budget is spent", async () => {
    const client = new BorrilClient();
    const delays: number[] = [];
    let attempts = 0;
    let refusals = 2;
    client._waitOverloadBackoff = async (delay) => void delays.push(delay);
    client._sendRequest = async () => {
      attempts += 1;
      if (attempts <= refusals) throw overloaded(20);
      return { attempts };
    };
    assert.deepEqual(await client._rpc("daemon.stats", {}), { attempts: 3 });
    assert.deepEqual(delays, [20, 30]);
    attempts = 0;
    refusals = 100;
    client._maxOverloadRetries = 2;
    await assert.rejects(client._rpc("daemon.stats", {}), { code: OVERLOADED_CODE });
    assert.equal(attempts, 3);
  });

  test("closing ends the wait", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("daemon.stats", () => {
      throw new Refusal(OVERLOADED_CODE, "overloaded", { retry_after_ms: 5000 });
    });
    const client = await open(t, daemon);
    const request = client._rpc("daemon.stats", {});
    const failed = assert.rejects(request, /BorrilClient closed/);
    await until(() => daemon.peer().methods().includes("daemon.stats"));
    await sleep(20);
    await client.close();
    await within(failed, 1000);
  });

  test("the in-flight limit holds, and requests from a tool pass it", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.hello = { max_inflight_requests: 2 };
    const gate = Promise.withResolvers<void>();
    let inFlight = 0;
    let peak = 0;
    daemon.answers.set("slow", async () => {
      inFlight += 1;
      peak = Math.max(peak, inFlight);
      await gate.promise;
      inFlight -= 1;
      return { ok: true };
    });
    daemon.answers.set("nested", () => ({ nested: true }));
    const client = await open(t, daemon, {}, (each) => {
      each.addTool({
        name: "call_nested",
        description: "Calls back.",
        run: () => each._rpc("nested", {}),
      });
    });
    assert.equal(client.maxInflightRequests, 2);
    const requests = Array.from({ length: 6 }, () => client._rpc("slow", {}));
    await until(() => inFlight === 2);
    daemon.peer().send({
      id: "cb",
      method: "host.invoke_tool",
      params: { call_id: "c1", tool_name: "call_nested", instance_id: INSTANCE, args: {} },
    });
    const reply = await daemon.peer().reply("cb");
    assert.deepEqual(reply.result, { kind: "ok", content: { nested: true } });
    gate.resolve();
    assert.equal((await Promise.all(requests)).length, 6);
    assert.equal(peak, 2);
  });
});

describe("values JSON cannot carry", () => {
  test("a tool result fails its call", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    client.tool({
      name: "weird",
      description: "Returns odd values.",
      paramsSchema: { type: "object" },
      run: ({ kind }) => (kind === "nan" ? { v: Number.NaN } : "file-\udcff.txt"),
    });
    for (const [id, kind] of ["nan", "surrogate"].entries()) {
      await client._handleInvokeTool(id, {
        call_id: `c${id}`,
        tool_name: "weird",
        args: { kind },
      });
    }
    assert.deepEqual(
      sent.map((frame) => frame.id),
      [0, 1],
    );
    for (const { result } of sent) {
      assert.equal((result as Wire).kind, "error");
      assert.match(
        String((result as Wire).message),
        /^tool 'weird' ran, but its result could not be returned: .*cannot be sent as JSON/,
      );
    }
  });

  test("a tool that throws reports only its own error", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    client.tool({
      name: "failing",
      description: "Fails.",
      run: () => {
        throw new Error("no such order");
      },
    });
    await client._handleInvokeTool(1, { call_id: "c1", tool_name: "failing", args: {} });
    assert.deepEqual(sent[0]?.result, { kind: "error", message: "no such order" });
  });

  test("a request fails at once and the connection stays usable", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon);
    const message = { message: "name: \udcff" };
    await assert.rejects(within(client.dispatch(INSTANCE, "chat", message), 1000), WireError);
    assert.equal(client._pending.size, 0);
    assert.equal((await client._rpc("anything", { id: "x" })).id, "x");
  });
});

describe("tools, gates and hooks", () => {
  test("a gated port without a handler refuses to connect, an unknown gate fails closed", async () => {
    const client = new BorrilClient({ socket: "/nowhere/d.sock" });
    client.addTemplate(template("gated", { gate: true }));
    await assert.rejects(
      client.connect(),
      (error) => error instanceof BorrilValueError && /hasVerifierGate: true/.test(error.message),
    );
    const sent = capture(client);
    await client._handleInvokeGate("cb", { instance_id: "unknown:1", port_id: "verify" });
    assert.deepEqual(sent[0]?.result, {
      verdict: "fail",
      diagnostics: "no verifier gate registered for 'unknown:verify'",
      retryable: false,
    });
  });

  test("gate handlers may return results, verdicts or values", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    const answers: unknown[] = [
      GateResult.fail("no", { retryable: false }),
      { verdict: "pass", normalizedOutput: 3 },
      undefined,
      { answer: 1 },
    ];
    let attempt = 0;
    client.gate("a", "chat", (context, draft, { signal }) => {
      attempt = context.attempt;
      assert.deepEqual([context.instanceId, draft, signal.aborted], ["a:u:v", "draft", false]);
      if (answers.length === 0) throw new Error("broken");
      return answers.shift();
    });
    for (let id = 0; id < 5; id += 1) {
      await client._handleInvokeGate(id, {
        instance_id: "a:u:v",
        port_id: "chat",
        draft_output: "draft",
        attempt: 2,
      });
    }
    assert.equal(attempt, 2);
    assert.deepEqual(
      sent.map((frame) => frame.result),
      [
        GateResult.fail("no", { retryable: false }).toWire(),
        { verdict: "pass", normalized_output: 3 },
        { verdict: "pass", normalized_output: null },
        { verdict: "pass", normalized_output: { answer: 1 } },
        { verdict: "fail", diagnostics: "broken", retryable: false },
      ],
    );
  });

  test("hook inputs are camelCase and decisions reach the wire", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    const seen: BeforeToolInput[] = [];
    client.hook("before_tool", (input) => {
      seen.push(input);
      return {
        action: "suspend",
        interaction: { interactionId: "i", kind: "k", prompt: "p", onSteer: "Cancel" },
      };
    });
    client.hook("before_provider_request", () => ({
      extraBody: { keepThis: 1 },
      extraHeaders: { "X-A": "b" },
      maxOutputTokens: 5,
    }));
    client.hook("after_tool", () => new ToolResult({ content: "replaced" }));
    client.hook("on_yield", () => undefined);
    client.hook("after_compact", () => {
      throw new Error("broken");
    });
    const invoke = (id: string, hook: string, input: Wire) =>
      client._handleInvokeHook(id, { hook, input });
    await invoke("1", "before_tool", {
      instance_id: INSTANCE,
      turn_id: "t",
      call_id: "c",
      tool_name: "x",
      args: { some_key: 1 },
      approved: true,
    });
    await invoke("2", "before_provider_request", {});
    await invoke("3", "after_tool", { outcome: { kind: "ok", content: 1 } });
    await invoke("4", "on_yield", {});
    await invoke("5", "after_compact", {});
    await invoke("6", "before_compact", {});
    assert.deepEqual(seen, [
      {
        instanceId: INSTANCE,
        turnId: "t",
        callId: "c",
        toolName: "x",
        args: { some_key: 1 },
        approved: true,
      },
    ]);
    assert.deepEqual(sent[0]?.result, {
      action: "suspend",
      interaction: { interaction_id: "i", kind: "k", prompt: "p", on_steer: "Cancel" },
    });
    assert.deepEqual(sent[1]?.result, {
      extra_body: { keepThis: 1 },
      extra_headers: [["X-A", "b"]],
      max_output_tokens: 5,
    });
    assert.deepEqual(sent[2]?.result, new ToolResult({ content: "replaced" }).toWire());
    assert.equal(sent[3]?.result, null);
    assert.deepEqual(
      sent.slice(4).map((frame) => frame.error),
      [
        { code: -32000, message: "hook 'after_compact' failed: broken" },
        { code: -32000, message: "hook 'before_compact' is not registered on host" },
      ],
    );
  });

  test("an after_tool hook may return the outcome it was given", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    client.hook("after_tool", ({ outcome }) => outcome);
    const outcomes: Wire[] = [
      {
        kind: "ok",
        content: { some_key: 1 },
        raw_byte_len: 14,
        details: { some_detail: 1 },
        profile_patch: { Upsert: { slot: "facts", key: "drink", value: "tea" } },
        attachments: [{ type: "image", media_type: "image/png", data_or_url: "aGk=" }],
      },
      {
        kind: "suspend",
        interaction: {
          interaction_id: "i",
          kind: "pay",
          prompt: "Pay?",
          payload: { some_key: 1 },
          on_steer: "Cancel",
        },
      },
      { kind: "error", message: "broken" },
    ];
    for (const outcome of outcomes) {
      await client._handleInvokeHook("1", { hook: "after_tool", input: { outcome } });
    }
    assert.deepEqual(
      sent.map((frame) => frame.result),
      outcomes,
    );
  });

  test("an upserted template reports its model and port, and its mode is checked", async () => {
    const { client, calls } = stub(() => ({
      ok: true,
      id: "a",
      port_id: "chat",
      provider: "sp",
      model: "m",
    }));
    const reply = await client.upsertTemplate({ id: "a", model: "sp/m", permissionMode: "plan" });
    assert.deepEqual(reply, { ok: true, id: "a", portId: "chat", provider: "sp", model: "m" });
    assert.equal(calls[0]?.[1].permission_mode, "plan");
    for (const mode of ["yolo", ""]) {
      await assert.rejects(
        client.upsertTemplate({ id: "a", model: "sp/m", permissionMode: mode as "plan" }),
        {
          name: "BorrilValueError",
          message: new RegExp(`^'${mode}' is not a valid PermissionMode; use one of `),
        },
      );
    }
    assert.equal(calls.length, 1);
  });

  test("hooks are checked when added and registered with their policies", async () => {
    const { client, calls } = stub(() => ({ ok: true, hooks: ["before_tool"], timeout_ms: 9 }));
    const allow = () => ({ action: "allow" }) as const;
    assert.throws(() => client.hook("nope" as "before_tool", allow), /unknown hook 'nope'/);
    assert.throws(
      () => client.hook("before_tool", allow, { onError: "skip" as "deny" }),
      BorrilValueError,
    );
    client.hook("before_tool", allow, { timeoutMs: 50, onError: "allow" });
    const reply = await client.registerHooks(null, { timeoutMs: 9, onError: { on_yield: "deny" } });
    assert.deepEqual(reply, { ok: true, hooks: ["before_tool"], timeoutMs: 9 });
    assert.deepEqual(calls[0]?.[1], {
      hooks: ["before_tool"],
      timeout_ms: 9,
      hook_timeouts_ms: { before_tool: 50 },
      on_error: { before_tool: "allow", on_yield: "deny" },
    });
    await assert.rejects(client.registerHooks(["nope"]), BorrilValueError);
  });

  test("tool results keep their kind on the wire", async () => {
    const client = new BorrilClient();
    const sent = capture(client);
    const suspend = new SuspendResult({ interactionId: "i", kind: "k", prompt: "p" });
    const file = ContentPart.imageBytes(Buffer.from("x"), { mediaType: "image/png" });
    const results: unknown[] = [suspend, new ToolResult({ content: "c" }), file, undefined];
    client.addTool({ name: "any", description: "Any.", run: () => results.shift() });
    for (let id = 0; id < 4; id += 1) {
      await client._handleInvokeTool(id, { call_id: "c", tool_name: "any", args: {} });
    }
    await client._handleInvokeTool(4, { call_id: "c", tool_name: "gone", args: {} });
    assert.deepEqual(
      sent.map((frame) => frame.result),
      [
        suspend.toWire(),
        new ToolResult({ content: "c" }).toWire(),
        {
          kind: "ok",
          content: { attached: file.type, media_type: "image/png" },
          attachments: [file.toWire()],
        },
        { kind: "ok", content: null },
        { kind: "error", message: "host tool 'gone' is not registered" },
      ],
    );
  });

  test("a full argument cache forgets only its oldest calls", () => {
    const client = new BorrilClient();
    for (let n = 0; n < 600; n += 1) client._cacheToolArgs(`c${n}`, null, { n });
    assert.deepEqual(client._toolArgsCache.get("c200"), { n: 200 });
    assert.equal(client._toolArgsCache.has("c0"), false);
    assert.ok(client._toolArgsCache.size < 600);
  });

  test("a group prefixes its tools and a template may allow all of them", async () => {
    const { client, calls } = stub(() => ({ ok: true, id: "a" }));
    const group = client.toolGroup("notes_.");
    group.tool(lookup());
    group.tool({ name: "list", description: "Lists.", run: () => [] });
    group.tool(lookup());
    assert.deepEqual(group.toolNames, ["notes_lookup", "notes_list"]);
    assert.deepEqual([...client._tools.keys()], ["notes_lookup", "notes_list"]);
    const base = template("a");
    await client.registerTemplate(new Template({ ...base, allowedTools: [group, "other"] }));
    assert.deepEqual(calls[0]?.[1].allowed_tools, ["notes_lookup", "notes_list", "other"]);
  });

  test("a template's tools replace others of the same name", async () => {
    const { client, calls } = stub(() => ({ ok: true, id: "a" }));
    const look = (version: string) => tool({ name: "look", run: () => version });
    const runs = () => client._tools.get("look")?.call({});
    const registrations = () => calls.filter(([method]) => method === "registry.register_tool");
    const definition = { name: "look", run: () => "v3" };
    const upsert = (each: ReturnType<typeof look> | typeof definition) =>
      client.upsertTemplate({ id: "a", model: "sp/m", tools: [each] });
    await upsert(look("v1"));
    assert.equal(runs(), "v1");
    await upsert(look("v2"));
    assert.equal(runs(), "v2");
    await upsert(definition);
    await upsert(definition);
    assert.equal(runs(), "v3");
    assert.equal(registrations().length, 3);
    const base = template("a");
    await client.registerTemplate(new Template({ ...base, allowedTools: [look("v4")] }));
    assert.equal(runs(), "v4");
    assert.equal(registrations().length, 4);
  });
});

describe("daemon log lines", () => {
  test("are logged by level, and an overlong one does not stop the rest", async () => {
    const { logger, lines, fields } = recorder();
    const client = new BorrilClient({ logger });
    const stream = new PassThrough();
    const first =
      '{"timestamp":"t","level":"WARN","fields":{"message":"slow","plugin":"p"},' +
      '"target":"borril_plugins::wasm"}\n';
    stream.write(first.slice(0, 30));
    const drained = client._drainStderr(stream);
    await nextTurn();
    stream.write(first.slice(30));
    stream.write(`${"x".repeat(80 * 1024)}\n`);
    stream.write("thread 'main' panicked at src/main.rs:1:1\n");
    stream.end('{"level":"DEBUG","fields":{"message":"quiet"},"target":"borrild"}');
    await within(drained, 2000);
    assert.deepEqual(lines, [
      ["warn", "borril_plugins::wasm: slow plugin=p"],
      ["warn", "thread 'main' panicked at src/main.rs:1:1"],
      ["debug", "borrild: quiet"],
    ]);
    assert.deepEqual(fields[0], { target: "borril_plugins::wasm", fields: { plugin: "p" } });
    assert.match(client._recentStderr(), /panicked/);
  });

  test("a logger that throws does not stop them", async () => {
    const fail = () => {
      throw new Error("broken logger");
    };
    const logger: Logger = { debug: fail, info: fail, warn: fail, error: fail };
    const client = new BorrilClient({ logger });
    const stream = new PassThrough();
    stream.end("one\ntwo\n");
    await client._drainStderr(stream);
    assert.equal(client._recentStderr(), "one\ntwo");
  });
});

describe("version mismatch", () => {
  const saved = { bin: process.env.BORRILD_BIN, cli: process.env.BORRIL_CLI_BORRILD };

  function explain(
    supported: string,
    setUp: (client: BorrilClient) => void,
    env: { bin?: string; cli?: string } = {},
  ): string {
    const set = (name: string, value: string | undefined) => {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    };
    set("BORRILD_BIN", env.bin);
    set("BORRIL_CLI_BORRILD", env.cli);
    try {
      const client = new BorrilClient();
      setUp(client);
      const span = `'${supported}'..='${supported}'`;
      const message = `unsupported protocol_version '9.0' (daemon supports ${span})`;
      return client._versionMismatch(new BorrilRpcError(-32602, message, null)).message;
    } finally {
      set("BORRILD_BIN", saved.bin);
      set("BORRIL_CLI_BORRILD", saved.cli);
    }
  }

  const managed = (client: BorrilClient) => {
    client._managed.bin = "/x/borrild";
  };

  test("names who is older and what to do", () => {
    const install = /is too old for borril SDK .*install\.sh \| sh -s -- --release v/;
    assert.match(explain("0.1", managed), install);
    assert.match(explain("99.0", managed), /is newer than borril SDK .*borril@latest/);
    assert.match(explain("0.1", managed, { bin: "/x/borrild" }), /BORRILD_BIN/);
    const cli = explain("0.1", managed, { bin: "/x/borrild", cli: "/x/borrild" });
    assert.match(cli, /the borril command running this agent .*borril/);
    assert.doesNotMatch(cli, /unset/);
    const shared = explain("0.1", (client) => {
      client.socketPath = "/run/borril.sock";
    });
    assert.match(shared, /the borrild serving \/run\/borril\.sock .*restart it with borrild/);
  });

  test("other refusals are left as they are", () => {
    const error = new BorrilRpcError(-32602, "another host is active", null);
    assert.equal(new BorrilClient()._versionMismatch(error), error);
  });
});

describe("socket checks", () => {
  const uid = process.geteuid?.() ?? 0;

  test("another owner, a file and an open directory are refused", async (t) => {
    const daemon = await FakeDaemon.start(t);
    assert.ok(_verifySocketOwner(daemon.socket));
    assert.throws(() => _verifySocketOwner(daemon.socket, uid + 1), BorrilPermissionError);
    const file = join(daemon.directory, "file");
    writeFileSync(file, "");
    assert.throws(() => _verifySocketOwner(file), /it is not a socket/);
    chmodSync(daemon.directory, 0o777);
    assert.throws(() => _verifySocketOwner(daemon.socket), /any user can replace files/);
    chmodSync(daemon.directory, 0o1777);
    assert.ok(_verifySocketOwner(daemon.socket));
    chmodSync(daemon.directory, 0o700);
  });

  test("a socket replaced while connecting is refused", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const other = await FakeDaemon.start(t);
    const before = _verifySocketOwner(daemon.socket);
    _verifySameSocket(daemon.socket, null, before);
    assert.throws(() => _verifySameSocket(other.socket, null, before), /was replaced/);
    assert.throws(() => _verifySameSocket(daemon.socket, null, null), /was replaced/);
    assert.throws(() => _verifySameSocket(`${daemon.socket}x`, null, before), /was replaced/);
  });

  test("connecting refuses a socket of another user before it sends anything", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket, trustedDaemonUid: uid + 1 });
    await assert.rejects(client.connect(), BorrilPermissionError);
    assert.equal(daemon.peers.length, 0);
  });

  test("a missing or dead socket is explained", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const missing = new BorrilClient({ socket: join(daemon.directory, "none.sock") });
    await assert.rejects(
      missing.connect(),
      (error) =>
        error instanceof BorrilNotFoundError &&
        /none\.sock.*ENOENT/.test(error.message) &&
        error.cause instanceof Error,
    );
    const path = join(daemon.directory, "dead.sock");
    const listen = `require("node:net").createServer().listen(${JSON.stringify(path)}, () => {
      process.kill(process.pid, "SIGKILL");
    })`;
    const child = spawn(process.execPath, ["-e", listen]);
    await new Promise((resolve) => child.once("exit", resolve));
    await assert.rejects(
      new BorrilClient({ socket: path }).connect(),
      (error) => error instanceof BorrilError && /ECONNREFUSED/.test(error.message),
    );
  });

  test("the attach socket is named after the database", (t) => {
    const directory = mkdtempSync(join(tmpdir(), "borril-ts-attach-"));
    const saved = process.env.XDG_RUNTIME_DIR;
    t.after(() => {
      if (saved === undefined) delete process.env.XDG_RUNTIME_DIR;
      else process.env.XDG_RUNTIME_DIR = saved;
      rmSync(directory, { recursive: true, force: true });
    });
    process.env.XDG_RUNTIME_DIR = "/run/x";
    const db = join(directory, "app.db");
    assert.throws(() => attachSocketPath(db), BorrilNotFoundError);
    writeFileSync(db, "");
    assert.match(attachSocketPath(db), /^\/run\/x\/borril\/attach-[0-9a-f]{16}\.sock$/);
  });

  test("only macOS has a default socket without a runtime directory", async (t) => {
    const saved = { ...process.env };
    const platform = process.platform;
    t.after(() => {
      Object.defineProperty(process, "platform", { value: platform });
      for (const name of ["BORRIL_SOCKET", "XDG_RUNTIME_DIR"]) {
        if (saved[name] !== undefined) process.env[name] = saved[name];
      }
    });
    delete process.env.BORRIL_SOCKET;
    delete process.env.XDG_RUNTIME_DIR;
    t.mock.method(process as { geteuid: () => number }, "geteuid", () => 4242424);
    Object.defineProperty(process, "platform", { value: "darwin" });
    const mac = new BorrilClient();
    await assert.rejects(mac.connect(), BorrilNotFoundError);
    assert.equal(mac.socketPath, "/tmp/borril-4242424/borril.sock");
    Object.defineProperty(process, "platform", { value: "linux" });
    await assert.rejects(new BorrilClient().connect(), /No UDS socket path available/);
  });

  test("a missing binary is a typed error", async () => {
    const client = new BorrilClient();
    client._managed = { stdio: true, db: null, bin: "/nowhere/borrild", otelFile: null, args: [] };
    await assert.rejects(client.connect(), BorrilNotFoundError);
    assert.equal(client._managedProcess, null);
    assert.equal(_findBorrildBin("/explicit"), "/explicit");
  });

  test("a binary the system refuses to run is a typed error", async () => {
    const bin = join(fileURLToPath(import.meta.url), "borrild");
    const client = BorrilClient.local(":memory:", { borrildBin: bin });
    await assert.rejects(client.connect(), (error) => {
      assert.ok(error instanceof BorrilError);
      assert.match(error.message, /cannot start borrild at .*ENOTDIR/);
      assert.ok(error.cause instanceof Error);
      return true;
    });
    assert.equal(client._managedProcess, null);
  });

  test("a daemon has as long as a reply to start listening", async (t) => {
    const directory = mkdtempSync(join(tmpdir(), "borril-ts-slow-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    const bin = join(directory, "borrild");
    writeFileSync(bin, "#!/bin/sh\nexec sleep 30\n", { mode: 0o755 });
    const client = BorrilClient.local(":memory:", {
      borrildBin: bin,
      socket: join(directory, "d.sock"),
      rpcTimeoutMs: 200,
    });
    await within(assert.rejects(client.connect(), /managed borrild failed to start/), 2000);
    assert.equal(client._managedProcess, null);
  });
});

describe("the handshake", () => {
  test("sends the settings and publishes the reply", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.hello = { max_inflight_requests: 7, reaped_orphans: ["x"] };
    const client = new BorrilClient({
      socket: daemon.socket,
      label: "phone",
      scope: { keyPrefix: "alice/" },
      optOutNotifications: ["stream.delta"],
    });
    t.after(() => client.close());
    const hello = await client.connect();
    const sent = daemon.peer().requests[0];
    assert.equal(sent?.method, "host.hello");
    assert.deepEqual(sent?.params, {
      protocol_version: PROTOCOL_VERSION,
      min_protocol_version: MIN_PROTOCOL_VERSION,
      max_protocol_version: PROTOCOL_VERSION,
      host_id: "borril-ts",
      role: "observer",
      takeover: false,
      capabilities: { ordered_requests: false, opt_out_notifications: ["stream.delta"] },
      label: "phone",
      scope: { key_prefix: "alice/" },
    });
    assert.deepEqual(
      [hello.role, hello.connId, hello.maxInflightRequests, hello.eventLog],
      ["observer", 1, 7, "log-1"],
    );
    assert.deepEqual(client.reapedOrphans, ["x"]);
    assert.deepEqual(client.serverCapabilities, { features: ["x"] });
    assert.equal(client.negotiatedProtocolVersion, PROTOCOL_VERSION);
  });

  test("a scope reaches the daemon as it was given", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const scopes = [
      { given: { keys: ["a"], keyPrefix: "b" }, sent: { keys: ["a"], key_prefix: "b" } },
      { given: { keys: "alice" }, sent: { keys: "alice" } },
    ];
    for (const { given, sent } of scopes) {
      await open(t, daemon, { scope: given as ConnectionScope });
      assert.deepEqual(daemon.peer().requests[0]?.params.scope, sent);
    }
  });

  test("an unconfirmed scope refuses the connection", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.hello = { scope: null };
    const client = new BorrilClient({ socket: daemon.socket, scope: { keys: ["alice"] } });
    await assert.rejects(client.connect(), /did not confirm the scope/);
    assert.equal(client._writer, null);
  });

  test("a host sends its definitions in order, fitted to an older daemon", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.hello = { protocol_version: "0.17" };
    const client = await open(t, daemon, {}, (each) => {
      each.addTemplate(template("a"));
      each.addTool(lookup());
      each.addProvider(ProviderSpec.scripted("sp", ["hi"]));
    });
    assert.equal(client.role, "host");
    assert.deepEqual(daemon.peer().methods(), [
      "host.hello",
      "registry.register_provider",
      "registry.register_tool",
      "registry.register_hooks",
      "registry.register_template",
    ]);
    await client.upsertTemplate({ id: "b", model: "sp/m", compactAtTokens: 10, tools: [lookup()] });
    const sent = daemon.peer().requests.at(-1)?.params;
    assert.equal(sent?.max_context_tokens, 10);
    assert.equal("compact_at_tokens" in (sent ?? {}), false);
    assert.deepEqual(sent?.tools, ["lookup"]);
    client.negotiatedProtocolVersion = "0.16";
    await assert.rejects(
      client.upsertTemplate({ id: "c", model: "sp/m", utilityModel: "sp/u" }),
      BorrilProtocolError,
    );
  });

  test("a queued template's own tools are registered before it", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const queued = new Template({ ...template("a"), allowedTools: [lookup()] });
    await open(t, daemon, {}, (each) => each.addTemplate(queued));
    assert.deepEqual(daemon.peer().methods().slice(-2), [
      "registry.register_tool",
      "registry.register_template",
    ]);
  });

  test("a reconnect repeats the hook registration with the handlers added since", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const allow = () => ({ action: "allow" }) as const;
    const client = await open(t, daemon, { autoReconnect: true }, (each) => {
      each.hook("before_tool", allow, { onError: "deny" });
      each.hook("on_yield", () => undefined);
    });
    const registrations = () =>
      daemon.peers.flatMap((peer) =>
        peer.requests.flatMap(({ method, params }) =>
          method === "registry.register_hooks" ? [params] : [],
        ),
      );
    const reconnect = async () => {
      const peers = daemon.peers.length;
      daemon.peer().socket.destroy();
      await until(() => daemon.peers.length > peers && client._writer !== null);
      await client._rpc("daemon.stats", {});
    };
    await client.registerHooks(["before_tool"], {
      timeoutMs: 60_000,
      hookTimeoutsMs: { before_tool: 5_000 },
      onError: { before_tool: "allow" },
    });
    const chosen = {
      hooks: ["before_tool"],
      timeout_ms: 60_000,
      hook_timeouts_ms: { before_tool: 5_000 },
      on_error: { before_tool: "allow" },
    };
    await reconnect();
    assert.deepEqual(registrations().slice(1), [chosen, chosen]);
    client.hook("after_tool", () => undefined);
    client.hook("before_tool", allow, { onError: "deny" });
    await reconnect();
    assert.deepEqual(registrations().at(-1), {
      ...chosen,
      hooks: ["before_tool", "after_tool"],
      on_error: { before_tool: "deny" },
    });
  });

  test("a connection over given streams works the same", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const toDaemon = new PassThrough();
    const fromDaemon = new PassThrough();
    const client = new BorrilClient();
    client._pipes = { readable: fromDaemon, writable: toDaemon };
    const socket = connectTo(daemon.socket);
    toDaemon.pipe(socket);
    socket.pipe(fromDaemon);
    await client.connect();
    assert.equal((await client._rpc("x", { id: "y" })).id, "y");
    const gone = client._waitDisconnected();
    daemon.peer().socket.destroy();
    await within(gone, 1000);
    await client.close();
  });
});

describe("requests over a socket", () => {
  test("events sent right behind the subscribe reply arrive in order", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("instance.subscribe", (params, peer) => {
      const base = { instance_id: INSTANCE, turn_id: "t1", stream_id: params.stream_id };
      const deltas = Array.from({ length: 20 }, (_, index) => ({
        method: "stream.delta",
        params: { ...base, delta: `${index}` },
      }));
      peer.send(...deltas.slice(0, 5));
      setImmediate(() =>
        peer.send(...deltas.slice(5), {
          method: "turn.completed",
          params: { ...base, event_seq: 1 },
        }),
      );
      return { subscription_id: "s1" };
    });
    const client = await open(t, daemon);
    const seen: string[] = [];
    for await (const each of client.subscribeStream(INSTANCE, { untilTerminal: true })) {
      seen.push(each.type === "stream.delta" ? String(each.data.delta) : each.type);
    }
    assert.deepEqual(seen, [
      ...Array.from({ length: 20 }, (_, index) => `${index}`),
      "turn.completed",
    ]);
  });

  test("a reader that keeps up loses no delta of a burst", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const total = 2000;
    daemon.answers.set("instance.dispatch", ({ stream_id: streamId }, peer) => {
      const base = { instance_id: INSTANCE, turn_id: "t1", stream_id: streamId };
      const deltas = Array.from({ length: total }, (_, index) => ({
        method: "stream.delta",
        params: { ...base, text_delta: `${index}`, stream_seq: index + 1 },
      }));
      setImmediate(() => peer.send(...deltas, { method: "turn.completed", params: base }));
      return { turn_id: "t1" };
    });
    const client = await open(t, daemon, { streamQueueSize: 16 });
    const seen: string[] = [];
    for await (const item of client.dispatchStream(INSTANCE, "chat", {})) {
      seen.push(item.textDelta ?? item.type);
    }
    assert.deepEqual(seen, [
      ...Array.from({ length: total }, (_, index) => `${index}`),
      "turn.completed",
    ]);
  });

  test("large writes stay whole and in order while the daemon reads slowly", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon);
    const stall = Promise.withResolvers<void>();
    daemon.peer().stalled = stall.promise;
    const blob = "z".repeat(700_000);
    const requests = Array.from({ length: 20 }, (_, n) => client._rpc("big", { n, blob }));
    await sleep(100);
    assert.ok((client._writer?.writableLength ?? 0) > 0);
    stall.resolve();
    await Promise.all(requests);
    const sent = daemon.peer().requests.filter(({ method }) => method === "big");
    assert.deepEqual(
      sent.map(({ params }) => params.n),
      Array.from({ length: 20 }, (_, n) => n),
    );
    assert.ok(sent.every(({ params }) => params.blob === blob));
  });

  test("no reply is a timeout, and a late one is ignored", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("instance.inspect", async () => {
      await sleep(80);
      return { late: true };
    });
    const client = await open(t, daemon);
    await assert.rejects(
      client._rpc("instance.inspect", {}, { timeoutMs: 20 }),
      (error) =>
        error instanceof BorrilTimeoutError &&
        error.message === "instance.inspect got no reply within 0.02 seconds",
    );
    assert.equal(client._pending.size, 0);
    assert.deepEqual(await client._rpc("instance.inspect", {}, { timeoutMs: null }), {
      late: true,
    });
  });

  test("a request before connect and after close says so", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket });
    const unconnected = /not connected .*`await agent\.start\(\)`.*`await client\.connect\(\)`/;
    await assert.rejects(client._rpc("x", {}), unconnected);
    await client.connect();
    await client.close();
    await client.close();
    await assert.rejects(client._rpc("x", {}), unconnected);
  });

  test("connects made at once share one connection", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket });
    t.after(() => client.close());
    const hellos = await Promise.all([client.connect(), client.connect(), client.connect()]);
    assert.deepEqual(
      hellos.map(({ connId }) => connId),
      [1, 1, 1],
    );
    await client._rpc("x", {});
    assert.equal(daemon.peers.length, 1);
    assert.equal((await client.connect()).connId, 2);
  });

  test("a connect after a close opens, whatever was still connecting", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket });
    t.after(() => client.close());
    const first = assert.rejects(client.connect(), /BorrilClient closed/);
    const closing = client.close();
    const second = client.connect();
    await Promise.all([first, closing, second]);
    assert.equal((await client._rpc("x", { id: "ok" })).id, "ok");

    const last = assert.rejects(client.connect(), /BorrilClient closed/);
    await client.close();
    await last;
    assert.equal(client._writer, null);
  });

  test("a frame that is not JSON ends the connection with a wire error", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon);
    daemon.answers.set("x", () => undefined);
    const request = client._rpc("x", {});
    const failed = assert.rejects(request, WireError);
    await until(() => daemon.peer().methods().includes("x"));
    daemon.peer().socket.write(Buffer.from([0, 0, 0, 2, 0x7b, 0x7b]));
    await within(failed, 1000);
  });

  test("a connection that breaks right behind the handshake is not open", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("host.hello", (_params, peer) => {
      const hello = encodeFrame({ jsonrpc: "2.0", id: 1, result: { role: "observer" } });
      peer.socket.write(Buffer.concat([hello, Buffer.alloc(4)]));
      return undefined;
    });
    const client = new BorrilClient({ socket: daemon.socket, autoReconnect: true });
    t.after(() => client.close());
    await within(assert.rejects(client.connect(), BorrilConnectionLost), 1000);
    assert.equal(client._writer, null);
  });

  test("a peer that vanishes mid-write causes no uncaught error", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon);
    const blob = "z".repeat(1_000_000);
    daemon.peer().stalled = new Promise(() => {});
    const requests = Array.from({ length: 10 }, () => client._rpc("big", { blob }));
    const settled = Promise.allSettled(requests);
    await sleep(20);
    daemon.peer().socket.destroy();
    for (const result of await within(settled, 3000)) {
      assert.ok(result.status === "rejected" && result.reason instanceof BorrilConnectionLost);
    }
    await assert.rejects(client._rpc("x", {}), BorrilConnectionLost);
  });

  test("a principal is sent with its request and does not reach later callbacks", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket });
    t.after(() => client.close());
    client.addTool({
      name: "again",
      description: "Calls back.",
      run: () => client._rpc("from_tool", {}),
    });
    await principalStorage.run("alice", () => client.connect());
    await principalStorage.run("alice", () => client._rpc("mine", {}));
    daemon.peer().send({
      id: "cb",
      method: "host.invoke_tool",
      params: { call_id: "c", tool_name: "again", args: {} },
    });
    await daemon.peer().reply("cb");
    const principal = (name: string) =>
      daemon.peer().requests.find(({ method }) => method === name)?.principal;
    assert.equal(principal("mine"), "alice");
    assert.equal(principal("from_tool"), undefined);
  });
});

describe("reconnecting", () => {
  test("concurrent requests share one reconnect", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon, { autoReconnect: true });
    daemon.peer().socket.destroy();
    await until(() => client._lost);
    const replies = await Promise.all(
      Array.from({ length: 8 }, (_, id) => client._rpc("x", { id })),
    );
    assert.deepEqual(
      replies.map(({ id }) => id),
      Array.from({ length: 8 }, (_, id) => id),
    );
    assert.equal(daemon.peers.length, 2);
    assert.equal(client.connId, 2);
    assert.equal(
      daemon
        .peer()
        .methods()
        .filter((method) => method === "x").length,
      8,
    );
  });

  test("a request waits for a reconnect no longer than its timeout", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon, { autoReconnect: true });
    await daemon.stop();
    await until(() => client._lost);
    const request = client._rpc("x", {}, { timeoutMs: 100 });
    await assert.rejects(within(request, 1000), {
      name: "BorrilConnectionLost",
      message: "x was not sent: borrild did not come back within 0.1 seconds",
    });
    await daemon.listen();
    assert.equal((await client._rpc("x", { id: 1 })).id, 1);
    assert.deepEqual(
      daemon
        .peer()
        .methods()
        .filter((method) => method === "x"),
      ["x"],
    );
  });

  test("a request that was sent is not repeated, one that was not is", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("dispatch", () => undefined);
    const client = await open(t, daemon, { autoReconnect: true });
    const request = client._rpc("dispatch", {});
    const failed = assert.rejects(request, BorrilConnectionLost);
    await until(() => daemon.peer().methods().includes("dispatch"));
    daemon.peer().socket.destroy();
    await failed;
    await client._rpc("x", {});
    assert.deepEqual(daemon.peer().methods(), ["host.hello", "x"]);

    const write = client._writeFrame.bind(client);
    client._writeFrame = async () => {
      client._writeFrame = write;
      throw new Error("EPIPE");
    };
    assert.equal((await client._rpc("again", { id: "a" })).id, "a");
    assert.equal(daemon.peers.length, 3);
    assert.deepEqual(daemon.peer().methods(), ["host.hello", "again"]);
  });

  test("a request read just before the connection broke is not repeated", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("small", (_params, peer) => {
      if (peer === daemon.peers[0]) peer.socket.destroy();
      return {};
    });
    const client = await open(t, daemon, { autoReconnect: true });
    const blob = "z".repeat(8_000_000);
    const [, small] = await Promise.allSettled([
      client._rpc("large", { blob }),
      client._rpc("small", {}),
      client._rpc("large", { blob }),
    ]);
    assert.ok(small.status === "rejected" && small.reason instanceof BorrilConnectionLost);
    await client._rpc("x", {});
    const received = daemon.peers.flatMap((peer) => peer.methods());
    assert.equal(received.filter((method) => method === "small").length, 1);
  });

  test("a host comes back by itself with its definitions and subscriptions", async (t) => {
    const daemon = await FakeDaemon.start(t);
    let subscriptions = 0;
    daemon.answers.set("instance.subscribe", () => {
      subscriptions += 1;
      return { subscription_id: `s${subscriptions}` };
    });
    const client = await open(t, daemon, { autoReconnect: true }, (each) => {
      each.addTool(lookup());
    });
    const stream = client.subscribeStream(INSTANCE);
    const first = stream.next();
    await until(() => subscriptions === 1);
    const slot = client._subscribers.get(INSTANCE)?.[0];
    assert.ok(slot);
    const send = (seq: number) =>
      daemon.peer().notify("turn.completed", {
        instance_id: INSTANCE,
        turn_id: `t${seq}`,
        event_seq: seq,
        stream_id: slot.streamId,
      });
    send(1);
    assert.equal((await first).value?.eventSeq, 1);
    await daemon.stop();
    await sleep(120);
    await daemon.listen();
    await until(() => subscriptions === 2);
    assert.deepEqual(daemon.peer().methods(), [
      "host.hello",
      "registry.register_tool",
      "registry.register_hooks",
      "instance.subscribe",
    ]);
    const again = daemon.peer().requests.at(-1)?.params;
    assert.deepEqual([again?.after_seq, again?.stream_id], [1, slot.streamId]);
    send(2);
    assert.equal((await stream.next()).value?.eventSeq, 2);
    await until(() => slot.subscriptionId === "s2");
    await stream.return();
  });

  test("a stream opened on a lost connection subscribes once", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("instance.subscribe", () => ({ subscription_id: "s" }));
    const client = await open(t, daemon, { autoReconnect: true });
    daemon.peer().socket.destroy();
    await until(() => client._lost);
    const stream = client.subscribeStream(INSTANCE);
    const ended = assert.rejects(stream.next(), /BorrilClient closed/);
    await until(() => daemon.peer().methods().includes("instance.subscribe"));
    await sleep(50);
    assert.deepEqual(daemon.peer().methods(), ["host.hello", "instance.subscribe"]);
    await client.close();
    await ended;
  });

  test("giving up ends the streams, and a later request tries again", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("instance.subscribe", () => ({ subscription_id: "s" }));
    const { logger, lines } = recorder();
    const client = await open(t, daemon, {
      autoReconnect: true,
      maxReconnectAttempts: 2,
      logger,
    });
    const next = client.subscribeStream(INSTANCE).next();
    const ended = assert.rejects(within(next, 5000), BorrilConnectionLost);
    await until(() => (client._subscribers.get(INSTANCE)?.[0]?.subscriptionId ?? null) !== null);
    await daemon.stop();
    await ended;
    assert.equal(lines.filter(([, line]) => /^reconnect attempt \d failed/.test(line)).length, 2);
    await assert.rejects(client._rpc("x", {}), BorrilConnectionLost);
    await daemon.listen();
    assert.equal((await client._rpc("x", { id: "back" })).id, "back");
  });

  test("without autoReconnect pending and later requests fail", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("slow", () => undefined);
    const client = await open(t, daemon);
    const pending = assert.rejects(client._rpc("slow", {}), BorrilConnectionLost);
    await until(() => daemon.peer().methods().includes("slow"));
    daemon.peer().socket.destroy();
    await pending;
    await assert.rejects(client._rpc("x", {}), BorrilConnectionLost);
    assert.equal(daemon.peers.length, 1);
  });

  test("close ends a reconnect at once", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon, { autoReconnect: true });
    await daemon.stop();
    await until(() => client._lost);
    const failed = assert.rejects(client._rpc("x", {}), BorrilError);
    await sleep(80);
    await within(client.close(), 500);
    await failed;
  });

  test("a proactive event arrives once and its cursor goes into the next hello", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon, { autoReconnect: true, role: "host" });
    const seen: ProactiveEvent[] = [];
    client.onProactive("a", (each) => void seen.push(each));
    const send = (cursor: number) =>
      daemon.peer().notify("proactive.turn_finished", {
        template_id: "a",
        instance_id: INSTANCE,
        key: "u",
        turn_id: `t${cursor}`,
        cursor,
        event_log: "log-1",
      });
    for (const cursor of [1, 1, 2]) send(cursor);
    await until(() => seen.length === 2);
    daemon.peer().socket.destroy();
    await until(() => daemon.peers.length === 2 && daemon.peer().requests.length > 0);
    const params = daemon.peer().requests[0]?.params;
    assert.deepEqual([params?.proactive_cursors, params?.event_log], [{ a: 2 }, "log-1"]);
    await until(() => daemon.peer().methods().includes("registry.register_hooks"));
    send(2);
    send(3);
    await until(() => seen.length === 3);
  });
});

describe("cancelling and closing", () => {
  const invoke = (peer: Peer, id: string, name: string) =>
    peer.send({
      id,
      method: "host.invoke_tool",
      params: { call_id: `call-${id}`, tool_name: name, instance_id: INSTANCE, args: {} },
    });

  test("a cancelled tool is answered once, even when it ignores its signal", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const release = Promise.withResolvers<string>();
    const signals: AbortSignal[] = [];
    await open(t, daemon, {}, (each) => {
      each.addTool({
        name: "stubborn",
        description: "Ignores its signal.",
        run: (_args, context) => {
          signals.push(context.signal);
          return release.promise;
        },
      });
    });
    const peer = daemon.peer();
    invoke(peer, "cb", "stubborn");
    await until(() => signals.length === 1);
    peer.notify("host.cancel_tool", { call_id: "call-cb", rpc_id: "cb" });
    peer.notify("host.cancel", { rpc_id: "cb" });
    const reply = await peer.reply("cb");
    assert.deepEqual(reply.result, { kind: "error", message: "Cancelled by host" });
    assert.equal(signals[0]?.aborted, true);
    release.resolve("late");
    await sleep(50);
    assert.equal(peer.replies.length, 1);
  });

  test("a cancelled gate or hook is not answered", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const signals: AbortSignal[] = [];
    const wait = (signal: AbortSignal) =>
      new Promise<null>((resolve) => {
        signals.push(signal);
        signal.addEventListener("abort", () => resolve(null));
      });
    await open(t, daemon, {}, (each) => {
      each.gate("a", "chat", (_context, _draft, { signal }) => wait(signal));
      each.hook("on_yield", (_input, { signal }) => wait(signal));
    });
    const peer = daemon.peer();
    peer.send(
      { id: "g", method: "host.invoke_gate", params: { instance_id: INSTANCE, port_id: "chat" } },
      { id: "h", method: "host.invoke_hook", params: { hook: "on_yield", input: {} } },
      { id: "u", method: "host.unheard_of", params: {} },
    );
    await until(() => signals.length === 2);
    peer.notify("host.cancel", { rpc_id: "g" });
    peer.notify("host.cancel", { rpc_id: "h" });
    await until(() => signals.every((signal) => signal.aborted));
    await sleep(50);
    assert.deepEqual(peer.replies, [
      {
        jsonrpc: "2.0",
        id: "u",
        error: { code: -32601, message: "unknown host callback 'host.unheard_of'" },
      },
    ]);
  });

  test("close waits for a handler's cleanup, but not for ever", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const cleaned: string[] = [];
    const started: string[] = [];
    const client = await open(t, daemon, {}, (each) => {
      each.addTool({
        name: "tidy",
        description: "Cleans up.",
        run: async (_args, context) => {
          started.push("tidy");
          await sleep(60_000, undefined, { signal: context.signal }).catch(() => {});
          await sleep(50);
          cleaned.push("tidy");
        },
      });
      each.addTool({
        name: "stuck",
        description: "Never ends.",
        run: () => {
          started.push("stuck");
          return new Promise(() => {});
        },
      });
    });
    invoke(daemon.peer(), "1", "tidy");
    invoke(daemon.peer(), "2", "stuck");
    await until(() => started.length === 2);
    const before = performance.now();
    await client.close({ drainTimeoutMs: 200 });
    const took = performance.now() - before;
    assert.deepEqual(cleaned, ["tidy"]);
    assert.ok(took >= 190 && took < 1500, `${took}`);
    assert.equal(daemon.peer().replies.length, 0);
  });

  for (const kind of ["tool", "gate", "hook", "reply callback"]) {
    test(`a ${kind} may close its own client`, async (t) => {
      const daemon = await FakeDaemon.start(t);
      const closed = Promise.withResolvers<void>();
      const run = async () => {
        await client.close();
        closed.resolve();
        return null;
      };
      const client = await open(t, daemon, {}, (each) => {
        each.addTool({ name: "quit", description: "Closes the client.", run });
        each.gate("a", "chat", run);
        each.hook("on_yield", run);
      });
      if (kind === "reply callback") {
        client._startProactiveCallback(run, event("turn.completed") as never);
      }
      if (kind === "tool") invoke(daemon.peer(), "1", "quit");
      const params = { instance_id: INSTANCE, port_id: "chat", hook: "on_yield", input: {} };
      if (kind === "gate") daemon.peer().send({ id: "1", method: "host.invoke_gate", params });
      if (kind === "hook") daemon.peer().send({ id: "1", method: "host.invoke_hook", params });
      await within(closed.promise, 1000);
      assert.equal(client._writer, null);
      await within(client.close(), 1000);
    });
  }

  test("a failing callback is logged and stops nothing", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const { logger, lines } = recorder();
    const client = await open(t, daemon, { logger, role: "host" });
    client.onProactive("a", () => {
      throw new Error("broken");
    });
    daemon.peer().notify("proactive.turn_finished", {
      template_id: "a",
      instance_id: INSTANCE,
      key: "u",
      turn_id: "t",
    });
    await until(() => lines.length > 0);
    assert.deepEqual(lines, [["error", `proactive callback failed for ${INSTANCE}`]]);
    assert.equal((await client._rpc("x", { id: "ok" })).id, "ok");
  });

  test("a logger that throws breaks neither callbacks nor reconnects", async (t) => {
    const daemon = await FakeDaemon.start(t);
    let logged = 0;
    const fail = () => {
      logged += 1;
      throw new Error("logger broken");
    };
    const client = await open(t, daemon, {
      logger: { debug: fail, info: fail, warn: fail, error: fail },
      role: "host",
      autoReconnect: true,
    });
    client.onProactive("a", () => {
      throw new Error("broken");
    });
    daemon.peer().notify("proactive.turn_finished", {
      template_id: "a",
      instance_id: INSTANCE,
      key: "u",
      turn_id: "t",
    });
    await until(() => logged === 1);
    await daemon.stop();
    await until(() => logged >= 2);
    rmSync(daemon.socket, { force: true });
    await daemon.listen();
    assert.equal((await within(client._rpc("x", { id: "ok" }), 5000)).id, "ok");
  });

  test("requests made before a close still reach the daemon", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = await open(t, daemon);
    const blob = "z".repeat(300_000);
    const requests = Array.from({ length: 5 }, () => client._rpc("large", { blob }));
    const settled = Promise.allSettled(requests);
    await client.close();
    await settled;
    await until(() => daemon.peer().methods().length === 6);
  });

  test("an async dispose closes the client", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const client = new BorrilClient({ socket: daemon.socket });
    await client.connect();
    await client[Symbol.asyncDispose]();
    assert.equal(client._writer, null);
  });
});

interface Run {
  status: number | null;
  signal: NodeJS.Signals | null;
  output: string;
}

function script(body: string, killAfterMs = 10_000, interrupt = false): Promise<Run> {
  const child = spawn(
    process.execPath,
    [
      "--input-type=module",
      "-e",
      `import { BorrilClient } from ${JSON.stringify(CLIENT_MODULE)};\n${body}`,
    ],
    { stdio: ["ignore", "pipe", "pipe"], detached: interrupt },
  );
  if (interrupt) child.stdout.once("data", () => process.kill(-Number(child.pid), "SIGINT"));
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk: Buffer) => {
      output += chunk;
    });
  }
  const timer = setTimeout(() => child.kill("SIGKILL"), killAfterMs);
  return new Promise((resolve) => {
    child.once("close", (status, signal) => {
      clearTimeout(timer);
      resolve({ status, signal, output });
    });
  });
}

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

describe("keeping the process alive", () => {
  const connect = (daemon: FakeDaemon, options = "{}") =>
    `const client = new BorrilClient({ socket: ${JSON.stringify(daemon.socket)}, ...${options} });
     await client.connect();\n`;

  test("an idle connection does, until close", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const idle = await script(`${connect(daemon)}console.log("idle");`, 1500);
    assert.deepEqual([idle.status, idle.output], [null, "idle\n"]);
    const closed = await script(`${connect(daemon)}await client.close();`);
    assert.deepEqual([closed.status, closed.output], [0, ""]);
  });

  test("an idle background connection does not, even with callbacks registered", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const early = await script(
      `const client = new BorrilClient({ socket: ${JSON.stringify(daemon.socket)} });
       client._setBackground(true);
       client.onProactive("a", () => {});
       await client.connect();
       console.log("idle");`,
    );
    assert.deepEqual([early.status, early.output], [0, "idle\n"]);
    const late = await script(
      `${connect(daemon)}client._setBackground(true); console.log("idle");`,
    );
    assert.deepEqual([late.status, late.output], [0, "idle\n"]);
  });

  test("a background connection finishes a slow request first", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("slow", async () => {
      await sleep(400);
      return { done: true };
    });
    const run = await script(
      `${connect(daemon)}client._setBackground(true);
       client._rpc("slow", {}).then((reply) => console.log(JSON.stringify(reply)));`,
    );
    assert.deepEqual([run.status, run.output], [0, '{"done":true}\n']);
  });

  test("an open stream and a running tool hold a background connection", async (t) => {
    const daemon = await FakeDaemon.start(t);
    daemon.answers.set("instance.subscribe", (params, peer) => {
      setTimeout(() => {
        peer.notify("turn.completed", {
          instance_id: INSTANCE,
          turn_id: "t",
          stream_id: params.stream_id,
          event_seq: 1,
        });
      }, 400);
      return { subscription_id: "s" };
    });
    const stream = await script(
      `${connect(daemon)}client._setBackground(true);
       (async () => {
         for await (const event of client.subscribeStream("a:u", { untilTerminal: true })) {
           console.log(event.type);
         }
       })();`,
    );
    assert.deepEqual([stream.status, stream.output], [0, "turn.completed\n"]);

    daemon.answers.set("registry.register_hooks", (_params, peer) => {
      peer.send({
        id: "cb",
        method: "host.invoke_tool",
        params: { call_id: "c", tool_name: "slow", args: {} },
      });
      return { ok: true };
    });
    const running = await script(
      `import { setTimeout as sleep } from "node:timers/promises";
       const client = new BorrilClient({ socket: ${JSON.stringify(daemon.socket)} });
       client._setBackground(true);
       client.addTool({
         name: "slow",
         description: "Slow.",
         run: () => sleep(300, "done", { ref: false }),
       });
       await client.connect();`,
    );
    assert.equal(running.status, 0, running.output);
    const reply = await daemon.peer().reply("cb");
    assert.deepEqual(reply.result, { kind: "ok", content: "done" });
  });

  test("switching back holds the process, and a reconnect keeps the mode", async (t) => {
    const daemon = await FakeDaemon.start(t);
    const back = await script(
      `${connect(daemon)}client._setBackground(true); client._setBackground(false);`,
      1500,
    );
    assert.equal(back.status, null);
    daemon.answers.set("drop", (_params, peer) => {
      peer.socket.destroy();
      return undefined;
    });
    const peers = daemon.peers.length;
    const again = await script(
      `${connect(daemon, "{ autoReconnect: true }")}client._setBackground(true);
       await client._rpc("drop", {}).catch(() => {});
       console.log((await client._rpc("x", { id: "back" })).id);`,
    );
    assert.deepEqual([again.status, again.output], [0, "back\n"]);
    assert.equal(daemon.peers.length, peers + 2);
  });

  test("a private daemon lets a background host exit, and exits with it", {
    skip: needsDaemon,
  }, async () => {
    const options = `{ borrildBin: ${JSON.stringify(BORRILD)} }`;
    const local = `const client = BorrilClient.local(":memory:", ${options});\n`;
    const idle = await script(
      `${local}client._setBackground(true);
       await client.connect();
       console.log(client._managedProcess.pid);`,
    );
    assert.equal(idle.status, 0, idle.output);
    await until(() => !alive(Number(idle.output)));
    const killed = await script(
      `${local}await client.connect();
       console.log(client._managedProcess.pid);
       process.kill(process.pid, "SIGKILL");`,
    );
    assert.equal(killed.status, null);
    await until(() => !alive(Number(killed.output)));
  });

  test("Ctrl-C ends a private daemon only when it ends the host", {
    skip: needsDaemon,
  }, async () => {
    const start = `const client = BorrilClient.local(":memory:", {
        borrildBin: ${JSON.stringify(BORRILD)},
      });
      await client.connect();\n`;
    const ready = "console.log(client._managedProcess.pid);\n";
    const stopped = await script(`${start}${ready}`, 10_000, true);
    assert.equal(stopped.signal, "SIGINT");
    assert.ok(Number(stopped.output) > 0, stopped.output);
    await until(() => !alive(Number(stopped.output)));

    const handled = await script(
      `${start}process.once("SIGINT", () => {
         setTimeout(async () => {
           console.log((await client.daemonStats()).connectedPeers);
           await client.close();
         }, 200);
       });
       ${ready}`,
      10_000,
      true,
    );
    assert.equal(handled.status, 0, handled.output);
    const [pid, peers] = handled.output.trim().split("\n");
    assert.equal(peers, "1");
    assert.equal(alive(Number(pid)), false);
  });
});

describe("a real daemon", { skip: needsDaemon }, () => {
  function temporary(t: TestContext): string {
    const directory = mkdtempSync(join(tmpdir(), "borril-ts-real-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    return directory;
  }

  function local(
    t: TestContext,
    options: { db?: string; socket?: string; logger?: Logger } = {},
  ): BorrilClient {
    const client = BorrilClient.local(options.db ?? ":memory:", {
      borrildBin: BORRILD,
      logger: options.logger ?? recorder().logger,
      ...(options.socket !== undefined && { socket: options.socket }),
    });
    t.after(() => client.close());
    return client;
  }

  test("runs a tool turn over stdio, each stream seeing each event once", async (t) => {
    const client = local(t);
    client.addProvider(ProviderSpec.scripted("sp", [[["lookup", { path: "x" }]], "done"]));
    client.addTool(lookup());
    client.addTemplate(template("a"));
    const hello = await client.connect();
    assert.equal(hello.role, "host");
    const watched: string[] = [];
    const watching = (async () => {
      const stream = client.subscribeStream(INSTANCE, { subscribeDeltas: false });
      for await (const each of stream) {
        watched.push(each.type);
        if (each.type === "turn.completed") return;
      }
    })();
    await until(() => (client._subscribers.get(INSTANCE)?.[0]?.subscriptionId ?? null) !== null);
    const turn: string[] = [];
    for await (const each of client.dispatchStream(INSTANCE, "chat", "go")) turn.push(each.type);
    await within(watching, 5000);
    for (const seen of [turn, watched]) {
      for (const type of ["tool.started", "tool.finished", "turn.completed"]) {
        assert.equal(seen.filter((each) => each === type).length, 1, `${type} in ${seen}`);
      }
    }
    const pid = Number(client._managedProcess?.pid);
    await client.close();
    assert.equal(alive(pid), false);
  });

  test("cancelling a turn aborts its tool", async (t) => {
    const client = local(t);
    const started = Promise.withResolvers<AbortSignal>();
    client.addProvider(ProviderSpec.scripted("sp", [[["wait", {}]], "done"]));
    client.addTool({
      name: "wait",
      description: "Waits.",
      permission: "allow",
      run: (_args, { signal }) => {
        started.resolve(signal);
        return new Promise(() => {});
      },
    });
    client.addTemplate(template("a"));
    await client.connect();
    await client.dispatch(INSTANCE, "chat", "go");
    const signal = await within(started.promise, 5000);
    await client.cancel(INSTANCE);
    await until(() => signal.aborted);
    await client.close({ drainTimeoutMs: 50 });
  });

  test("a plain client observes, and a host back without its hooks drops them", async (t) => {
    const socket = join(temporary(t), "d.sock");
    const owner = local(t, { socket });
    await owner.connect();
    const observer = new BorrilClient({ socket, hostId: "debug" });
    t.after(() => observer.close());
    await observer.connect();
    assert.equal(observer.role, "observer");
    const stats = await observer.daemonStats();
    assert.equal(stats.connectedPeers, 2);
    assert.equal(stats.callbackPeerId, owner.connId);
    const host = async (withHook: boolean) => {
      const client = new BorrilClient({ socket, hostId: "returning", takeover: true });
      t.after(() => client.close());
      client.addTool(lookup());
      if (withHook) client.hook("before_tool", () => ({ action: "allow" }));
      await client.connect();
      return client;
    };
    const first = await host(true);
    assert.deepEqual((await first.daemonStats()).activeHooks, ["before_tool"]);
    await first.close();
    const second = await host(false);
    assert.deepEqual((await second.daemonStats()).activeHooks, []);
    await second.close();
    await observer.close();
    await owner.close();
    assert.equal(existsSync(socket), false);
  });

  test("a daemon that cannot start says why", async (t) => {
    const db = join(temporary(t), "agent.db");
    const { DatabaseSync } = await import("node:sqlite");
    const database = new DatabaseSync(db);
    database.exec("create table t (x); pragma user_version = 9999");
    database.close();
    const client = local(t, { db });
    await assert.rejects(
      client.connect(),
      (error) =>
        error instanceof BorrilError &&
        /newer than this build/.test(error.message) &&
        /upgrade (borrild|the SDK) with/.test(error.message),
    );
    assert.equal(client._managedProcess, null);
  });

  test("a client connects again after close", async (t) => {
    const client = local(t);
    await client.connect();
    await client.close();
    await client.connect();
    assert.equal((await client.daemonStats()).connectedPeers, 1);
  });

  test("connects made at once start one daemon", async (t) => {
    const client = local(t);
    const hellos = await Promise.all([client.connect(), client.connect()]);
    assert.equal(hellos[0].daemonBootId, hellos[1].daemonBootId);
    assert.equal((await client.daemonStats()).pid, client._managedProcess?.pid);
  });

  test("a socket left by a killed daemon does not stop the next one", async (t) => {
    const socket = join(temporary(t), "d.sock");
    const killed = local(t, { socket });
    await killed.connect();
    killed._managedProcess?.kill("SIGKILL");
    await killed.close();
    assert.equal(existsSync(socket), true);
    const client = local(t, { socket });
    await client.connect();
    assert.equal((await client.daemonStats()).pid, client._managedProcess?.pid);
  });

  test("a plugin's log line reaches the logger", async (t) => {
    const { logger, lines, fields } = recorder();
    const client = local(t, { logger });
    const args = { text: "probe says hello", level: "info", times: 1 };
    client.addProvider(ProviderSpec.scripted("sp", [[["log", args]], "Logged."]));
    await client.connect();
    const plugin = await client.loadWasmPlugin(PROBE);
    await client.upsertTemplate({ id: "a", model: "sp/m", plugins: [plugin] });
    for await (const _ of client.dispatchStream(INSTANCE, "chat", "log"));
    const expected = "borril_plugins::wasm: probe says hello 0 plugin=probe tool=log";
    await until(() => lines.some(([, line]) => line === expected));
    const index = lines.findIndex(([, line]) => line === expected);
    assert.equal(lines[index]?.[0], "info");
    assert.deepEqual(fields[index], {
      target: "borril_plugins::wasm",
      fields: { plugin: "probe", tool: "log" },
    });
  });
});

test("the default logger is used when none is given", () => {
  assert.equal(new BorrilClient().logger, defaultLogger);
});
