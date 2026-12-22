import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { TestContext } from "node:test";
import { fileURLToPath } from "node:url";

export const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
export const BORRILD_BIN = join(REPO_ROOT, "target/debug/borrild");
export const CLI_BIN = join(REPO_ROOT, "target/debug/borril");

export type Reply = string | { status: number; body: object };

export interface ModelRequest {
  model: string;
  messages: unknown[];
}

function sse(events: object[]): string {
  return events
    .map(
      (event) => `event: ${"type" in event ? event.type : ""}\ndata: ${JSON.stringify(event)}\n\n`,
    )
    .join("");
}

function reply(input: number, output: number, stop: string, block: object, delta: object): string {
  return sse([
    { type: "message_start", message: { usage: { input_tokens: input } } },
    { type: "content_block_start", index: 0, content_block: block },
    { type: "content_block_delta", index: 0, delta },
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta: { stop_reason: stop }, usage: { output_tokens: output } },
    { type: "message_stop" },
  ]);
}

export function textReply(text: string): string {
  return reply(70, 6, "end_turn", { type: "text", text: "" }, { type: "text_delta", text });
}

export function toolUse(id: string, name: string, args: object): string {
  return reply(
    40,
    9,
    "tool_use",
    { type: "tool_use", id, name, input: {} },
    { type: "input_json_delta", partial_json: JSON.stringify(args) },
  );
}

export async function mockModel(t: TestContext, replies: Reply[]) {
  const bodies: ModelRequest[] = [];
  const server = createServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk);
    bodies.push(JSON.parse(Buffer.concat(chunks).toString("utf8")));
    const next = replies.shift() ?? "";
    if (typeof next === "string") {
      response.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
      response.end(next);
    } else {
      response.writeHead(next.status, { "content-type": "application/json", connection: "close" });
      response.end(JSON.stringify(next.body));
    }
  });
  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const { port } = server.address() as AddressInfo;
  return { url: `http://127.0.0.1:${port}`, bodies };
}

export function tempDir(t: TestContext): string {
  const dir = mkdtempSync(join(tmpdir(), "borril-ts-cli-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

export function project(t: TestContext): string {
  const dir = tempDir(t);
  const sdk = join(dir, "node_modules/borril");
  mkdirSync(sdk, { recursive: true });
  symlinkSync(join(REPO_ROOT, "sdk/typescript/src"), join(sdk, "src"));
  writeFileSync(
    join(sdk, "package.json"),
    JSON.stringify({
      name: "borril",
      type: "module",
      exports: { ".": "./src/index.ts", "./clihost": "./src/clihost.ts" },
    }),
  );
  return dir;
}

export function cliEnv(home: string, extra: Record<string, string> = {}): NodeJS.ProcessEnv {
  const inherited = Object.entries(process.env).filter(
    ([name]) => !name.endsWith("_API_KEY") && !/^(BORRIL|NODE_|FORCE_COLOR)/.test(name),
  );
  return {
    ...Object.fromEntries(inherited),
    USER: "ada",
    TERM: "xterm",
    NO_COLOR: "1",
    XDG_RUNTIME_DIR: home,
    XDG_CONFIG_HOME: join(home, "config"),
    XDG_DATA_HOME: join(home, "data"),
    BORRIL_CREDENTIAL_STORE: "file",
    BORRIL_NODE: process.execPath,
    BORRILD_BIN,
    BORRIL_CLI_BIN: CLI_BIN,
    ...extra,
  };
}
