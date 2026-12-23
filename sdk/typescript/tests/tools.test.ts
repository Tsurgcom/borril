import assert from "node:assert/strict";
import { test } from "node:test";
import { z } from "zod";
import { type Schema, type StandardSchema, s, ToolArgumentError } from "../src/schema.ts";
import { type AnyTool, normalizeTool, Tool, tool } from "../src/tools.ts";
import { Concurrency, Permission, Recovery, type ToolContext, Trust } from "../src/types.ts";
import { BorrilValueError } from "../src/wire.ts";
import { getWeather, wrongField } from "./tools-checked.js";

type Same<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

function typed<_Holds extends true>(): void {}

const CTX = { callId: "c1" } as unknown as ToolContext;

test("the arguments of run are inferred from params", () => {
  tool({
    name: "shape",
    params: {
      city: s.string(),
      unit: s.enum(["c", "f"]).default("c"),
      days: s.integer().optional(),
    },
    run: (args, ctx) => {
      typed<Same<typeof args, { city: string; unit: "c" | "f"; days?: number }>>();
      typed<Same<typeof ctx, ToolContext>>();
      return args.city;
    },
  });
  tool({
    name: "run_first",
    run: ({ city }) => {
      typed<Same<typeof city, string>>();
    },
    params: { city: s.string() },
  });
  tool({
    name: "object",
    params: s.object({ point: s.tuple([s.integer(), s.string()]) }),
    run: (args) => {
      typed<Same<typeof args, { point: [number, string] }>>();
    },
  });
  tool({
    name: "zod",
    params: z.object({ city: z.string(), limit: z.number().default(5), at: z.string().optional() }),
    run: (args) => {
      typed<Same<typeof args, { city: string; limit: number; at?: string | undefined }>>();
    },
  });
  tool({
    name: "raw",
    paramsSchema: { type: "object" },
    run: (args) => {
      typed<Same<typeof args, Record<string, unknown>>>();
    },
  });
  const none = tool({ name: "none", run: () => 7 });
  typed<Same<ReturnType<typeof none.call>, number>>();

  tool({
    name: "wrong",
    params: { city: s.string() },
    // @ts-expect-error
    run: ({ town }) => town,
  });
  tool({
    name: "empty",
    // @ts-expect-error
    run: ({ town }) => town,
  });

  const renamed = tool(getWeather, { name: "weather" });
  typed<Same<typeof renamed, typeof getWeather>>();
  const tools: AnyTool[] = [getWeather, none, renamed];
  assert.equal(tools.length, 3);
});

test("a tool written in plain JavaScript is checked and runs", async () => {
  const args = await getWeather.validateAndCoerce({ city: "Paris" });
  assert.deepEqual(await getWeather.invoke(CTX, args), { city: "PARIS", unit: "c", days: null });
  assert.equal(wrongField.name, "wrong_field");
});

test("names, descriptions and parameters reach the model", () => {
  assert.equal(getWeather.name, "get_weather");
  assert.equal(getWeather.description, "Gets the current weather for a city.");
  assert.deepEqual(getWeather.paramsSchema, {
    type: "object",
    properties: {
      city: { type: "string", description: "City name, such as Paris." },
      unit: {
        enum: ["c", "f"],
        type: "string",
        description: "Temperature scale.",
        default: "c",
      },
      days: { type: "integer", description: "Days to forecast." },
    },
    required: ["city"],
  });
  assert.equal(tool({ name: "bare", run: () => 1 }).description, "bare");
  assert.equal(tool({ name: "x", description: " Padded. ", run: () => 1 }).description, "Padded.");
});

test("arguments are checked and converted", async () => {
  const lookup = tool({
    name: "lookup",
    params: {
      city: s.string(),
      count: s.integer(),
      mode: s.enum(["fast", "accurate"]).default("fast"),
    },
    run: () => ({}),
  });
  assert.deepEqual(await lookup.validateAndCoerce({ city: "Paris", count: 3, mode: "accurate" }), {
    city: "Paris",
    count: 3,
    mode: "accurate",
  });
  const cases: [unknown, string][] = [
    [{ city: "Paris" }, "tool 'lookup' missing required argument 'count'"],
    [
      { city: "Paris", count: 1, zeta: 1, extra: 2 },
      "tool 'lookup' received unexpected argument(s): extra, zeta",
    ],
    [{ city: "Paris", count: true }, "argument 'count' must be an integer, got bool"],
    [
      { city: "Paris", count: 1, mode: "invalid" },
      "argument 'mode' must be one of ['fast', 'accurate'], got 'invalid'",
    ],
    [[1], "tool 'lookup' expects a JSON object of arguments, got list"],
    ["x", "tool 'lookup' expects a JSON object of arguments, got str"],
    [null, "tool 'lookup' missing required argument 'city'"],
  ];
  for (const [args, message] of cases) {
    await assert.rejects(lookup.validateAndCoerce(args), { name: "ToolArgumentError", message });
  }
  const nothing = tool({ name: "nothing", run: () => 1 });
  assert.deepEqual(await nothing.validateAndCoerce(null), {});
  await assert.rejects(nothing.validateAndCoerce({ a: 1 }), ToolArgumentError);
});

