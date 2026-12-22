import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { buildReference, type ReferencePaths } from "./typescript_reference";

const SOURCE = `
/** Options of \`Client.send\`. */
export interface SendOptions {
  /** Milliseconds to wait. */
  timeoutMs?: number | null;
}

/** What the server answered. */
interface Receipt {
  /** The message's id. */
  readonly id: string;
}

/** Thrown when sending fails. */
export class SendError extends Error {}

/** How loud a message is. */
export const Volume = {
  /** Barely audible. */
  LOW: "low",
} as const;
/** How loud a message is. */
export type Volume = (typeof Volume)[keyof typeof Volume];

/** The names a client answers to. */
export const NAMES: ReadonlySet<string> = new Set(["a", "b"]);

/** Talks to a server. */
export class Client {
  /** The server's name. */
  readonly name: string;

  /**
   * Creates a client.
   *
   * @param name Name of the server.
   */
  constructor(name: string) {
    this.name = name;
  }

  /** @internal */
  secret(): void {}

  private hidden(): void {}

  /**
   * Sends {data} and a value < 10, unlike {@link Client.close}.
   *
   * @param message Text, or a \`string | object\` payload
   *   on two lines.
   * @param options How to send it.
   * @returns The receipt.
   * @throws {SendError} The server refused it.
   *
   * @example
   * \`\`\`ts
   * await client.send({ text: "Hello" });
   * \`\`\`
   */
  async send(message: unknown, options: SendOptions = {}): Promise<Receipt> {
    return { id: String(message) + String(options.timeoutMs) };
  }

  /** Closes the client. */
  close(): void {
    this.hidden();
  }
}
`;

const INDEX =
  "---\ntitle: Overview\n---\n\n| Page | Names |\n| --- | --- |\n<TypeScriptExports />\n";

const CLIENT = `---
title: Client
---

## \`Client\`

### Sending

#### \`send()\`

#### \`Client.close()\`

## \`SendOptions\`

## \`SendError\`

## \`Volume\`

## \`NAMES\`
`;

async function build(source: string, client: string): Promise<string[]> {
  const root = mkdtempSync(join(tmpdir(), "borril-reference-"));
  const paths: ReferencePaths = {
    source: join(root, "src"),
    pages: join(root, "pages"),
  };
  try {
    mkdirSync(paths.source);
    mkdirSync(paths.pages);
    writeFileSync(join(paths.source, "client.ts"), source);
    writeFileSync(
      join(paths.source, "index.ts"),
      'export { Client, NAMES, SendError, type SendOptions, Volume } from "./client.ts";\n',
    );
    writeFileSync(join(paths.pages, "index.mdx"), INDEX);
    writeFileSync(join(paths.pages, "client.mdx"), client);
    const pages = await buildReference(paths);
    return [pages["client.mdx"] ?? "", pages["index.mdx"] ?? ""];
  } finally {
    rmSync(root, { recursive: true });
  }
}

test("doc comments and signatures reach the reference", async () => {
  const [page = "", index = ""] = await build(SOURCE, CLIENT);
  const base = "/docs/reference/typescript/client";
  for (const expected of [
    "new Client(name: string)",
    "| `name` | `string` | Name of the server. |",
    "send(message: unknown, options?: SendOptions): Promise<Receipt>",
    `Sends &#123;data&#125; and a value &lt; 10, unlike [\`Client.close\`](${base}#clientclose).`,
    "| `message` | `unknown` | Text, or a `string \\| object` payload on two lines. |",
    `| \`options?\` | [\`SendOptions\`](${base}#sendoptions) | How to send it. |`,
    "| `options.timeoutMs?` | `number \\| null` | Milliseconds to wait. |",
    "**Returns** The receipt.",
    `- [\`SendError\`](${base}#senderror): The server refused it.`,
    '```ts\nawait client.send({ text: "Hello" });\n```',
    "interface Receipt {\n  /** The message's id. */\n  readonly id: string;\n}",
    "interface SendOptions {\n  timeoutMs?: number | null;\n}",
    '| `LOW` | `"low"` | Barely audible. |',
    'const NAMES: ReadonlySet<string> = new Set(["a", "b"])',
  ]) {
    assert.ok(page.includes(expected), `${expected}\nis not in\n${page}`);
  }
  assert.doesNotMatch(page, /secret|hidden/);
  assert.ok(
    index.includes(`| [Client](${base}) | [\`Client\`](${base}#client`),
  );
});

test("a public method without a heading stops the build", async () => {
  await assert.rejects(
    build(SOURCE, CLIENT.replace("#### `send()`", "")),
    /Add headings for Client\.send/,
  );
});

test("an export without a heading stops the build", async () => {
  await assert.rejects(
    build(SOURCE, CLIENT.replace("## `Volume`", "")),
    /Add headings for Volume/,
  );
});

test("a heading that names nothing stops the build", async () => {
  await assert.rejects(
    build(SOURCE, `${CLIENT}\n## \`Client.secret()\`\n`),
    /client: the heading `Client\.secret\(\)` names no public API/,
  );
  await assert.rejects(
    build(SOURCE, CLIENT.replace("`Client.close()`", "`Client.close`")),
    /write the heading `Client\.close` with \(\)/,
  );
});

test("a second heading for the same name stops the build", async () => {
  await assert.rejects(
    build(SOURCE, `${CLIENT}\n## \`NAMES\`\n`),
    /NAMES already has a heading/,
  );
});

test("a described parameter that was removed stops the build", async () => {
  await assert.rejects(
    build(SOURCE.replace("@param message", "@param stale"), CLIENT),
    /Client\.send: unknown parameter stale/,
  );
});

test("an export without a doc comment stops the build", async () => {
  await assert.rejects(
    build(SOURCE.replace("/** Talks to a server. */", ""), CLIENT),
    /Client has no doc comment/,
  );
});

test("every page of the SDK reference has resolved content", async () => {
  const pages = await buildReference();
  for (const [name, page] of Object.entries(pages)) {
    assert.doesNotMatch(page, /<(?:TypeScriptExports|EventFields) \/>/, name);
    const text = page.replace(/```[\s\S]*?```|`[^`\n]*`/g, "");
    assert.doesNotMatch(text, /\{@|\bundefined\b/, name);
  }
  const { "client.mdx": client = "", "events.mdx": events = "" } = pages;
  assert.ok(client.includes("dispatch(\n  instanceId: string,"));
  assert.ok(events.includes('| `type` | `"text_delta"` |'));
  assert.match(events, /### Shared event fields\n\n\| Property/);
});
