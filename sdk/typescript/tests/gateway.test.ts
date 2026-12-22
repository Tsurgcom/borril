import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer, type IncomingHttpHeaders, type Server } from "node:http";
import { type AddressInfo, createConnection } from "node:net";
import { join, resolve } from "node:path";
import { after, afterEach, before, beforeEach, describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import type {
  Agent,
  BorrilClient,
  BorrilRpcError,
  ConnectionOptions,
  ProviderSpec,
  WatchEvent,
} from "borril";
import type { Gateway, Principal } from "../examples/gateway/core.ts";
import { type StagedExamples, stageExamples } from "../scripts/stage-examples.ts";

type Script = Parameters<typeof ProviderSpec.scripted>[1];
type Fields = Record<string, unknown>;
type Frame = { id?: string; event?: string; data?: Fields };

const BORRILD = resolve(import.meta.dirname, "../../../target/debug/borrild");
const AGENT = "shop";
const USER_HEADER = "x-test-user";
const needsDaemon = existsSync(BORRILD) ? false : "build borrild: cargo build --bin borrild";

let staged: StagedExamples;
let sdk: StagedExamples["sdk"];
let core: typeof import("../examples/gateway/core.ts");
let http: typeof import("../examples/gateway/http.ts");

before(async () => {
  staged = await stageExamples();
  sdk = staged.sdk;
  core = (await staged.load("gateway/core.ts")) as typeof core;
  http = (await staged.load("gateway/http.ts")) as typeof http;
});

after(() => staged?.remove());

function fakeAuth(headers: IncomingHttpHeaders): Principal | null {
  const user = headers[USER_HEADER];
  return typeof user === "string" && user ? { userId: user } : null;
}

function defer(): { promise: Promise<void>; resolve: () => void } {
  let release = () => {};
  const promise = new Promise<void>((done) => {
    release = done;
  });
  return { promise, resolve: release };
}

async function within<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  const timer = new AbortController();
  try {
    return await Promise.race([
      promise,
      sleep(ms, undefined, { signal: timer.signal }).then(() => {
        throw new Error(`${what} took over ${ms} ms`);
      }),
    ]);
  } finally {
    timer.abort();
  }
}

class Daemon {
  readonly args: string[];
  readonly directory = mkdtempSync("/tmp/bgw");
  readonly socket = join(this.directory, "d.sock");
  process: ChildProcess | null = null;

  constructor(...args: string[]) {
    this.args = args;
  }

  async start(): Promise<void> {
    this.process = spawn(
      BORRILD,
      ["--socket", this.socket, "--db", join(this.directory, "d.db"), ...this.args],
      { stdio: "ignore" },
    );
    for (let i = 0; i < 400; i++) {
      if (existsSync(this.socket)) return;
      await sleep(25);
    }
    throw new Error("borrild did not create its socket");
  }

  async stop(): Promise<void> {
    const child = this.process;
    this.process = null;
    if (child !== null && child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill("SIGTERM");
      await exited;
    }
  }

  remove(): void {
    rmSync(this.directory, { recursive: true, force: true });
  }
}

class Http {
  readonly server: Server;

  constructor(gateway: Gateway, authenticate?: typeof fakeAuth) {
    this.server = createServer(http.gatewayListener(gateway, authenticate));
  }

  async listen(): Promise<this> {
    this.server.listen(0, "127.0.0.1");
    await once(this.server, "listening");
    return this;
  }

  async close(): Promise<void> {
    this.server.closeAllConnections();
    this.server.close();
    await once(this.server, "close");
  }

  url(path: string): string {
    return `http://127.0.0.1:${(this.server.address() as AddressInfo).port}${path}`;
  }

  async call(
    method: string,
    path: string,
    user: string | null,
    body?: unknown,
    headers: Record<string, string> = {},
  ): Promise<{ status: number; body: Fields }> {
    const response = await fetch(this.url(path), {
      method,
      headers: { ...headers, ...(user === null ? {} : { [USER_HEADER]: user }) },
      ...(body === undefined || method === "GET" ? {} : { body: JSON.stringify(body) }),
    });
    return { status: response.status, body: (await response.json()) as Fields };
  }

  async sse(
    user: string,
    options: {
      lastEventId?: string;
      until?: (frames: Frame[]) => boolean;
      stop?: Promise<void>;
      timeoutMs?: number;
    } = {},
  ): Promise<{ status: number; frames: Frame[] }> {
    const gone = new AbortController();
    const timer = setTimeout(() => gone.abort(), options.timeoutMs ?? 10_000);
    options.stop?.then(() => gone.abort());
    const frames: Frame[] = [];
    let status = 0;
    try {
      const response = await fetch(this.url("/v1/events/stream"), {
        headers: {
          [USER_HEADER]: user,
          ...(options.lastEventId === undefined ? {} : { "last-event-id": options.lastEventId }),
        },
        signal: gone.signal,
      });
      status = response.status;
      const decoder = new TextDecoder();
      let buffer = "";
      for await (const chunk of response.body ?? []) {
        buffer += decoder.decode(chunk, { stream: true });
        const parts = buffer.split("\n\n");
        buffer = parts.pop() ?? "";
        for (const part of parts) {
          frames.push(parseFrame(part));
          if (options.until?.(frames)) return { status, frames };
        }
      }
    } catch (error) {
      if (!gone.signal.aborted) throw error;
    } finally {
      clearTimeout(timer);
      gone.abort();
    }
    return { status, frames };
  }
}

