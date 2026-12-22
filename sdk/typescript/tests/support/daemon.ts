import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import type { TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import {
  Agent,
  type AgentOptions,
  BorrilClient,
  BorrilSuspendedError,
  ProviderSpec,
} from "../../src/index.ts";
import { MOCK_MODEL, type ModelResponse, type ModelServer, modelServer } from "./model.ts";

export const REPO_ROOT = fileURLToPath(new URL("../../../../", import.meta.url));
export const BORRILD_BIN = join(REPO_ROOT, "target/debug/borrild");
export const SCRIPTED_MODEL = "sp/mock-1";

export function tempDir(t: TestContext): string {
  const dir = mkdtempSync(join(tmpdir(), "borril-ts-parity-"));
  t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 5 }));
  return dir;
}

export interface Daemon {
  readonly socket: string;
  readonly pid: number;
  stop(): Promise<number | null>;
}

export async function spawnBorrild(
  t: TestContext,
  options: { socket?: string; db?: string; args?: readonly string[] } = {},
): Promise<Daemon> {
  const socket = options.socket ?? join(tempDir(t), "d.sock");
  const child = spawn(
    BORRILD_BIN,
    ["--socket", socket, "--db", options.db ?? ":memory:", ...(options.args ?? [])],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => {
    stderr += chunk.toString("utf8");
  });
  const exited = once(child, "exit").then(([code]) => code as number | null);
  const stop = async (): Promise<number | null> => {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGTERM");
    return await within(exited, 5_000);
  };
  t.after(async () => {
    try {
      await stop();
    } catch {
      child.kill("SIGKILL");
      await exited;
    }
  });
  for (let waited = 0; waited < 10_000; waited += 25) {
    if (existsSync(socket)) return { socket, pid: child.pid ?? 0, stop };
    if (child.exitCode !== null) break;
    await sleep(25);
  }
  throw new Error(`borrild failed to create socket ${socket}: ${stderr}`);
}

export async function startAgent<Output = unknown>(
  t: TestContext,
  options: Partial<AgentOptions<Output>>,
): Promise<Agent<Output>> {
  const shared = options.socket !== undefined || options.client !== undefined;
  const agent = new Agent<Output>({
    model: MOCK_MODEL,
    borrildBin: shared ? null : BORRILD_BIN,
    ...options,
  });
  t.after(() => agent.close());
  return await agent.start();
}

export async function mockedAgent<Output = unknown>(
  t: TestContext,
  responses: readonly ModelResponse[],
  options: Partial<AgentOptions<Output>> = {},
): Promise<{ agent: Agent<Output>; server: ModelServer }> {
  const server = await modelServer(t, responses);
  const agent = await startAgent<Output>(t, { provider: server.provider, ...options });
  return { agent, server };
}

export async function scriptedAgent<Output = unknown>(
  t: TestContext,
  replies: Parameters<typeof ProviderSpec.scripted>[1],
  options: Partial<AgentOptions<Output>> = {},
): Promise<Agent<Output>> {
  return await startAgent<Output>(t, {
    model: SCRIPTED_MODEL,
    provider: ProviderSpec.scripted("sp", replies),
    ...options,
  });
}

export function localClient(
  t: TestContext,
  options: Parameters<typeof BorrilClient.local>[1] = {},
): BorrilClient {
  return tracked(t, BorrilClient.local(":memory:", { borrildBin: BORRILD_BIN, ...options }));
}

export function tracked(t: TestContext, client: BorrilClient): BorrilClient {
  t.after(() => client.close());
  return client;
}

export async function caught<E extends Error>(
  kind: abstract new (...args: never[]) => E,
  work: Promise<unknown>,
): Promise<E> {
  const error = await work.then(
    () => null,
    (reason: unknown) => reason,
  );
  assert.ok(error instanceof kind, `expected ${kind.name}, got ${error}`);
  return error;
}

export function suspension(work: Promise<unknown>): Promise<BorrilSuspendedError> {
  return caught(BorrilSuspendedError, work);
}

export async function collect<T>(stream: AsyncIterable<T>): Promise<T[]> {
  const items: T[] = [];
  for await (const item of stream) items.push(item);
  return items;
}

export async function within<T>(work: Promise<T>, ms: number): Promise<T> {
  const timer = new AbortController();
  try {
    return await Promise.race([
      work,
      sleep(ms, undefined, { signal: timer.signal }).then(() => {
        throw new Error(`took over ${ms} ms`);
      }),
    ]);
  } finally {
    timer.abort();
  }
}

export async function eventually<T>(
  find: () => T | undefined | Promise<T | undefined>,
  ms = 10_000,
): Promise<T> {
  const deadline = performance.now() + ms;
  while (performance.now() < deadline) {
    const found = await find();
    if (found !== undefined) return found;
    await sleep(25);
  }
  throw new Error(`nothing after ${ms} ms`);
}

export function output(): { out: PassThrough; text: () => string } {
  const out = new PassThrough();
  let written = "";
  out.on("data", (chunk: Buffer) => {
    written += chunk.toString("utf8");
  });
  return { out, text: () => written };
}

export function bwrapWorks(): boolean {
  return (
    spawnSync("bwrap", ["--unshare-all", "--ro-bind", "/", "/", "true"], { stdio: "ignore" })
      .status === 0
  );
}