test("options have the Python SDK's defaults and can be changed on a copy", () => {
  const bare = tool({
    name: "fetch_page",
    description: "Fetch a web page.",
    params: { url: s.string() },
    run: ({ url }) => url,
  });
  assert.equal(bare.concurrency, "read_only_parallel");
  assert.equal(bare.trust, Trust.TRUSTED);
  assert.equal(bare.permission, Permission.ASK_IF_MUTATING);
  assert.equal(bare.deferred, false);
  assert.equal(bare.timeoutMs, 60_000);
  assert.equal(bare.approval, false);
  assert.equal(tool(bare), bare);

  const configured = tool(bare, {
    name: "fetch",
    description: "Fetch a URL.",
    concurrency: Concurrency.EXCLUSIVE,
    trust: Trust.UNTRUSTED_EXTERNAL,
    approval: true,
    timeoutMs: 5_000,
  });
  assert.equal(configured.name, "fetch");
  assert.equal(configured.description, "Fetch a URL.");
  assert.equal(configured.concurrency, "exclusive");
  assert.equal(configured.trust, "untrusted_external");
  assert.equal(configured.approval, true);
  assert.equal(configured.permission, "ask");
  assert.equal(configured.timeoutMs, 5_000);
  assert.equal(configured.call({ url: "https://x" }), "https://x");

  const renamed = tool(configured, { name: "again" });
  assert.equal(renamed.permission, "ask");
  assert.equal(renamed.concurrency, "exclusive");
  assert.equal(renamed.timeoutMs, 5_000);
  assert.deepEqual(renamed.paramsSchema, bare.paramsSchema);
});

test("a copy checks arguments like the original", async () => {
  const none = tool(tool({ name: "none", run: () => 1 }), { name: "none_again" });
  await assert.rejects(none.validateAndCoerce({ a: 1 }), /unexpected argument/);
  const raw = tool({ name: "raw", paramsSchema: { type: "object" }, run: (args) => args });
  assert.deepEqual(await tool(raw, { name: "raw_again" }).validateAndCoerce({ a: 1 }), { a: 1 });
});

test("permission accepts constants, strings and older spellings", () => {
  const permissionOf = (permission: string | null, approval?: boolean): Permission =>
    tool({ name: "t", permission: permission as Permission, approval, run: () => 1 }).permission;
  assert.equal(permissionOf("allow"), "allow");
  assert.equal(permissionOf("never"), "allow");
  assert.equal(permissionOf("on_request"), "ask_if_mutating");
  assert.equal(permissionOf("always"), "ask");
  assert.equal(permissionOf(null, false), "allow");
  assert.equal(permissionOf("ask", false), "ask");
  assert.throws(() => permissionOf("sometimes"), {
    name: "BorrilValueError",
    message: "unknown permission 'sometimes'; use one of allow, ask_if_mutating, ask",
  });
  assert.throws(() => permissionOf("sometimes"), BorrilValueError);

  const keyed = tool({
    name: "k",
    concurrency: Concurrency.resourceKeyed("db"),
    run: () => 1,
  });
  assert.deepEqual(keyed.concurrency, { resource_keyed: "db" });
  assert.equal(keyed.approval, true);
});

test("recovery is declared per tool and defaults to manual", () => {
  const plain = tool({ name: "plain", run: () => 1 });
  const refresh = tool({ name: "refresh", recovery: Recovery.RERUN, run: () => 1 });
  assert.equal(plain.recovery, Recovery.MANUAL);
  assert.equal(refresh.recovery, Recovery.RERUN);
  assert.equal(tool(refresh, { name: "again" }).recovery, Recovery.RERUN);
  assert.equal(tool(plain, { recovery: Recovery.REPORT }).recovery, Recovery.REPORT);
  assert.throws(() => tool(plain, { recovery: "always" as Recovery }), {
    name: "BorrilValueError",
    message: "unknown recovery 'always'; use one of manual, rerun, report",
  });
});

test("sync and async functions run with their context", async () => {
  const seen: unknown[] = [];
  const shout = tool({
    name: "shout",
    params: { word: s.string() },
    run: ({ word }, ctx) => {
      seen.push(ctx);
      return word.toUpperCase();
    },
  });
  const twice = tool({
    name: "twice",
    params: { word: s.string() },
    run: async ({ word }) => word + word,
  });
  assert.equal(await shout.invoke(CTX, { word: "hi" }), "HI");
  assert.equal(await twice.invoke(CTX, { word: "hi" }), "hihi");
  assert.deepEqual(seen, [CTX]);
  const broken = tool({
    name: "broken",
    run: () => {
      throw new Error("boom");
    },
  });
  await assert.rejects(broken.invoke(CTX, {}), /boom/);
});