function parseFrame(chunk: string): Frame {
  const frame: Frame = {};
  for (const line of chunk.split("\n")) {
    const split = line.indexOf(": ");
    const value = line.slice(split + 2);
    const key = line.slice(0, split);
    if (key === "data") frame.data = JSON.parse(value) as Fields;
    else if (key === "id" || key === "event") frame[key] = value;
  }
  return frame;
}

function hasTerminal(count: number): (frames: Frame[]) => boolean {
  return (frames) =>
    frames.filter(({ event }) => event === "turn.completed" || event === "turn.suspended").length >=
    count;
}

async function rpcError(promise: Promise<unknown>, code: number): Promise<BorrilRpcError> {
  let caught: unknown;
  await assert.rejects(promise, (error) => {
    caught = error;
    return error instanceof sdk.BorrilRpcError && error.code === code;
  });
  return caught as BorrilRpcError;
}

interface World {
  daemon: Daemon;
  gate: ReturnType<typeof defer>;
  entered: ReturnType<typeof defer>;
  host: Agent;
  gateway: Gateway;
  http: Http;
  clients: BorrilClient[];
}

let world: World;

function makeHost(script: Script): Agent {
  const { gate, entered, daemon } = world;
  return new sdk.Agent({
    name: AGENT,
    model: "scripted/m",
    provider: sdk.ProviderSpec.scripted("scripted", script),
    tools: [
      sdk.tool({
        name: "transfer",
        description: "Moves money.",
        params: { amount: sdk.s.integer("How much.") },
        permission: sdk.Permission.ASK,
        run: ({ amount }) => ({ moved: amount }),
      }),
      sdk.tool({
        name: "slow",
        description: "Waits until the test releases it.",
        permission: sdk.Permission.ALLOW,
        run: async () => {
          entered.resolve();
          await gate.promise;
          return "released";
        },
      }),
    ],
    socket: daemon.socket,
  });
}

function useGateway(script: Script, daemonArgs: string[] = []): void {
  beforeEach(async () => {
    const daemon = new Daemon(...daemonArgs);
    world = { daemon, gate: defer(), entered: defer(), clients: [] } as unknown as World;
    await daemon.start();
    world.host = makeHost(script);
    await world.host.start();
    world.gateway = new core.Gateway({ socket: daemon.socket, agent: AGENT });
    await world.gateway.start();
    world.http = await new Http(world.gateway, fakeAuth).listen();
  });

  afterEach(async () => {
    world.gate?.resolve();
    for (const client of world.clients) await client.close();
    await world.http?.close();
    await world.gateway?.close();
    await within(world.host?.close() ?? Promise.resolve(), 5000, "closing the host").catch(
      () => {},
    );
    await world.daemon.stop();
    world.daemon.remove();
  });
}

async function send(user: string, text: string, key: string = randomUUID()): Promise<string> {
  const { status, body } = await world.http.call("POST", "/v1/messages", user, {
    text,
    idempotency_key: key,
  });
  assert.equal(status, 202, JSON.stringify(body));
  return String(body.turn_id);
}

async function waitEvent(user: string, kind: string, count = 1): Promise<Fields[]> {
  for (let i = 0; i < 200; i++) {
    const { status, body } = await world.http.call("GET", "/v1/events?cursor=0", user);
    assert.equal(status, 200, JSON.stringify(body));
    const events = body.events as Fields[];
    if (events.filter(({ type }) => type === kind).length >= count) return events;
    await sleep(50);
  }
  throw new Error(`${user} never reached ${count} x ${kind}`);
}

function dataOf(events: Fields[], kind: string, index = 0): Fields {
  const event = events.filter(({ type }) => type === kind)[index];
  assert.ok(event, `no ${kind} at ${index}`);
  return event.data as Fields;
}

async function rawClient(options: ConnectionOptions = {}): Promise<BorrilClient> {
  const client = new sdk.BorrilClient({
    socket: world.daemon.socket,
    role: "client",
    ...options,
  });
  world.clients.push(client);
  await client.connect();
  return client;
}

const instanceOf = (user: string) => world.gateway.instanceFor({ userId: user });
const keyOf = (user: string) => instanceOf(user).slice(AGENT.length + 1);

async function onlyApproval(user: string): Promise<Fields> {
  const { status, body } = await world.http.call("GET", "/v1/approvals", user);
  assert.equal(status, 200, JSON.stringify(body));
  const approvals = body.approvals as Fields[];
  assert.equal(approvals.length, 1);
  return approvals[0] as Fields;
}

const OK: Script = Array.from({ length: 50 }, () => "ok");

