import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { once } from "node:events";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import {
  Agent,
  BorrilClient,
  BorrilRpcError,
  BorrilValueError,
  ProviderSpec,
  tool,
} from "../src/index.ts";
import { s } from "../src/schema.ts";
import { BORRILD_BIN, caught, eventually, spawnBorrild, tempDir } from "./support/daemon.ts";

const needsDaemon = existsSync(BORRILD_BIN) ? false : "build borrild: cargo build --bin borrild";
const SDK = pathToFileURL(join(import.meta.dirname, "../src/index.ts")).href;
const SCHEMA = pathToFileURL(join(import.meta.dirname, "../src/schema.ts")).href;

const WORKER = `
import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { Agent, ProviderSpec, tool } from ${JSON.stringify(SDK)};
import { s } from ${JSON.stringify(SCHEMA)};

const [socket, logs, script] = process.argv.slice(2);
const work = tool({
  name: "work",
  description: "Does a unit of work.",
  params: { phase: s.string(), wait_for: s.integer() },
  run: async ({ phase, wait_for }) => {
    const log = join(logs, phase + ".log");
    appendFileSync(log, process.pid + "\\n");
    for (let i = 0; i < 1500; i++) {
      if (readFileSync(log, "utf8").split("\\n").filter(Boolean).length >= wait_for) break;
      await sleep(20);
    }
    return "worked";
  },
});
const agent = await new Agent({
  name: "shop",
  model: "scripted/m",
  provider: ProviderSpec.scripted("scripted", JSON.parse(script)),
  tools: [work],
  socket,
  pool: "web",
}).start();
writeFileSync(join(logs, "ready-" + process.pid), "");
setInterval(() => {}, 1 << 30);
void agent;
`;

function calls(phase: string, n: number, waitFor: number): unknown[] {
  return Array.from({ length: n }, () => [["work", { phase, wait_for: waitFor }]]);
}

const SCRIPT: unknown[] = [
  ...calls("spread", 8, 8),
  ...Array(8).fill("done"),
  ...calls("kill", 4, 5),
  ...Array(4).fill("done"),
  ...Array.from({ length: 3 }, () => [...calls("after", 1, 0), "done"]).flat(),
];

function pids(logs: string, phase: string): number[] {
  const log = join(logs, `${phase}.log`);
  if (!existsSync(log)) return [];
  return readFileSync(log, "utf8").split("\n").filter(Boolean).map(Number);
}

function counts(values: number[]): Map<number, number> {
  const out = new Map<number, number>();
  for (const v of values) out.set(v, (out.get(v) ?? 0) + 1);
  return out;
}