test("a Zod object validates, converts and refuses unknown arguments", async () => {
  const book = tool({
    name: "book",
    params: z.object({
      room: z.string().describe("Room name."),
      seats: z.number().int().default(2),
      at: z.string().transform((text) => new Date(text)),
    }),
    run: ({ room, seats, at }) => `${room} ${seats} ${at.getUTCFullYear()}`,
  });
  assert.equal(book.paramsSchema.type, "object");
  assert.deepEqual(book.paramsSchema.required, ["room", "at"]);
  const args = await book.validateAndCoerce({ room: "Oak", at: "2026-01-02T00:00:00Z" });
  assert.equal(await book.invoke(CTX, args), "Oak 2 2026");
  await assert.rejects(book.validateAndCoerce({ room: 7, at: "2026-01-02" }), {
    name: "ToolArgumentError",
    message: /^argument 'room' validation failed: /,
  });
  await assert.rejects(book.validateAndCoerce({ room: "Oak", at: "2026", floor: 1 }), {
    message: "tool 'book' received unexpected argument(s): floor",
  });

  const loose = tool({ name: "loose", params: z.looseObject({ a: z.string() }), run: (a) => a });
  assert.deepEqual(await loose.validateAndCoerce({ a: "x", b: 1 }), { a: "x", b: 1 });
});

test("a schema library without JSON Schema needs paramsSchema", async () => {
  const params: StandardSchema<{ n: number }> = {
    "~standard": {
      version: 1,
      vendor: "acme",
      validate: async (value) =>
        (value as { n?: unknown }).n === 1
          ? { value: { n: 1 } }
          : {
              issues: [{ message: "not one", path: ["list", 0, { key: "n" }] }, { message: "no" }],
            },
    },
  };
  assert.throws(() => tool({ name: "t", params, run: () => 1 }), /paramsSchema/);
  const paramsSchema = { type: "object", properties: { n: { type: "integer" } } };
  const ok = tool({ name: "t", params, paramsSchema, run: ({ n }) => n + 1 });
  assert.equal(ok.paramsSchema, paramsSchema);
  assert.deepEqual(await ok.validateAndCoerce({ n: 1 }), { n: 1 });
  await assert.rejects(ok.validateAndCoerce({ n: 2 }), {
    message:
      "argument 'list[0].n' validation failed: not one; tool 't' arguments validation failed: no",
  });
});

test("paramsSchema replaces what the model sees while params still checks", async () => {
  const paramsSchema = { type: "object", description: "Custom." };
  const both = tool({ name: "both", params: { a: s.string() }, paramsSchema, run: ({ a }) => a });
  assert.equal(both.paramsSchema, paramsSchema);
  await assert.rejects(both.validateAndCoerce({ a: 1 }), /'a' must be a string/);
});

test("run is called on the definition it came from, also in a copy", async () => {
  class Lookup {
    readonly name = "lookup";
    readonly params = { id: s.string() };
    readonly rows: Record<string, string> = { a: "Ada" };
    run({ id }: { id: string }): string | undefined {
      return this.rows[id];
    }
  }
  const lookup = tool(new Lookup());
  assert.equal(lookup.call({ id: "a" }), "Ada");
  assert.equal(await lookup.invoke(CTX, { id: "a" }), "Ada");
  const copy = tool(lookup, { name: "find" });
  assert.equal(copy.run, lookup.run);
  assert.equal(
    await tool(copy, { trust: Trust.UNTRUSTED_EXTERNAL }).invoke(CTX, { id: "a" }),
    "Ada",
  );
});

test("a schema under the wrong key is refused instead of sent to the model", () => {
  const make = tool as (definition: unknown) => Tool;
  const run = () => 1;
  for (const paramsSchema of [z.object({ a: z.string() }), s.object({}), { a: s.string() }]) {
    assert.throws(() => make({ name: "t", paramsSchema, run }), {
      name: "TypeError",
      message: "tool 't': paramsSchema takes a plain JSON Schema; pass this schema as params",
    });
  }
  for (const key of ["parameters", "inputSchema", "input_schema"]) {
    assert.throws(() => make({ name: "t", [key]: { type: "object" }, run }), {
      name: "TypeError",
      message: new RegExp(`^tool 't' has no params, but has ${key};`),
    });
  }
  const params = { type: "object", properties: { a: { type: "string" } } };
  assert.throws(() => make({ name: "t", params, run }), {
    name: "TypeError",
    message: /pass a plain JSON Schema as paramsSchema$/,
  });
  assert.deepEqual([...(tool({ name: "t", params: { type: s.string() }, run })._fields ?? [])][0], [
    "type",
    s.string(),
  ]);
  assert.throws(() => make({ name: "t", description: ["a"], run }), {
    name: "TypeError",
    message: "tool 't': description must be a string, got [ 'a' ]",
  });
});

test("definitions are accepted wherever tools are, and mistakes are named", () => {
  const made = normalizeTool({ name: "plain", params: { a: s.string() }, run: ({ a }) => a });
  assert.ok(made instanceof Tool);
  assert.equal(normalizeTool(made), made);
  assert.throws(() => normalizeTool({ name: "", run: () => 1 }), /needs a name/);
  assert.throws(() => normalizeTool((() => 1) as unknown as AnyTool), /needs a run function/);
  assert.throws(
    () => tool({ name: "t", params: s.string() as unknown as Schema<object>, run: () => 1 }),
    TypeError,
  );
});