describe("authentication", () => {
  const routes: [string, string][] = [
    ["POST", "/v1/messages"],
    ["GET", "/v1/events"],
    ["GET", "/v1/events/stream"],
    ["GET", "/v1/approvals"],
    ["POST", "/v1/approvals/x"],
    ["POST", "/v1/cancel"],
    ["GET", "/nope"],
  ];

  async function refused(server: Http, user: string | null): Promise<void> {
    try {
      for (const [method, path] of routes) {
        const answer = await server.call(method, path, user, { text: "x" });
        assert.deepEqual(answer, { status: 401, body: { error: "unauthenticated" } }, path);
      }
    } finally {
      await server.close();
    }
  }

  test("every route refuses an unauthenticated request", async () => {
    const gateway = new core.Gateway({ socket: "/nonexistent.sock", agent: AGENT });
    await refused(await new Http(gateway).listen(), "alice");
    await refused(await new Http(gateway, fakeAuth).listen(), null);
  });

  test("an authenticator that throws refuses the request and leaks nothing", async (t) => {
    const logged = t.mock.method(console, "error", () => {});
    const gateway = new core.Gateway({ socket: "/nonexistent.sock", agent: AGENT });
    const server = await new Http(gateway, () => {
      throw new Error("secret detail");
    }).listen();
    try {
      const answer = await server.call("GET", "/v1/events", "alice");
      assert.deepEqual(answer, { status: 500, body: { error: "internal" } });
      assert.equal(logged.mock.callCount(), 1);
    } finally {
      await server.close();
    }
  });
});

describe("request bodies", () => {
  async function serve(use: (server: Http) => Promise<void>): Promise<void> {
    const gateway = new core.Gateway({ socket: "/nonexistent.sock", agent: AGENT });
    const server = await new Http(gateway, fakeAuth).listen();
    try {
      await use(server);
    } finally {
      await server.close();
    }
  }

  test("a body that is not a JSON object is a bad request", () =>
    serve(async (server) => {
      for (const body of ["{", "[1]", "null", '"x"']) {
        const response = await fetch(server.url("/v1/messages"), {
          method: "POST",
          headers: { [USER_HEADER]: "alice" },
          body,
        });
        assert.equal(response.status, 400, body);
        assert.equal(((await response.json()) as Fields).error, "bad_request", body);
      }
    }));

  test("an oversized body is refused", () =>
    serve(async (server) => {
      const answer = await server.call("POST", "/v1/messages", "alice", {
        text: "x".repeat(2 * 1024 * 1024),
      });
      assert.deepEqual([answer.status, answer.body.error], [413, "too_large"]);
    }));

  test("an answer that is not true or false approves nothing", () =>
    serve(async (server) => {
      const answer = await server.call("POST", "/v1/approvals/x", "alice", { approve: "false" });
      assert.deepEqual([answer.status, answer.body.error], [400, "bad_request"]);
    }));

  test("a malformed path is a bad request", () =>
    serve(async (server) => {
      const { port } = server.server.address() as AddressInfo;
      const socket = createConnection(port, "127.0.0.1");
      socket.end(
        `POST /v1/approvals/%zz HTTP/1.1\r\nhost: x\r\n${USER_HEADER}: alice\r\n` +
          "content-length: 2\r\nconnection: close\r\n\r\n{}",
      );
      let answer = "";
      for await (const chunk of socket) answer += String(chunk);
      assert.match(answer, /^HTTP\/1\.1 400 /);
    }));
});

