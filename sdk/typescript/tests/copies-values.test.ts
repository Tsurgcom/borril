import assert from "node:assert/strict";
import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import * as eventsA from "../src/events.ts";
import * as limitsA from "../src/limits.ts";
import * as promptsA from "../src/prompts.ts";
import * as sandboxA from "../src/sandbox.ts";
import * as typesA from "../src/types.ts";

const root = mkdtempSync(join(tmpdir(), "borril-copies-values-"));
after(() => rmSync(root, { recursive: true, force: true }));
cpSync(fileURLToPath(new URL("../src", import.meta.url)), join(root, "src"), { recursive: true });
cpSync(fileURLToPath(new URL("../package.json", import.meta.url)), join(root, "package.json"));

const urlB = (module: string): string => pathToFileURL(join(root, "src", module)).href;
const eventsB: typeof eventsA = await import(urlB("events.ts"));
const limitsB: typeof limitsA = await import(urlB("limits.ts"));
const promptsB: typeof promptsA = await import(urlB("prompts.ts"));
const sandboxB: typeof sandboxA = await import(urlB("sandbox.ts"));
const typesB: typeof typesA = await import(urlB("types.ts"));

function samples(copy: {
  events: typeof eventsA;
  limits: typeof limitsA;
  prompts: typeof promptsA;
  sandbox: typeof sandboxA;
  types: typeof typesA;
}) {
  return {
    ToolResult: new copy.events.ToolResult({
      content: "x",
      details: { type: "file", path: "a" },
      attachments: [copy.types.ContentPart.imageBytes(Uint8Array.of(1))],
    }),
    Unlimited: copy.limits.UNLIMITED,
    CustomPrompt: new copy.prompts.CustomPrompt("Be terse."),
    Sandbox: new copy.sandbox.Sandbox({ network: true, cpuSecs: 3, readOnlyPaths: ["/opt"] }),
  };
}

const fromA = samples({
  events: eventsA,
  limits: limitsA,
  prompts: promptsA,
  sandbox: sandboxA,
  types: typesA,
});
const fromB = samples({
  events: eventsB,
  limits: limitsB,
  prompts: promptsB,
  sandbox: sandboxB,
  types: typesB,
});

const CHECKS: Record<keyof typeof fromA, (value: unknown) => boolean> = {
  ToolResult: eventsA.isToolResult,
  Unlimited: limitsA.isUnlimited,
  CustomPrompt: promptsA.isCustomPrompt,
  Sandbox: sandboxA.isSandbox,
};
const NAMES = Object.keys(CHECKS) as (keyof typeof CHECKS)[];

test("each class is recognised from another copy, and only as itself", () => {
  assert.equal(fromB.ToolResult instanceof eventsA.ToolResult, false);
  assert.equal(fromB.Unlimited instanceof limitsA.Unlimited, false);
  for (const name of NAMES) {
    for (const other of NAMES) {
      assert.equal(CHECKS[name](fromA[other]), name === other, `${name} on ${other}`);
      assert.equal(CHECKS[name](fromB[other]), name === other, `${name} on ${other}`);
    }
    for (const value of [null, undefined, "x", 1, {}, []]) {
      assert.equal(CHECKS[name](value), false);
    }
  }
  assert.equal(eventsA.isToolResult({ type: "tool_result", content: "x" }), false);
  assert.equal(eventsA.isToolResult(new eventsB.TextDelta({ text: "x" })), false);
});

test("limits and prompts of another copy go on the wire", () => {
  assert.equal(limitsA.limitToWire("maxSteps", fromB.Unlimited), "unlimited");
  assert.equal(limitsA.usdToWire("maxUsd", fromB.Unlimited), "unlimited");
  assert.throws(() => limitsA.stepsToWire("steps", fromB.Unlimited), /not UNLIMITED/);
  assert.throws(() => limitsA.allowanceToWire("usd", fromB.Unlimited), /not UNLIMITED/);
  assert.deepEqual(
    promptsA.promptToWire({ basePrompt: fromB.CustomPrompt, environment: fromB.CustomPrompt }),
    { base_prompt: { custom: "Be terse." }, environment: { custom: "Be terse." } },
  );
});

test("the brand stays out of wire forms and instances", () => {
  const wire = fromB.ToolResult.toWire();
  assert.deepEqual(Object.getOwnPropertySymbols(wire), []);
  assert.deepEqual(Object.keys(wire), ["kind", "content", "details", "attachments"]);
  assert.ok(isDeepStrictEqual(wire, fromA.ToolResult.toWire()));
  assert.deepEqual(fromB.Sandbox.toArgs(), fromA.Sandbox.toArgs());
  for (const name of NAMES) {
    assert.deepEqual(Object.getOwnPropertySymbols(fromB[name]), []);
  }
});

test("a brand version this copy does not know is an error", () => {
  for (const name of NAMES) {
    const newer = Object.create(fromB[name], {
      [Symbol.for(`borril.${name}`)]: { value: 2 },
    }) as unknown;
    assert.throws(() => CHECKS[name](newer), {
      name: "BorrilError",
      message: /two incompatible copies of the borril package/,
    });
  }
});
