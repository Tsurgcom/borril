import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createConnection, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type TestContext, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import {
  Agent,
  BorrilClient,
  BorrilRpcError,
  BorrilValueError,
  OUT_OF_SCOPE_CODE,
  ProviderSpec,
  tool,
} from "../src/index.ts";
import { s } from "../src/schema.ts";
import { BORRILD_BIN, REPO_ROOT } from "./support/daemon.ts";

const TLS = join(REPO_ROOT, "crates/borrild/tests/fixtures/tls");
const CA = join(TLS, "ca.pem");
const TOKEN = "typescript-tcp-token-0123456789abcdef0123456789";
const UNAUTHORIZED_CODE = -32004;
const needsDaemon = existsSync(BORRILD_BIN) ? false : "build borrild: cargo build --bin borrild";

async function freePort(): Promise<number> {
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  server.close();
  await once(server, "close");
  if (address === null || typeof address === "string") throw new Error("no port");
  return address.port;
}

async function listening(port: number): Promise<boolean> {
  return await new Promise((resolve) => {
    const socket = createConnection({ host: "127.0.0.1", port });
    socket.once("connect", () => {
      socket.destroy();
      resolve(true);
    });
    socket.once("error", () => resolve(false));
  });
}

interface TcpDaemon {
  address: string;
  port: number;
  stop(): Promise<void>;
  start(): Promise<void>;
}

async function tcpDaemon(t: TestContext, tls = true): Promise<TcpDaemon> {
  const dir = mkdtempSync(join(tmpdir(), "borril-ts-tcp-"));
  t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 5 }));
  const token = join(dir, "token");
  writeFileSync(token, `${TOKEN}\n`);
  const port = await freePort();
  const args = [
    "--socket",
    join(dir, "d.sock"),
    "--db",
    join(dir, "d.db"),
    "--auth-token-file",
    token,
    "--listen",
    `127.0.0.1:${port}`,
    ...(tls
      ? ["--tls-cert", join(TLS, "server.pem"), "--tls-key", join(TLS, "server.key")]
      : ["--listen-plaintext"]),
  ];
  let child: ReturnType<typeof spawn> | null = null;
  const stop = async () => {
    if (child !== null && child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill("SIGTERM");
      await exited;
    }
    child = null;
  };
  const start = async () => {
    child = spawn(BORRILD_BIN, args, { stdio: "ignore" });
    for (let waited = 0; waited < 10_000; waited += 25) {
      if (await listening(port)) return;
      await sleep(25);
    }
    throw new Error("borrild did not listen on TCP");
  };
  t.after(stop);
  await start();
  return { address: `${tls ? "tls" : "tcp"}://localhost:${port}`, port, stop, start };
}

const ran: string[] = [];
const orderStatus = tool({
  name: "order_status",
  description: "Looks up an order.",
  params: { order: s.string() },
  run: ({ order }) => {
    ran.push(order);
    return { order, status: "shipped" };
  },
});

test("a host runs tools over TLS and a scoped worker drives it", {
  skip: needsDaemon,
}, async (t) => {
  ran.length = 0;
  const daemon = await tcpDaemon(t);
  const agent = await new Agent({
    name: "support",
    model: "scripted/m",
    provider: ProviderSpec.scripted("scripted", [
      [["order_status", { order: "A-1" }]],
      "A-1 has shipped.",
      [["order_status", { order: "B-2" }]],
      "B-2 has shipped.",
    ]),
    tools: [orderStatus],
    address: daemon.address,
    authToken: TOKEN,
    tlsCaFile: CA,
  }).start();
  t.after(() => agent.close());
  assert.equal((await agent.run("Where is A-1?", { session: "u-alice" })).text, "A-1 has shipped.");

  const worker = BorrilClient.connectTcp(daemon.address, {
    authToken: TOKEN,
    tlsCaFile: CA,
    role: "client",
    scope: { keyPrefix: "u-" },
  });
  await worker.connect();
  t.after(() => worker.close());
  let text = "";
  for await (const event of worker.dispatchStream("support:u-bob", "chat", "Where is B-2?")) {
    if (event.textDelta) text += event.textDelta;
  }
  assert.equal(text, "B-2 has shipped.");
  await assert.rejects(
    worker.inspect("support:admin"),
    (error) => error instanceof BorrilRpcError && error.code === OUT_OF_SCOPE_CODE,
  );
  assert.deepEqual(ran, ["A-1", "B-2"]);
});