test("four workers share calls and a killed one fails only its own", {
  skip: needsDaemon,
  timeout: 120_000,
}, async (t) => {
  const daemon = await spawnBorrild(t);
  const logs = tempDir(t);
  const workerFile = join(logs, "worker.mts");
  writeFileSync(workerFile, WORKER);
  const workers: ChildProcess[] = [];
  t.after(async () => {
    for (const w of workers) {
      if (w.exitCode === null && w.signalCode === null) {
        const exited = once(w, "exit");
        w.kill("SIGKILL");
        await exited;
      }
    }
  });
  for (let i = 0; i < 4; i++) {
    const w = spawn(process.execPath, [workerFile, daemon.socket, logs, JSON.stringify(SCRIPT)], {
      stdio: ["ignore", "ignore", "inherit"],
    });
    workers.push(w);
    await eventually(() => (existsSync(join(logs, `ready-${w.pid}`)) ? true : undefined), 30_000);
  }

  const client = BorrilClient.connectUds(daemon.socket, { role: "client" });
  await client.connect();
  t.after(() => client.close());
  const run = async (session: string): Promise<string> => {
    let text = "";
    for await (const event of client.dispatchStream(`shop:${session}`, "chat", "go")) {
      if (event.textDelta) text += event.textDelta;
    }
    return text;
  };

  const spread = await Promise.all(Array.from({ length: 8 }, (_, i) => run(`s${i}`)));
  assert.deepEqual(spread, Array(8).fill("done"));
  const perWorker = counts(pids(logs, "spread"));
  assert.deepEqual([...perWorker.keys()].sort(), workers.map((w) => w.pid).sort());
  for (const [pid, n] of perWorker) {
    assert.ok(Math.abs(n - 2) * 4 <= 2, `${pid}: ${[...perWorker]}`);
  }

  const killed = Promise.all(Array.from({ length: 4 }, (_, i) => run(`k${i}`)));
  await eventually(() => (pids(logs, "kill").length >= 4 ? true : undefined), 30_000);
  const [victim] = pids(logs, "kill");
  assert.ok(victim !== undefined);
  process.kill(victim, "SIGKILL");
  appendFileSync(join(logs, "kill.log"), "0\n");
  assert.deepEqual(await killed, Array(4).fill("done"));

  for (let i = 0; i < 3; i++) assert.equal(await run(`a${i}`), "done");
  const after = pids(logs, "after");
  assert.equal(after.length, 3);
  assert.ok(!after.includes(victim), "new calls go to the survivors");

  const histories = await Promise.all(
    Array.from({ length: 4 }, (_, i) => client.instanceHistory(`shop:k${i}`)),
  );
  const disconnected = histories.filter((h) =>
    JSON.stringify(h).includes("host peer disconnected"),
  );
  assert.equal(disconnected.length, 1);

  const drifted = new Agent({
    name: "shop",
    model: "scripted/m",
    provider: ProviderSpec.scripted("scripted", ["done"]),
    tools: [
      tool({
        name: "refund",
        description: "Refunds an order.",
        params: { order: s.string() },
        run: ({ order }) => order,
      }),
    ],
    socket: daemon.socket,
    pool: "web",
  });
  const refused = await caught(BorrilRpcError, drifted.start());
  assert.equal(refused.code, -32005);
  assert.match(refused.message, /\+refund/);
  assert.match(refused.message, /-work/);
  await drifted.close();

  const lone = BorrilClient.connectUds(daemon.socket, { role: "host", autoReconnect: false });
  const conflict = await caught(BorrilRpcError, lone.connect());
  assert.equal(conflict.code, -32005);
  await lone.close();
});

test("a member takes over only on its first connection", { skip: needsDaemon }, async (t) => {
  const daemon = await spawnBorrild(t);
  const steady = BorrilClient.connectUds(daemon.socket, { pool: "web" });
  const deploy = BorrilClient.connectUds(daemon.socket, { pool: "web", takeover: true });
  t.after(async () => {
    await deploy.close();
    await steady.close();
  });
  await steady.connect();
  await deploy.connect();
  const takeovers = async (): Promise<Map<unknown, unknown>> => {
    const stats = await steady.daemonStats();
    const [pool] = stats.raw.host_pools as { members: Record<string, unknown>[] }[];
    assert.ok(pool !== undefined);
    return new Map(pool.members.map((m) => [m.conn_id, m.takeover]));
  };
  assert.deepEqual(
    await takeovers(),
    new Map([
      [steady.connId, false],
      [deploy.connId, true],
    ]),
  );
  await deploy.connect();
  assert.deepEqual(
    await takeovers(),
    new Map([
      [steady.connId, false],
      [deploy.connId, false],
    ]),
  );
});

test("the pool goes with a daemon the agent connects to", () => {
  assert.throws(
    () => new Agent({ name: "shop", model: "scripted/m", pool: "web" }),
    BorrilValueError,
  );
  assert.throws(
    () => BorrilClient.connectUds("/tmp/x.sock", { role: "client", pool: "web" }),
    BorrilValueError,
  );
  assert.throws(() => BorrilClient.connectUds("/tmp/x.sock", { pool: " " }), BorrilValueError);
  const client = BorrilClient.connectUds("/tmp/x.sock", { pool: "web" });
  assert.equal(client.role, "host");
  assert.equal(client.hostId, "web");
});