describe("isolation", { skip: needsDaemon }, () => {
  useGateway([
    [["transfer", { amount: 5 }]],
    [["transfer", { amount: 5 }]],
    ...Array.from({ length: 20 }, () => "done"),
  ]);

  test("the session key comes only from the principal", async () => {
    const sent = await world.http.call("POST", "/v1/messages", "alice", {
      text: "pay",
      idempotency_key: "k",
      session: "bob",
      instance_id: `${AGENT}:bob`,
    });
    assert.equal(sent.status, 202);
    await waitEvent("alice", "turn.suspended");
    assert.ok(!instanceOf("alice").includes("alice"));
    assert.notEqual(instanceOf("alice"), instanceOf("bob"));
    const client = await rawClient();
    assert.equal((await client.inspect(`${AGENT}:bob`)).found, false);

    const pending = await onlyApproval("alice");
    const approvals = await world.http.call("GET", "/v1/approvals", "bob");
    assert.deepEqual(approvals.body.approvals, []);
    const events = await world.http.call("GET", "/v1/events", "bob");
    assert.deepEqual(events.body.events, []);
    const stream = await world.http.sse("bob", { timeoutMs: 500 });
    assert.deepEqual(stream, { status: 200, frames: [] });
    const answer = await world.http.call("POST", `/v1/approvals/${pending.interaction_id}`, "bob", {
      approve: true,
    });
    assert.equal(answer.status, 409, JSON.stringify(answer.body));
    await onlyApproval("alice");
  });

  test("an unscoped client connection reads every user's session", async () => {
    await send("alice", "pay");
    await waitEvent("alice", "turn.suspended");
    const client = await rawClient();
    const listed = await client.listInstances({ templateId: AGENT, lifecycle: "suspended" });
    const entry = listed.find(({ instanceId }) => instanceId === instanceOf("alice"));
    const payload = entry?.suspendedInteraction?.payload as Fields;
    assert.deepEqual(payload.args, { amount: 5 });
    const history = await client.instanceHistory(instanceOf("alice"));
    assert.ok(history.entries.length > 0);
  });

  test("a scoped connection is refused other keys", async () => {
    await send("alice", "pay");
    await waitEvent("alice", "turn.suspended");
    const alice = instanceOf("alice");
    const mine = await rawClient({ scope: { keys: [keyOf("alice")] } });
    assert.equal((await mine.inspect(alice)).found, true);
    const listed = await mine.listInstances({ templateId: AGENT });
    assert.deepEqual(
      listed.map(({ instanceId }) => instanceId),
      [alice],
    );
    const other = await rawClient({ scope: { keyPrefix: "u-none-" } });
    for (const probe of [
      () => other.inspect(alice),
      () => other.eventsSince(alice),
      () => other.instanceHistory(alice),
      () => other.dispatch(alice, "chat", "x"),
      () => other.cancel(alice),
    ]) {
      await rpcError(probe(), sdk.OUT_OF_SCOPE_CODE);
    }
    assert.deepEqual(await other.listInstances({ templateId: AGENT }), []);
  });

  test("actingAs refuses a principal with control characters", async () => {
    const client = await rawClient();
    for (const bad of ["", "a\nb", "a\x00", "x".repeat(257), "a\x7f"]) {
      assert.throws(() => client.actingAs(bad), sdk.BorrilValueError);
    }
    client.actingAs("alice é");
  });

  test("pending approvals can be listed for one user", async () => {
    await send("alice", "pay");
    await send("bob", "pay");
    await waitEvent("alice", "turn.suspended");
    await waitEvent("bob", "turn.suspended");
    const client = await rawClient();
    const listed = await client.listInstances({
      templateId: AGENT,
      lifecycle: "suspended",
      key: keyOf("alice"),
    });
    assert.deepEqual(
      listed.map(({ instanceId }) => instanceId),
      [instanceOf("alice")],
    );
  });
});

describe("idempotency", { skip: needsDaemon }, () => {
  useGateway(OK);

  test("a replayed send returns the same turn", async () => {
    const first = await send("alice", "hello", "key-1");
    assert.equal(await send("alice", "hello", "key-1"), first);
    assert.notEqual(await send("bob", "hello", "key-1"), first);
    const conflict = await world.http.call("POST", "/v1/messages", "alice", {
      text: "different",
      idempotency_key: "key-1",
    });
    assert.equal(conflict.status, 409, JSON.stringify(conflict.body));
    const events = await waitEvent("alice", "turn.completed");
    assert.equal(events.filter(({ type }) => type === "turn.completed").length, 1);
  });

  test("the key may come from the Idempotency-Key header", async () => {
    const sent = await world.http.call(
      "POST",
      "/v1/messages",
      "alice",
      { text: "hello" },
      { "idempotency-key": "key-1" },
    );
    assert.equal(sent.status, 202);
    assert.equal(sent.body.turn_id, await send("alice", "hello", "key-1"));
  });

  test("an idempotency conflict has its own code", async () => {
    const client = await rawClient();
    const first = await client.dispatch(`${AGENT}:k`, "chat", "a", { idempotencyKey: "z" });
    const error = await rpcError(
      client.dispatch(`${AGENT}:k`, "chat", "b", { idempotencyKey: "z" }),
      sdk.IDEMPOTENCY_CONFLICT_CODE,
    );
    assert.equal((error.data as Fields).turn_id, first);
  });
});