test("a wrong token or an untrusted certificate is refused", { skip: needsDaemon }, async (t) => {
  const daemon = await tcpDaemon(t);
  const wrong = BorrilClient.connectTcp(daemon.address, {
    authToken: `${TOKEN}x`,
    tlsCaFile: CA,
    autoReconnect: false,
  });
  await assert.rejects(wrong.connect(), (error) => {
    assert.ok(error instanceof BorrilRpcError);
    assert.equal(error.code, UNAUTHORIZED_CODE);
    assert.ok(!error.message.includes(TOKEN));
    return true;
  });
  await wrong.close();
  const untrusted = BorrilClient.connectTcp(daemon.address, {
    authToken: TOKEN,
    autoReconnect: false,
  });
  await assert.rejects(untrusted.connect(), /cannot connect to borrild at localhost/);
  await untrusted.close();
  const renamed = BorrilClient.connectTcp(daemon.address, {
    authToken: TOKEN,
    tlsCaFile: CA,
    tlsServerName: "borrild.example",
    autoReconnect: false,
  });
  await assert.rejects(renamed.connect(), /cannot connect to borrild at localhost/);
  await renamed.close();
});

test("a server that never answers the TLS handshake fails the connect", async (t) => {
  let closed = 0;
  const silent = createServer((socket) => {
    socket.on("error", () => {});
    socket.on("close", () => {
      closed += 1;
    });
    socket.resume();
  }).listen(0, "127.0.0.1");
  t.after(() => silent.close());
  await once(silent, "listening");
  const address = silent.address();
  assert.ok(address !== null && typeof address === "object");
  const client = BorrilClient.connectTcp(`127.0.0.1:${address.port}`, {
    authToken: TOKEN,
    rpcTimeoutMs: 200,
  });
  t.after(() => client.close());
  await assert.rejects(client.connect(), {
    name: "BorrilTimeoutError",
    message: `cannot connect to borrild at 127.0.0.1:${address.port}: no answer within 0.2 seconds`,
  });
  while (closed === 0) await sleep(5);
});

test("the token comes from the environment and a reconnect sends it again", {
  skip: needsDaemon,
}, async (t) => {
  const daemon = await tcpDaemon(t);
  process.env.BORRIL_AUTH_TOKEN = TOKEN;
  t.after(() => {
    delete process.env.BORRIL_AUTH_TOKEN;
  });
  const client = BorrilClient.connectTcp(`localhost:${daemon.port}`, {
    tlsCaFile: CA,
    role: "client",
    reconnectTimeoutMs: 10_000,
  });
  await client.connect();
  t.after(() => client.close());
  assert.equal((await client.daemonStats()).status, "ok");
  await daemon.stop();
  await daemon.start();
  assert.equal((await client.daemonStats()).status, "ok");
});

test("plaintext works on loopback with the token", { skip: needsDaemon }, async (t) => {
  const daemon = await tcpDaemon(t, false);
  const agent = await new Agent({
    name: "support",
    model: "scripted/m",
    provider: ProviderSpec.scripted("scripted", ["Hello."]),
    address: daemon.address,
    authToken: TOKEN,
  }).start();
  t.after(() => agent.close());
  assert.equal((await agent.run("Hi", { session: "u-carol" })).text, "Hello.");
});

test("addresses need a port and plaintext stays on loopback", () => {
  assert.throws(() => BorrilClient.connectTcp("tcp://borrild:7443"), BorrilValueError);
  for (const bad of ["borrild", "borrild:", "http://borrild:7443", "borrild:99999"]) {
    assert.throws(() => BorrilClient.connectTcp(bad), BorrilValueError, bad);
  }
  BorrilClient.connectTcp("tcp://[::1]:7443");
  BorrilClient.connectTcp("borrild:7443");
  assert.throws(
    () => new Agent({ name: "a", model: "m/m", socket: "/tmp/x.sock", address: "borrild:7443" }),
    BorrilValueError,
  );
  assert.throws(() => new Agent({ name: "a", model: "m/m", authToken: TOKEN }), BorrilValueError);
});
