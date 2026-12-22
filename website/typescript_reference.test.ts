import assert from "node:assert/strict";
import {
  globSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { getTableOfContents } from "fumadocs-core/content/toc";
import { buildPages, buildPython, buildTypeScript } from "./sdk_reference";
import { readTypeScript } from "./typescript_reference";

const URL = "/docs/reference/typescript";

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
export class SendError extends Error {
  /** The server's code. */
  readonly code = 1;
}

/** Thrown when the server is busy. */
export class BusyError extends SendError {}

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
   * Sends {data} and a value < 10, unlike {@link Client.close} or \`BusyError\`.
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

  /** Returns the client or its volume, as \`BusyError\` or \`BusyError\` does. */
  either(): Promise<Volume | SendError> {
    return Promise.resolve(Volume.LOW);
  }
}
`;

const INDEX =
  "---\ntitle: Overview\n---\n\n| Page | Names |\n| --- | --- |\n<Exports />\n";

const CLIENT = `---
title: Client
---

Use \`Client\`.

## \`Client\`

### Sending

#### \`send()\`

Write to it often.

### Ending

#### \`Client.close()\`

## \`SendOptions\`

## Errors

### \`SendError\`

## \`Volume\`

## \`NAMES\`
`;

async function build(source: string, client: string): Promise<string[]> {
  const root = mkdtempSync(join(tmpdir(), "borril-reference-"));
  const sources = join(root, "src");
  const pages = join(root, "pages");
  try {
    mkdirSync(sources);
    mkdirSync(pages);
    writeFileSync(join(sources, "client.ts"), source);
    writeFileSync(join(sources, "index.ts"), 'export * from "./client.ts";\n');
    writeFileSync(
      join(pages, "meta.json"),
      JSON.stringify({ pages: ["index", "client"] }),
    );
    writeFileSync(join(pages, "index.mdx"), INDEX);
    writeFileSync(join(pages, "client.mdx"), client);
    const built = buildPages(await readTypeScript(sources), pages, URL);
    return [built["client.mdx"] ?? "", built["index.mdx"] ?? ""];
  } finally {
    rmSync(root, { recursive: true });
  }
}

function headings(page: string): string[] {
  return page.split("\n").filter((line) => /^#+ /.test(line));
}

function includes(page: string, ...expected: string[]): void {
  for (const text of expected) {
    assert.ok(page.includes(text), `${text}\nis not in\n${page}`);
  }
}

test("doc comments and signatures reach the reference", async () => {
  const [page = "", index = ""] = await build(SOURCE, CLIENT);
  const base = `${URL}/client`;
  includes(
    page,
    "new Client(name: string)",
    "| `name` | `string` | Name of the server. |",
    "send(message: unknown, options?: SendOptions): Promise<Receipt>",
    `Sends &#123;data&#125; and a value &lt; 10, unlike [\`Client.close\`](${base}#clientclose)`,
    "| `message` | `unknown` | Text, or a `string \\| object` payload on two lines. |",
    `| \`options?\` | [\`SendOptions\`](${base}#sendoptions) | How to send it. |`,
    "| `options.timeoutMs?` | `number \\| null` | Milliseconds to wait. |",
    "**Returns** The receipt.",
    `- [\`SendError\`](${base}#senderror): The server refused it.`,
    '```ts\nawait client.send({ text: "Hello" });\n```',
    "interface Receipt {\n  /** The message's id. */\n  readonly id: string;\n}",
    "interface SendOptions {\n  timeoutMs?: number | null;\n}",
    `Described with [\`Client.send\`](${base}#send).`,
    '| `LOW` | `"low"` | Barely audible. |',
    'const NAMES: ReadonlySet<string> = new Set(["a", "b"])',
  );
  assert.doesNotMatch(page, /secret|hidden/);
  includes(index, `| [Client](${base}) | [\`Client\`](${base}#client`);
});

test("names and types link to their entries", async () => {
  const [page = ""] = await build(SOURCE, CLIENT);
  const base = `${URL}/client`;
  includes(
    page,
    `Use [\`Client\`](${base}#client).`,
    `or [\`BusyError\`](${base}#busyerror).`,
    `as [\`BusyError\`](${base}#busyerror) or \`BusyError\` does.`,
    `**Returns** [\`Volume\`](${base}#volume) | [\`SendError\`](${base}#senderror)`,
    `Extends [\`SendError\`](${base}#senderror), with its \`code\`.`,
    "Extends `Error`.",
  );
  const lines = SOURCE.split("\n");
  const line = lines.indexOf("export class Client {") + 1;
  includes(page, `/sdk/typescript/src/client.ts#L${line})`);
});

test("a name without a heading goes next to its neighbours", async () => {
  const [page = ""] = await build(SOURCE, CLIENT);
  assert.deepEqual(headings(page), [
    "## `Client`",
    "### Sending",
    "#### `send()`",
    "### Ending",
    "#### `Client.close()`",
    "#### `Client.either()`",
    "## `SendOptions`",
    "## Errors",
    "### `SendError`",
    "### `BusyError`",
    "## `Volume`",
    "## `NAMES`",
  ]);
  const [first = ""] = await build(
    SOURCE,
    CLIENT.replace("#### `send()`\n", ""),
  );
  assert.ok(headings(first).indexOf("#### `Client.send()`") > 2);
});

test("a page without headings gets every name", async () => {
  const [page = ""] = await build(
    SOURCE,
    "---\ntitle: Client\n---\n\nHello.\n",
  );
  assert.deepEqual(headings(page), [
    "## `SendOptions`",
    "## `Volume`",
    "## `NAMES`",
    "## `Client`",
    "### `Client.send()`",
    "### `Client.close()`",
    "### `Client.either()`",
    "## `SendError`",
    "## `BusyError`",
  ]);
  assert.ok(page.startsWith("---\ntitle: Client\n---\n\nHello.\n"));
});

test("a placed heading leaves the anchors of the others alone", async () => {
  const [page = ""] = await build(
    `${SOURCE}\n/** Makes a client. */\nexport function client(): void {}\n`,
    CLIENT,
  );
  assert.ok(headings(page).includes("## `client()` [#client-1]"));
});

test("a deprecation is shown", async () => {
  const [page = ""] = await build(
    SOURCE.replace(
      "/** Closes the client. */",
      "/**\n   * Closes the client.\n   *\n   * @deprecated Use `Client.send`.\n   */",
    ).replace(
      "/** Milliseconds to wait. */",
      "/**\n   * Milliseconds to wait.\n   *\n   * @deprecated No longer used.\n   */",
    ),
    CLIENT,
  );
  includes(
    page,
    '<Callout type="warn" title="Deprecated">',
    "| **Deprecated.** No longer used. Milliseconds to wait. |",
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

test("an unknown tag stops the build", async () => {
  await assert.rejects(
    build(
      SOURCE.replace("@returns The receipt", "@return The receipt"),
      CLIENT,
    ),
    /does not know the tag @return/,
  );
});

test("a public name without a doc comment stops the build", async () => {
  for (const [comment, name] of [
    ["/** Talks to a server. */", "Client"],
    ["/** Closes the client. */", "close"],
    ["/** The server's name. */", "Client.name"],
  ]) {
    await assert.rejects(
      build(SOURCE.replace(comment ?? "", ""), CLIENT),
      new RegExp(`${name} has no doc comment`),
    );
  }
});

test("a member without a heading comes before a type nested in its class", async () => {
  const [page = ""] = await build(
    SOURCE,
    "---\ntitle: Client\n---\n\n## `Client`\n\n### `SendOptions`\n",
  );
  assert.deepEqual(headings(page).slice(0, 5), [
    "## `Client`",
    "### `Client.send()`",
    "### `Client.close()`",
    "### `Client.either()`",
    "### `SendOptions`",
  ]);
});

test("code in a doc comment is kept as it is written", async () => {
  const [page = ""] = await build(
    SOURCE.replace(
      "How to send it.",
      "Such as `` { a: `b` } `` and `{ c,\n   *   d }`.",
    ).replace("Closes the client.", "Closes `{ e,\n   * f }`."),
    CLIENT,
  );
  includes(page, "Such as `` { a: `b` } `` and `{ c, d }`.", "`{ e,\nf }`");
});

test("options picked from another type keep their types", async () => {
  const [page = ""] = await build(
    `${SOURCE}
/** A job. */
export interface Job {
  /** Does the work. */
  run(input: string): number;
}

/** Part of a job. */
export interface JobPart extends Pick<Job, "run"> {}

/**
 * Starts a job.
 *
 * @param part The job.
 */
export function start(part: JobPart): void {}
`,
    CLIENT,
  );
  includes(
    page,
    "| `part.run` | `(input: string) => number` | Does the work. |",
  );
});

test("an option without a description stops the build", async () => {
  await assert.rejects(
    build(
      SOURCE.replace(
        "options: SendOptions = {}",
        "options: SendOptions & { retry?: boolean } = {}",
      ),
      CLIENT,
    ),
    /Client\.send: options\.retry has no description/,
  );
});

test("links to the SDK references point at headings", async () => {
  const pages = {
    python: await buildPython(),
    typescript: await buildTypeScript(),
  };
  const anchors = new Set<string>();
  for (const [language, built] of Object.entries(pages)) {
    for (const [file, content] of Object.entries(built)) {
      const page = `/docs/reference/${language}/${file.replace(".mdx", "")}`;
      for (const { url } of getTableOfContents(content)) {
        anchors.add(page + url);
      }
    }
  }
  const files = [
    ...globSync("content/docs/**/*.mdx", { cwd: import.meta.dirname }),
    ...globSync("../skills/**/*.md", { cwd: import.meta.dirname }),
  ].map((file) => readFileSync(join(import.meta.dirname, file), "utf8"));
  const built = Object.values(pages).flatMap((page) => Object.values(page));
  const links = new Set(
    [...files, ...built].flatMap(
      (content) =>
        content.match(
          /\/docs\/reference\/(?:python|typescript)\/[\w-]+#[\w-]+/g,
        ) ?? [],
    ),
  );
  assert.ok(links.size > 0);
  assert.deepEqual(
    [...links].filter((link) => !anchors.has(link)),
    [],
  );
});

test("every page of the SDK references has resolved content", async () => {
  const typescript = await buildTypeScript();
  const python = await buildPython();
  assert.deepEqual(Object.keys(python), Object.keys(typescript));
  for (const pages of [typescript, python]) {
    for (const [name, page] of Object.entries(pages)) {
      assert.doesNotMatch(page, /<(?:Exports|EventFields) \/>|\]\(ref:/, name);
      const text = page.replace(/```[\s\S]*?```|`[^`\n]*`/g, "");
      assert.doesNotMatch(text, /\{@|\bundefined\b/, name);
    }
  }
  includes(typescript["client.mdx"] ?? "", "dispatch(\n  instanceId: string,");
  includes(typescript["events.mdx"] ?? "", '| `type` | `"text_delta"` |');
  includes(python["client.mdx"] ?? "", "BorrilClient.tool(");
  for (const { "events.mdx": events = "" } of [typescript, python]) {
    assert.match(events, /### Shared event fields\n\n\S/);
  }
});