describe("streaming", { skip: needsDaemon }, () => {
  useGateway([[["slow", {}]], "slow done", ...OK]);

  test("subscribing mid-turn returns a snapshot", async () => {
    await send("alice", "go");
    await within(world.entered.promise, 10_000, "the tool call");
    const client = await rawClient();
    const reply = await client.subscribe(instanceOf("alice"));
    assert.equal(reply.activeTurn?.tool?.name, "slow");
    assert.ok(reply.activeTurn?.turnId);
    const { frames } = await world.http.sse("alice", { until: (seen) => seen.length > 0 });
    assert.equal(frames[0]?.event, "subscribed");
    const active = frames[0]?.data?.active_turn as Fields | undefined;
    assert.equal(active?.turn_id, reply.activeTurn?.turnId);
  });

  test("stored and streamed events share one vocabulary", async () => {
    await send("alice", "go");
    await within(world.entered.promise, 10_000, "the tool call");
    world.gate.resolve();
    await waitEvent("alice", "turn.completed");
    const client = await rawClient();
    const { events } = await client.eventsSince(instanceOf("alice"));
    assert.deepEqual(
      events.map(({ type, durable }) => [type, durable]),
      [["turn.completed", true]],
    );
  });

  test("a turn finishes after its stream client is dropped", async () => {
    const stop = defer();
    const watching = world.http.sse("alice", { stop: stop.promise });
    await send("alice", "go");
    await within(world.entered.promise, 10_000, "the tool call");
    stop.resolve();
    assert.equal((await watching).status, 200);
    world.gate.resolve();
    const events = await waitEvent("alice", "turn.completed");
    assert.equal(dataOf(events, "turn.completed").output, "slow done");
  });

  test("a dropped stream client leaves no subscription behind", async () => {
    const stop = defer();
    const watching = world.http.sse("alice", { stop: stop.promise });
    const { _subscribers } = world.gateway.client;
    const open = () => [..._subscribers.values()].reduce((sum, slots) => sum + slots.length, 0);
    for (let i = 0; i < 100 && open() === 0; i++) await sleep(20);
    assert.equal(open(), 1);
    await sleep(100);
    stop.resolve();
    await watching;
    for (let i = 0; i < 100 && open() > 0; i++) await sleep(20);
    assert.equal(open(), 0);
  });

  test("cancel stops the running turn", async () => {
    const turn = await send("alice", "go");
    await within(world.entered.promise, 10_000, "the tool call");
    const cancelled = await world.http.call("POST", "/v1/cancel", "alice");
    assert.deepEqual(cancelled, { status: 200, body: { cancelled: true, turn_id: turn } });
    const events = await waitEvent("alice", "turn.failed");
    const failed = events.find(({ type }) => type === "turn.failed");
    assert.match(JSON.stringify(failed?.data), /cancel/i);
    assert.equal((await world.http.call("POST", "/v1/cancel", "bob")).status, 200);
  });

  test("cancel by turn id says whether it cancelled", async () => {
    const turn = await send("alice", "go");
    await within(world.entered.promise, 10_000, "the tool call");
    const client = await rawClient();
    const inst = instanceOf("alice");
    assert.equal((await client.cancel(inst, { turnId: "not-this-turn" })).cancelled, false);
    const result = await client.cancel(inst, { turnId: turn });
    assert.deepEqual([result.cancelled, result.turnId], [true, turn]);
    await waitEvent("alice", "turn.failed");
    assert.equal((await client.cancel(inst, { turnId: turn })).cancelled, false);
  });
});

describe("cursors", { skip: needsDaemon }, () => {
  useGateway(OK);

  async function erase(user: string): Promise<void> {
    await world.host.client.instanceDelete(AGENT, keyOf(user));
  }

  test("reconnecting from Last-Event-ID misses no durable event", async () => {
    for (let i = 0; i < 3; i++) await send("alice", `m${i}`);
    const stored = await waitEvent("alice", "turn.completed", 3);
    assert.deepEqual(
      stored.map(({ seq }) => seq),
      [1, 2, 3],
    );
    const first = await world.http.sse("alice", {
      until: (frames) => frames.some(({ id }) => id !== undefined),
    });
    const lastEventId = first.frames.findLast(({ id }) => id !== undefined)?.id;
    assert.equal(lastEventId, "1");
    await send("alice", "m3");
    const rest = await world.http.sse("alice", { lastEventId, until: hasTerminal(3) });
    assert.deepEqual(
      rest.frames.flatMap(({ id }) => (id === undefined ? [] : [Number(id)])),
      [2, 3, 4],
    );
  });

  test("the gateway refuses impossible and malformed cursors", async () => {
    await send("alice", "m");
    await waitEvent("alice", "turn.completed");
    const past = await world.http.call("GET", "/v1/events?cursor=999", "alice");
    assert.deepEqual([past.status, past.body.error], [409, "cursor_invalid"]);
    assert.equal((await world.http.sse("alice", { lastEventId: "999" })).status, 409);
    const malformed = await world.http.call("GET", "/v1/events?cursor=x", "alice");
    assert.equal(malformed.status, 400);
  });

  test("the daemon refuses a cursor past the head", async () => {
    await send("alice", "m");
    await waitEvent("alice", "turn.completed");
    const client = await rawClient();
    const inst = instanceOf("alice");
    const error = await rpcError(
      client.eventsSince(inst, { afterSeq: 999 }),
      sdk.CURSOR_INVALID_CODE,
    );
    assert.equal((error.data as Fields).latest_seq, 1);
    const page = await client.eventsSince(inst, { afterSeq: 1 });
    assert.deepEqual([page.events.length, page.latestSeq], [0, 1]);
  });

  test("a cursor from an erased session is detected", async () => {
    await send("alice", "before");
    await waitEvent("alice", "turn.completed");
    await erase("alice");
    for (let i = 0; i < 3; i++) await send("alice", `after${i}`);
    await waitEvent("alice", "turn.completed", 3);
    const answer = await world.http.call("GET", "/v1/events?cursor=1", "alice");
    assert.equal(answer.status, 409, JSON.stringify(answer.body));
  });

  test("the daemon keeps seqs monotonic across erasure", async () => {
    await send("alice", "before");
    await waitEvent("alice", "turn.completed");
    await erase("alice");
    await send("alice", "after");
    await waitEvent("alice", "turn.completed");
    const client = await rawClient();
    const inst = instanceOf("alice");
    const page = await client.eventsSince(inst);
    const oldest = page.events[0]?.eventSeq ?? 0;
    assert.ok(oldest > 1);
    assert.equal(page.oldestSeq, oldest);
    await rpcError(client.eventsSince(inst, { afterSeq: 1 }), sdk.CURSOR_EXPIRED_CODE);
  });
});

