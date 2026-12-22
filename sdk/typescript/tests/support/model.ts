import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import type { TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { ProviderSpec } from "../../src/index.ts";

export const MOCK_MODEL = "anthropic_mock/claude-sonnet-4-5";

export type ModelResponse = string | { status: number; body: string };

export interface Block {
  type: string;
  text?: string;
  id?: string;
  name?: string;
  tool_use_id?: string;
  content?: unknown;
  cache_control?: unknown;
}

export interface ModelBody {
  model: string;
  system: { text: string; cache_control?: unknown }[];
  tools?: {
    name: string;
    description?: string;
    input_schema?: { required?: string[]; properties?: Record<string, unknown> };
    cache_control?: unknown;
  }[];
  messages: { role: string; content: string | Block[] }[];
  [key: string]: unknown;
}

export interface ModelServer {
  readonly url: string;
  readonly bodies: ModelBody[];
  readonly paths: string[];
  readonly provider: ProviderSpec;
}

export function sse(...events: object[]): string {
  return events
    .map((event) => {
      const name = "type" in event ? `event: ${event.type}\n` : "";
      return `${name}data: ${JSON.stringify(event)}\n\n`;
    })
    .join("");
}

export function openaiChat(...chunks: object[]): string {
  return `${sse(...chunks)}data: [DONE]\n\n`;
}

export function message(
  usage: object,
  blocks: readonly { block: object; deltas: readonly object[] }[],
  stop: string,
  outputTokens: number,
): string {
  return sse(
    { type: "message_start", message: { usage } },
    ...blocks.flatMap(({ block, deltas }, index) => [
      { type: "content_block_start", index, content_block: block },
      ...deltas.map((delta) => ({ type: "content_block_delta", index, delta })),
      { type: "content_block_stop", index },
    ]),
    { type: "message_delta", delta: { stop_reason: stop }, usage: { output_tokens: outputTokens } },
    { type: "message_stop" },
  );
}

export function textReply(text: string, usage: object = { input_tokens: 40 }, output = 6): string {
  return message(
    usage,
    [{ block: { type: "text", text: "" }, deltas: [{ type: "text_delta", text }] }],
    "end_turn",
    output,
  );
}

export function toolUses(
  calls: readonly (readonly [id: string, name: string, args: object])[],
  usage: object = { input_tokens: 40 },
  output = 9,
): string {
  return message(
    usage,
    calls.map(([id, name, args]) => ({
      block: { type: "tool_use", id, name, input: {} },
      deltas: [{ type: "input_json_delta", partial_json: JSON.stringify(args) }],
    })),
    "tool_use",
    output,
  );
}

export function toolUse(id: string, name: string, args: object): string {
  return toolUses([[id, name, args]]);
}

export function streamedToolUse(id: string, name: string, chunks: readonly string[]): string {
  return message(
    { input_tokens: 20 },
    [
      {
        block: { type: "tool_use", id, name, input: {} },
        deltas: chunks.map((chunk) => ({ type: "input_json_delta", partial_json: chunk })),
      },
    ],
    "tool_use",
    5,
  );
}

export async function modelServer(
  t: TestContext,
  responses: readonly ModelResponse[],
  options: { delayMs?: number } = {},
): Promise<ModelServer> {
  const queue = [...responses];
  const bodies: ModelBody[] = [];
  const paths: string[] = [];
  const server = createServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk);
    paths.push(request.url ?? "/");
    const sent = Buffer.concat(chunks).toString("utf8");
    if (sent !== "") bodies.push(JSON.parse(sent) as ModelBody);
    const next = queue.shift() ?? "";
    if (options.delayMs !== undefined) await sleep(options.delayMs);
    const [status, type, body] =
      typeof next === "string"
        ? [200, "text/event-stream", next]
        : [next.status, "application/json", next.body];
    response.writeHead(status, {
      "content-type": type,
      "content-length": Buffer.byteLength(body),
      connection: "close",
    });
    response.end(body);
  });
  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const { port } = server.address() as AddressInfo;
  const url = `http://127.0.0.1:${port}`;
  return { url, bodies, paths, provider: anthropicProvider("anthropic_mock", url) };
}

export function anthropicProvider(id: string, baseUrl: string): ProviderSpec {
  return new ProviderSpec({ id, kind: "anthropic", baseUrl, apiKey: "sk-mock" });
}

export function toolResults(body: ModelBody | undefined): Map<string, unknown> {
  const results = new Map<string, unknown>();
  for (const { content } of body?.messages ?? []) {
    if (typeof content === "string") continue;
    for (const block of content) {
      if (block.type === "tool_result") results.set(block.tool_use_id ?? "", block.content);
    }
  }
  return results;
}

export function userTexts(body: ModelBody | undefined): string[] {
  return (body?.messages ?? [])
    .filter(({ role }) => role === "user")
    .map(({ content }) =>
      typeof content === "string" ? content : content.map((block) => block.text ?? "").join(""),
    );
}

export function systemText(body: ModelBody | undefined): string {
  return (body?.system ?? []).map(({ text }) => text).join("\n");
}

export function toolNames(body: ModelBody | undefined): string[] {
  return (body?.tools ?? []).map(({ name }) => name);
}
