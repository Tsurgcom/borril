import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, writeFileSync } from "node:fs";
import { connect, createServer } from "node:net";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { type TestContext, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { inspect } from "node:util";
import { TurnStream } from "../src/agent.ts";
import { principalStorage } from "../src/connection.ts";
import {
  Agent,
  attach,
  BorrilClient,
  BorrilError,
  BorrilEvent,
  BorrilProtocolError,
  BorrilRpcError,
  ModelPolicy,
  ModelPricing,
  ModelRef,
  Port,
  ProviderSpec,
  ResumeDecision,
  s,
  Template,
  tool,
} from "../src/index.ts";
import {
  BORRILD_BIN,
  caught,
  collect,
  eventually,
  localClient,
  spawnBorrild,
  startAgent,
  tempDir,
  tracked,
} from "./support/daemon.ts";
import { modelServer, textReply } from "./support/model.ts";

type Wire = Record<string, unknown>;

function stub(answer: (method: string, params: Wire) => Wire) {
  const client = new BorrilClient();
  const calls: [string, Wire][] = [];
  client._writer = new PassThrough();
  client._rpc = async (method, params) => {
    calls.push([method, { ...params }]);
    return answer(method, params);
  };
  return { client, calls };
}

function completed(turnId: string): BorrilEvent {
  return new BorrilEvent({
    type: "turn.completed",
    instanceId: "a:u",
    turnId,
    data: { event_seq: 1 },
  });
}

function cancels(calls: readonly [string, Wire][]): Wire[] {
  return calls.filter(([method]) => method === "instance.cancel").map(([, params]) => params);
}

async function reconnecting(t: TestContext, options: { hostId: string }) {
  const { socket } = await spawnBorrild(t);
  const client = tracked(t, BorrilClient.connectUds(socket, options));
  await client.connect();
  return client;
}

test("a client that only watches reconnects by itself", async (t) => {
  const client = await reconnecting(t, { hostId: "watcher" });
  const stop = new AbortController();
  const watching = collect(client.watch("a:u", { signal: stop.signal })).catch(() => undefined);
  await eventually(() => client._watches.get("a:u")?.[0]?.watchId ?? undefined);
  const connection = client.connId;
  client._writer?.destroy();
  await eventually(() => (client.connId === connection ? undefined : true));
  await eventually(() => client._watches.get("a:u")?.[0]?.watchId ?? undefined);
  stop.abort();
  await watching;
});

test("a reconnect does not adopt the principal of the request that caused it", async (t) => {
  const client = await reconnecting(t, { hostId: "acting" });
  const seen: Record<string, (string | undefined)[]> = { handshake: [], reader: [] };
  const handshake = client._handshakeAndSync.bind(client);
  client._handshakeAndSync = (options) => {
    seen.handshake?.push(principalStorage.getStore());
    return handshake(options);
  };
  const receive = client._receive.bind(client);
  client._receive = (message) => {
    seen.reader?.push(principalStorage.getStore());
    receive(message);
  };
  const connection = client.connId;
  client._writer?.destroy();
  await client._waitDisconnected();
  await principalStorage.run("alice", async () => {
    await client.daemonStats();
    assert.equal(principalStorage.getStore(), "alice");
  });
  assert.notEqual(client.connId, connection);
  assert.deepEqual(seen.handshake, [undefined]);
  assert.ok((seen.reader?.length ?? 0) > 0);
  assert.ok(seen.reader?.every((principal) => principal === undefined));
});

test("subscribeStream unsubscribes the subscription a reconnect made", async () => {
  const { client, calls } = stub((method) =>
    method === "instance.subscribe" ? { subscription_id: "sub-old" } : { ok: true },
  );
  const stream = client.subscribeStream("a:u", { untilTerminal: true });
  const pending = stream.next();
  const slot = await eventually(() =>
    client._subscribers.get("a:u")?.find(({ subscriptionId }) => subscriptionId === "sub-old"),
  );
  slot.subscriptionId = "sub-new";
  client._enqueueSubscriberEvent(slot, completed("t1"));
  assert.equal((await pending).value?.type, "turn.completed");
  await stream.return();
  const dropped = calls
    .filter(([method]) => method === "instance.unsubscribe")
    .map(([, params]) => params.subscription_id);
  assert.deepEqual(dropped, ["sub-new"]);
});

test("dispatchStream unsubscribes the subscription a reconnect made", async () => {
  const { client, calls } = stub((method) =>
    method === "instance.dispatch" ? { turn_id: "t1" } : { ok: true },
  );
  const stream = client.dispatchStream("a:u", "chat", { message: "hi" });
  const pending = stream.next();
  const slot = await eventually(() =>
    client._subscribers.get("a:u")?.find(({ turnId }) => turnId === "t1"),
  );
  slot.subscriptionId = "sub-resubscribed";
  client._enqueueSubscriberEvent(slot, completed("t1"));
  assert.equal((await pending).value?.type, "turn.completed");
  await stream.return();
  assert.ok(
    calls.some(
      ([method, params]) =>
        method === "instance.unsubscribe" && params.subscription_id === "sub-resubscribed",
    ),
  );
});

for (const waiting of [true, false]) {
  const when = waiting ? "while it waits for an event" : "right after its start";
  test(`closing a stream ${when} cancels its own turn only`, async () => {
    const { client, calls } = stub((method) =>
      method === "instance.dispatch" ? { turn_id: "t-queued" } : { cancelled: true },
    );
    const stream = new TurnStream(client, "a:u", { portId: "chat", payload: { message: "hi" } });
    if (waiting) {
      stream.next().catch(() => undefined);
      await sleep(50);
    } else {
      await stream.start();
    }
    await stream.close();
    assert.deepEqual(cancels(calls), [{ instance_id: "a:u", scope: "tree", turn_id: "t-queued" }]);
  });
}

test("a price the daemon rejects is not kept for a reconnect", async () => {
  const { client } = stub(() => {
    throw new BorrilRpcError(-32602, "invalid");
  });
  const pricing = new ModelPricing({
    inputPerMtokUsd: 1,
    cachedReadPerMtokUsd: 0.1,
    cacheWritePerMtokUsd: 1.25,
    outputPerMtokUsd: 5,
  });
  await assert.rejects(client.registerPricing("m", pricing), BorrilRpcError);
  assert.equal(client._pricing.has("m"), false);
});

test("an old daemon refuses new features before anything is sent", async () => {
  const { client, calls } = stub(() => ({ ok: true }));
  client.negotiatedProtocolVersion = "0.16";
  const grant = await caught(
    BorrilProtocolError,
    client.resume("a:b", "int_1", ResumeDecision.approveForSession()),
  );
  assert.equal(grant.required, "0.17");
  for (const call of [
    client.clientTokenIssue("a", "b"),
    client.clientTokenList("a", "b"),
    client.clientTokenRevoke("a", "b"),
  ]) {
    assert.equal((await caught(BorrilProtocolError, call)).required, "0.19");
  }
  await assert.rejects(
    client.upsertTemplate({
      id: "a",
      model: "scripted/large",
      utilityModel: "scripted/small",
    }),
    BorrilProtocolError,
  );
  assert.deepEqual(calls, []);
});

test("an older daemon gets the compaction size as its window", async () => {
  const { client, calls } = stub(() => ({ ok: true }));
  for (const version of ["0.17", "0.18"]) {
    client.negotiatedProtocolVersion = version;
    await client.upsertTemplate({
      id: "a",
      model: "scripted/large",
      maxContextTokens: 400_000,
      compactAtTokens: 128_000,
    });
    await client.registerTemplate(
      new Template({
        id: "b",
        persona: "",
        modelPolicy: new ModelPolicy({
          primary: new ModelRef({ provider: "scripted", model: "large" }),
        }),
        ports: [],
      }),
    );
  }
  const budgets = calls.map(([, params]) => (params.budget_policy ?? params) as Wire);
  assert.deepEqual(
    budgets.map((budget) => [budget.max_context_tokens, budget.compact_at_tokens ?? null]),
    [
      [128_000, null],
      [128_000, null],
      [400_000, 128_000],
      [400_000, 128_000],
    ],
  );
});

test("a utility model set before connecting is refused by an old daemon's handshake", async () => {
  const client = new BorrilClient({ role: "host" });
  const unconnected = await caught(
    BorrilError,
    client.upsertTemplate({
      id: "a",
      model: "scripted/large",
      utilityModel: "scripted/small",
    }),
  );
  assert.match(unconnected.message, /not connected/);
  assert.ok(client._simpleTemplates.has("a"));
  const sent: string[] = [];
  client._rpc = async (method) => {
    sent.push(method);
    return method === "host.hello" ? { protocol_version: "0.16", conn_id: 1 } : { ok: true };
  };
  const refused = await caught(BorrilProtocolError, client._handshakeAndSync());
  assert.equal(refused.feature, "utilityModel");
  assert.equal(refused.required, "0.17");
  assert.equal(refused.negotiated, "0.16");
  assert.deepEqual(sent, ["host.hello", "registry.register_hooks"]);

  client.negotiatedProtocolVersion = "0.17";
  sent.length = 0;
  const again = await caught(BorrilProtocolError, client._handshakeAndSync({ publish: false }));
  assert.equal(again.feature, "utilityModel");
  assert.deepEqual(sent, ["host.hello", "registry.register_hooks"]);
});

test("clients pass the trusted daemon uid on", async (t) => {
  const client = BorrilClient.connectUds("/run/borril.sock", { trustedDaemonUid: 42 });
  assert.equal(client.trustedDaemonUid, 42);
  const db = join(tempDir(t), "x.db");
  writeFileSync(db, "");
  assert.equal(attach(db).trustedDaemonUid, null);
  const agent = new Agent({
    model: "scripted/x",
    name: "a",
    socket: "/run/borril.sock",
    trustedDaemonUid: 42,
  });
  assert.equal(agent.client.trustedDaemonUid, 42);
});

test("a host back without its hooks drops them and still runs its tools", async (t) => {
  const { socket } = await spawnBorrild(t);
  const ran: string[] = [];
  const host = (withHook: boolean): BorrilClient => {
    const client = tracked(t, BorrilClient.connectUds(socket, { hostId: "returning-app" }));
    const echo = client.tool({
      name: "t",
      description: "t",
      params: { x: s.string() },
      run: ({ x }) => {
        ran.push(x);
        return { ok: x };
      },
    });
    if (withHook) client.hook("before_tool", () => ({ action: "allow" }));
    client.addProvider(ProviderSpec.scripted("sp", [[["t", { x: "1" }]], "done"]));
    client.addTemplate(
      new Template({
        id: "a",
        persona: "p",
        modelPolicy: new ModelPolicy({ primary: new ModelRef({ provider: "sp", model: "m" }) }),
        allowedTools: [echo],
        ports: [new Port({ id: "chat" })],
      }),
    );
    return client;
  };
  const first = host(true);
  await first.connect();
  assert.deepEqual((await first.daemonStats()).activeHooks, ["before_tool"]);
  await collect(first.dispatchStream("a:u1", "chat", "go"));
  assert.deepEqual(ran, ["1"]);
  await first.close();

  const second = host(false);
  await second.connect();
  assert.deepEqual((await second.daemonStats()).activeHooks, []);
  await collect(second.dispatchStream("a:u2", "chat", "go"));
  assert.deepEqual(ran, ["1", "1"]);
});

test("an observer replays one turn of another host over the socket", async (t) => {
  const server = await modelServer(t, [textReply("Hello UDS!")]);
  const { socket } = await spawnBorrild(t);
  const agent = await startAgent(t, {
    instructions: "Be brief.",
    name: "uds_sub_agent",
    socket,
    provider: server.provider,
  });
  const reply = await agent.session("u1").run("Hi");
  assert.equal(reply.text, "Hello UDS!");
  assert.equal(reply.eventSeq, 1);
  const observer = tracked(t, BorrilClient.connectUds(socket, { hostId: "obs-sub" }));
  await observer.connect();
  assert.equal(observer.role, "observer");
  const replayed = await collect(
    observer.subscribeStream("uds_sub_agent:u1", {
      afterSeq: 0,
      turnId: reply.turnId,
      untilTerminal: true,
    }),
  );
  assert.deepEqual(
    replayed.map(({ type, eventSeq }) => [type, eventSeq]),
    [["turn.completed", 1]],
  );
});

test("cancelling a stream before its first event starts no turn", async () => {
  const { client, calls } = stub(() => ({ ok: true }));
  const stream = new TurnStream(client, "a:u", { portId: "chat", payload: { message: "hi" } });
  await stream.cancel();
  assert.deepEqual(await collect(stream), []);
  assert.deepEqual(calls, []);
});

test("simultaneous connects share one daemon", async (t) => {
  const client = localClient(t);
  const [first, second] = await Promise.all([client.connect(), client.connect()]);
  assert.equal(first.connId, second.connId);
  assert.equal(first.daemonBootId, second.daemonBootId);
  assert.equal((await client.daemonStats()).connectedPeers, 1);
});

test("a socket left by a killed daemon does not block a new one", async (t) => {
  const socket = join(tempDir(t), "d.sock");
  const killed = spawn(BORRILD_BIN, ["--socket", socket, "--db", ":memory:"], { stdio: "ignore" });
  t.after(() => killed.kill("SIGKILL"));
  await eventually(() => existsSync(socket) || undefined);
  killed.kill("SIGKILL");
  await once(killed, "exit");
  assert.equal(existsSync(socket), true);
  const client = localClient(t, { socket });
  await client.connect();
  assert.equal((await client.daemonStats()).status, "ok");
});

test("close waits until the daemon lets go of the host", async (t) => {
  const daemon = await spawnBorrild(t);
  const slow = join(tempDir(t), "slow.sock");
  const relay = createServer({ allowHalfOpen: true }, (client) => {
    const upstream = connect({ path: daemon.socket, allowHalfOpen: true });
    client.on("data", (chunk) => upstream.write(chunk));
    client.on("end", () => setTimeout(() => upstream.end(), 300));
    for (const socket of [client, upstream]) socket.on("error", () => undefined);
    upstream.pipe(client);
  });
  relay.listen(slow);
  await once(relay, "listening");
  t.after(() => relay.close());
  for (let round = 0; round < 2; round += 1) {
    const client = BorrilClient.connectUds(slow, { hostId: "app" });
    client.addTool(tool({ name: "t", description: "t", params: {}, run: () => "ok" }));
    try {
      await client.connect();
      assert.equal((await client.daemonStats()).status, "ok");
    } finally {
      await client.close();
    }
  }
});

test("printing a provider hides its credentials", () => {
  const spec = new ProviderSpec({
    id: "p",
    kind: "openai_compat",
    apiKey: "sk-secret",
    extraHeaders: [["Authorization", "Bearer sk-secret"]],
  });
  assert.ok(!inspect(spec, { depth: null }).includes("sk-secret"));
});