describe("approvals", { skip: needsDaemon }, () => {
  useGateway([[["transfer", { amount: 5 }]], "paid", ...OK]);

  async function suspendAlice(): Promise<string> {
    await send("alice", "pay");
    await waitEvent("alice", "turn.suspended");
    const pending = await onlyApproval("alice");
    assert.deepEqual([pending.tool_name, pending.args], ["transfer", { amount: 5 }]);
    return String(pending.interaction_id);
  }

  async function principalAnswers(): Promise<{ client: BorrilClient; iid: string }> {
    const client = await rawClient({ label: "gateway" });
    const alice = client.actingAs("alice");
    const inst = instanceOf("alice");
    await alice.dispatch(inst, "chat", "pay");
    await waitEvent("alice", "turn.suspended");
    const iid = (await client.inspect(inst)).instance?.suspendedInteraction?.interactionId;
    assert.ok(iid);
    await alice.resume(inst, iid, sdk.ResumeDecision.approve());
    await waitEvent("alice", "turn.completed");
    return { client, iid };
  }

  test("the lifecycle of a pending approval, and who may answer it", async () => {
    const iid = await suspendAlice();
    const bob = await world.http.call("GET", "/v1/approvals", "bob");
    assert.deepEqual(bob.body.approvals, []);
    const approve = (id: string) =>
      world.http.call("POST", `/v1/approvals/${id}`, "alice", { approve: true });
    const bogus = await approve("approve_bogus");
    assert.deepEqual([bogus.status, bogus.body.error], [409, "conflict"]);
    const applied = await approve(iid);
    assert.equal(applied.status, 200, JSON.stringify(applied.body));
    assert.deepEqual([applied.body.interaction_id, applied.body.replayed], [iid, false]);
    assert.equal((await approve(iid)).status, 409);
    await waitEvent("alice", "turn.completed");
  });

  test("events name the principal and a client source", async () => {
    const watcher = await rawClient({ role: "observer" });
    const seen: WatchEvent[] = [];
    const answered = () => seen.filter(({ type }) => type === "interaction_answered");
    const stream = watcher.watch(instanceOf("alice"));
    const following = (async () => {
      for await (const event of stream) seen.push(event);
    })();
    try {
      await principalAnswers();
      for (let i = 0; i < 100 && answered().length === 0; i++) await sleep(50);
    } finally {
      await stream.return();
      await following;
    }
    assert.deepEqual(
      answered().map(({ data }) => [data.by, data.principal]),
      [["gateway", "alice"]],
    );
    const said = seen.find(({ type }) => type === "user_message");
    assert.deepEqual(said?.data.source, { by: "gateway", kind: "client", principal: "alice" });
  });

  test("an answer is durable with its principal", async () => {
    const { client, iid } = await principalAnswers();
    const inst = instanceOf("alice");
    const { events } = await client.eventsSince(inst);
    const answers = events.filter(({ type }) => type === "interaction.answered");
    assert.equal(answers.length, 1);
    const data = answers[0]?.data ?? {};
    assert.deepEqual([data.interaction_id, data.principal, data.approved], [iid, "alice", true]);
    const { entries } = await client.instanceHistory(inst);
    for (const kind of ["ToolResult", "UserInput"]) {
      const entry = entries.find((item) => kind in (item.kind as object));
      assert.equal(entry?.principal, "alice", kind);
    }
  });

  test("answer failures have distinct codes", async () => {
    const iid = await suspendAlice();
    const client = await rawClient();
    const inst = instanceOf("alice");
    const approve = sdk.ResumeDecision.approve();
    const notPending = sdk.INTERACTION_NOT_PENDING_CODE;
    await rpcError(client.resume(inst, "approve_bogus", approve), notPending);
    await rpcError(client.resume(`${AGENT}:other`, iid, approve), notPending);
    const first = await client.actingAs("alice").resume(inst, iid, approve);
    const error = await rpcError(client.resume(inst, iid, approve), sdk.ALREADY_ANSWERED_CODE);
    const data = error.data as Fields;
    assert.deepEqual([data.principal, data.approved, data.turn_id], ["alice", true, first.turnId]);
  });

  test("a retried answer with the same key is applied once", async () => {
    const iid = await suspendAlice();
    const client = await rawClient();
    const inst = instanceOf("alice");
    const answer = (idempotencyKey: string) =>
      client.resume(inst, iid, sdk.ResumeDecision.approve(), { idempotencyKey });
    const first = await answer("answer-1");
    const again = await answer("answer-1");
    assert.deepEqual([again.turnId, again.replayed], [first.turnId, true]);
    await waitEvent("alice", "turn.completed");
    const { events } = await client.eventsSince(inst);
    assert.equal(events.filter(({ type }) => type === "interaction.answered").length, 1);
    await rpcError(answer("answer-2"), sdk.ALREADY_ANSWERED_CODE);
  });
});

describe("restart", { skip: needsDaemon }, () => {
  const script: Script = [[["transfer", { amount: 9 }]], "paid after restart"];
  useGateway(script);

  async function restartDaemon(): Promise<void> {
    await world.daemon.stop();
    await world.daemon.start();
    for (let i = 0; i < 60; i++) {
      const listed = await world.host.client
        .registryList({ include: ["templates"] })
        .catch(() => null);
      if (listed?.templates?.length) return;
      await sleep(50);
    }
    await within(world.host.close(), 5000, "closing the host").catch(() => {});
    world.host = makeHost(script);
    await world.host.start();
  }

  test("a suspended turn survives a daemon restart", async () => {
    await send("alice", "pay");
    await waitEvent("alice", "turn.suspended");
    await restartDaemon();
    const approve = async (id: unknown) => {
      const answer = await world.http.call("POST", `/v1/approvals/${id}`, "alice", {
        approve: true,
      });
      assert.equal(answer.status, 200, JSON.stringify(answer.body));
    };
    await approve((await onlyApproval("alice")).interaction_id);
    const suspended = await waitEvent("alice", "turn.suspended", 2);
    const interaction = dataOf(suspended, "turn.suspended", 1).interaction as Fields;
    await approve(interaction.interaction_id);
    const events = await waitEvent("alice", "turn.completed");
    assert.equal(dataOf(events, "turn.completed").output, "paid after restart");
    const client = await rawClient();
    const { entries } = await client.instanceHistory(instanceOf("alice"));
    const results = entries.flatMap(({ kind }) => {
      const result = (kind as Record<string, Fields | undefined>).ToolResult;
      return result === undefined ? [] : [result.content];
    });
    assert.deepEqual(results, [{ moved: 9 }, { moved: 9 }]);
  });

  test("a dead connection raises a typed error", async () => {
    const client = await rawClient({ autoReconnect: false });
    await client.inspect(`${AGENT}:x`);
    await restartDaemon();
    await assert.rejects(client.inspect(`${AGENT}:x`), sdk.BorrilConnectionLost);
  });

  test("an idle client connection reconnects itself", async () => {
    const client = await rawClient({ autoReconnect: true });
    await client.inspect(`${AGENT}:x`);
    await restartDaemon();
    await client.inspect(`${AGENT}:x`);
  });
});

describe("overload", { skip: needsDaemon }, () => {
  useGateway(
    Array.from({ length: 1200 }, () => "ok"),
    ["--max-inflight-requests", "4"],
  );

  function neverWait(client: BorrilClient): void {
    client._rpcSem = null;
    client._maxOverloadRetries = 0;
  }

  test("the gateway reports overload", async () => {
    neverWait(world.gateway.client);
    const sends = await Promise.allSettled(
      Array.from({ length: 400 }, (_, i) => world.gateway.send({ userId: `p${i}` }, "hi", `k${i}`)),
    );
    const errors = sends.flatMap((sent) => (sent.status === "rejected" ? [sent.reason] : []));
    assert.ok(errors.length > 0);
    assert.deepEqual(
      errors.filter((error) => !(error instanceof core.Overloaded)),
      [],
    );
  });

  test("overload has its own retryable error", async () => {
    const client = await rawClient();
    neverWait(client);
    const results = await Promise.allSettled(
      Array.from({ length: 400 }, (_, i) => client.dispatch(`${AGENT}:o${i}`, "chat", "hi")),
    );
    const errors = results.flatMap((sent) => (sent.status === "rejected" ? [sent.reason] : []));
    assert.ok(errors.length > 0);
    for (const error of errors) {
      assert.ok(error instanceof sdk.BorrilRpcError);
      assert.equal(error.code, sdk.OVERLOADED_CODE);
      assert.ok(Number((error.data as Fields).retry_after_ms) > 0);
    }
  });
});

test("the in-flight limit is configurable", { skip: needsDaemon }, async () => {
  const daemon = new Daemon("--max-inflight-requests", "2");
  try {
    await daemon.start();
    const client = new sdk.BorrilClient({ socket: daemon.socket, role: "client" });
    await client.connect();
    try {
      assert.equal((await client.daemonStats()).maxInflightRequests, 2);
    } finally {
      await client.close();
    }
  } finally {
    await daemon.stop();
    daemon.remove();
  }
});

describe("fan-out", { skip: needsDaemon }, () => {
  useGateway(OK);

  async function runTurns(client: BorrilClient, inst: string, ...texts: string[]): Promise<void> {
    for (const text of texts) {
      await client.waitTurn(inst, await client.dispatch(inst, "chat", text));
    }
  }

  test("a default dispatch reaches each subscriber once", async () => {
    const client = await rawClient();
    const inst = `${AGENT}:fan`;
    await runTurns(client, inst, "a");
    const seen: { type: string; seq: number | null; stream: boolean }[] = [];
    const synced = defer();
    const stream = client.subscribeStream(inst, { afterSeq: 0, idleTimeoutMs: null });
    const following = (async () => {
      let first = true;
      for await (const event of stream) {
        if (first) synced.resolve();
        else
          seen.push({ type: event.type, seq: event.eventSeq, stream: "stream_id" in event.data });
        first = false;
      }
    })();
    await within(synced.promise, 10_000, "the first event");
    await client.dispatch(inst, "chat", "b");
    await sleep(1500);
    await stream.return();
    await following;
    const count = (kind: string) => seen.filter(({ type }) => type === kind).length;
    assert.deepEqual([count("turn.started"), count("turn.completed")], [1, 1]);
    assert.ok(seen.every((event) => event.stream));
  });

  test("live events are marked not durable", async () => {
    const client = await rawClient();
    const inst = `${AGENT}:seq`;
    await runTurns(client, inst, "a", "b");
    const events: { durable: unknown; seq: number | null }[] = [];
    const following = (async () => {
      const stream = client.subscribeStream(inst, { afterSeq: 1, idleTimeoutMs: null });
      for await (const event of stream) {
        events.push({ durable: event.data.durable, seq: event.eventSeq });
        if (event.type === "turn.completed" && events.length > 1) return;
      }
    })();
    await sleep(300);
    await client.dispatch(inst, "chat", "c");
    await within(following, 5000, "the turn");
    for (const { durable, seq } of events) {
      assert.equal(typeof durable, "boolean");
      assert.equal(seq !== null, durable);
    }
    assert.ok(events.some(({ durable }) => durable === false));
  });
});

describe("roles", { skip: needsDaemon }, () => {
  useGateway(OK);

  test("what a client and an observer may call", async () => {
    const inst = `${AGENT}:roles`;
    const client = await rawClient();
    const observer = await rawClient({ role: "observer" });
    await client.dispatch(inst, "chat", "hi");
    await client.waitTurn(inst, await client.dispatch(inst, "chat", "again"));
    const probes: Record<string, (conn: BorrilClient) => Promise<unknown>> = {
      inspect: (conn) => conn.inspect(inst),
      listInstances: (conn) => conn.listInstances(),
      instanceHistory: (conn) => conn.instanceHistory(inst),
      eventsSince: (conn) => conn.eventsSince(inst),
      steer: (conn) => conn.steer(inst, "x"),
      cancel: (conn) => conn.cancel(inst),
      dispatch: (conn) => conn.dispatch(inst, "chat", "x"),
      instanceDelete: (conn) => conn.instanceDelete(AGENT, "roles"),
      daemonStats: (conn) => conn.daemonStats(),
    };
    const outcome: Record<string, unknown[]> = {};
    for (const [name, probe] of Object.entries(probes)) {
      outcome[name] = [];
      for (const [role, conn] of [
        ["client", client],
        ["observer", observer],
      ] as const) {
        try {
          await probe(conn);
          outcome[name].push("ok");
        } catch (error) {
          assert.ok(error instanceof sdk.BorrilRpcError, String(error));
          assert.ok(error.message.includes(`is not permitted on a '${role}' connection`));
          outcome[name].push(error.code);
        }
      }
    }
    const forbidden = sdk.ROLE_FORBIDDEN_CODE;
    assert.deepEqual(outcome, {
      inspect: ["ok", "ok"],
      listInstances: ["ok", "ok"],
      instanceHistory: ["ok", "ok"],
      eventsSince: ["ok", "ok"],
      steer: ["ok", forbidden],
      cancel: ["ok", forbidden],
      dispatch: ["ok", forbidden],
      instanceDelete: [forbidden, forbidden],
      daemonStats: ["ok", "ok"],
    });
    assert.equal((await client.inspect(inst)).found, true);
  });
});

describe("SDK surface", { skip: needsDaemon }, () => {
  useGateway(OK);

  test("inspect returns a typed result", async () => {
    const client = await rawClient();
    const inst = `${AGENT}:t`;
    await client.waitTurn(inst, await client.dispatch(inst, "chat", "hi"));
    assert.ok((await client.inspect(inst)) instanceof sdk.InstanceInspection);
  });

  test("connectUds takes a label and a reconnect budget", async () => {
    const client = sdk.BorrilClient.connectUds(world.daemon.socket, {
      role: "client",
      label: "gateway",
      maxReconnectAttempts: 50,
      reconnectTimeoutMs: 30_000,
    });
    world.clients.push(client);
    await client.connect();
  });

  test("an agent name with a colon is refused before it reaches the wire", () => {
    assert.throws(
      () =>
        new sdk.Agent({
          name: "shop:pro",
          model: "scripted/m",
          provider: sdk.ProviderSpec.scripted("scripted", ["ok"]),
          socket: world.daemon.socket,
        }),
      sdk.BorrilValueError,
    );
  });
});
