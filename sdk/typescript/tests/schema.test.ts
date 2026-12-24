import assert from "node:assert/strict";
import { test } from "node:test";
import { z } from "zod";
import {
  type Infer,
  inferToolParamsSchema,
  jsonSchemaOf,
  type Schema,
  s,
  ToolArgumentError,
} from "../src/schema.ts";
import { BorrilValueError } from "../src/wire.ts";

type Same<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

function typed<_Holds extends true>(): void {}

async function read(schema: Schema<unknown>, value: unknown): Promise<unknown> {
  const result = await schema["~standard"].validate(value);
  if (result.issues !== undefined) {
    throw new Error(result.issues.map((issue) => issue.message).join("; "));
  }
  return result.value;
}

test("the types of values follow from their schemas", () => {
  const place = s.object({
    country: s.string(),
    zoom: s.integer().default(3),
    city: s.string().optional(),
  });
  typed<Same<Infer<typeof place>, { country: string; zoom: number; city?: string }>>();

  const unit = s.enum(["c", "f"]);
  typed<Same<Infer<typeof unit>, "c" | "f">>();
  const share = s.enum({ LOW: "low", HIGH: "high" });
  typed<Same<Infer<typeof share>, "low" | "high">>();
  const level = s.literal(1, 2);
  typed<Same<Infer<typeof level>, 1 | 2>>();
  const point = s.tuple([s.integer(), s.string()]);
  typed<Same<Infer<typeof point>, [number, string]>>();
  const either = s.union([s.integer(), s.string()]);
  typed<Same<Infer<typeof either>, number | string>>();
  const maybe = s.nullable(s.boolean());
  typed<Same<Infer<typeof maybe>, boolean | null>>();
  const scores = s.record(s.array(s.number()));
  typed<Same<Infer<typeof scores>, Record<string, number[]>>>();
  typed<Same<Infer<ReturnType<typeof s.unknown>>, unknown>>();

  const shape = { title: s.string(), tags: s.array(s.string()).optional() };
  typed<Same<Infer<typeof shape>, { title: string; tags?: string[] }>>();
  const zod = z.object({ title: z.string(), limit: z.number().default(5) });
  typed<Same<Infer<typeof zod>, { title: string; limit: number }>>();

  // @ts-expect-error
  s.integer().default("five");
  // @ts-expect-error
  s.enum(["c", "f"]).default("k");
  // @ts-expect-error
  s.array(s.string().optional());
});

test("schemas render as the Python SDK renders the same annotations", () => {
  const cases: [Schema<unknown>, Record<string, unknown>][] = [
    [s.string("Some text."), { type: "string", description: "Some text." }],
    [s.string(""), { type: "string" }],
    [s.integer(), { type: "integer" }],
    [s.number(), { type: "number" }],
    [s.boolean(), { type: "boolean" }],
    [s.unknown(), {}],
    [s.enum(["fast", "slow"]), { enum: ["fast", "slow"], type: "string" }],
    [s.literal(1, 2), { enum: [1, 2], type: "integer" }],
    [s.literal(1, 2.5), { enum: [1, 2.5], type: "number" }],
    [s.literal(true), { enum: [true], type: "boolean" }],
    [s.literal("a", 1), { enum: ["a", 1] }],
    [s.array(s.string()), { type: "array", items: { type: "string" } }],
    [s.array(s.unknown()), { type: "array" }],
    [s.record(s.integer()), { type: "object", additionalProperties: { type: "integer" } }],
    [s.record(s.unknown()), { type: "object" }],
    [
      s.tuple([s.integer(), s.string()]),
      {
        type: "array",
        prefixItems: [{ type: "integer" }, { type: "string" }],
        minItems: 2,
        maxItems: 2,
      },
    ],
    [s.union([s.integer(), s.string()]), { anyOf: [{ type: "integer" }, { type: "string" }] }],
    [s.nullable(s.integer()), { anyOf: [{ type: "integer" }, { type: "null" }] }],
    [
      s.nullable(s.integer("in")),
      { anyOf: [{ type: "integer" }, { type: "null" }], description: "in" },
    ],
    [
      s.nullable(s.integer("in"), "out"),
      { anyOf: [{ type: "integer" }, { type: "null" }], description: "out" },
    ],
    [s.nullable(s.unknown("Anything.")), { description: "Anything." }],
    [
      s.nullable(s.nullable(s.integer(), "in"), "out"),
      { anyOf: [{ type: "integer" }, { type: "null" }], description: "out" },
    ],
    [
      s.nullable(s.union([s.integer(), s.string()])),
      { anyOf: [{ type: "integer" }, { type: "string" }, { type: "null" }] },
    ],
    [
      s.union([s.nullable(s.integer()), s.string("Words.")]),
      {
        anyOf: [{ type: "integer" }, { type: "null" }, { type: "string", description: "Words." }],
      },
    ],
    [
      s.object({
        country: s.string(),
        city: s.string().optional(),
        zoom: s.integer().default(3),
      }),
      {
        type: "object",
        properties: {
          country: { type: "string" },
          city: { type: "string" },
          zoom: { type: "integer" },
        },
        required: ["country"],
      },
    ],
  ];
  for (const [schema, expected] of cases) {
    assert.deepEqual(schema.toJsonSchema(), expected);
  }
});

test("null shows wherever a value is required, and not where a field may be left out", () => {
  const day = s.nullable(s.string("Due date."));
  const shown = { anyOf: [{ type: "string" }, { type: "null" }], description: "Due date." };
  const short = { type: "string", description: "Due date." };
  assert.deepEqual(
    inferToolParamsSchema({
      due: day,
      later: day.optional(),
      never: day.default(null),
      list: s.array(day),
      pair: s.tuple([day]),
      byName: s.record(day),
      nested: s.object({ due: day, later: day.optional() }).optional(),
      twice: s.nullable(day.describe("Again.")).optional(),
    }),
    {
      type: "object",
      properties: {
        due: shown,
        later: short,
        never: short,
        list: { type: "array", items: shown },
        pair: { type: "array", prefixItems: [shown], minItems: 1, maxItems: 1 },
        byName: { type: "object", additionalProperties: shown },
        nested: { type: "object", properties: { due: shown, later: short }, required: ["due"] },
        twice: { type: "string", description: "Again." },
      },
      required: ["due", "list", "pair", "byName"],
    },
  );
});

test("a schema can be reused under another description", () => {
  const id = s.string("An id.");
  const order = id.describe("The order's id.");
  assert.equal(id.toJsonSchema().description, "An id.");
  assert.equal(order.toJsonSchema().description, "The order's id.");
  assert.equal(order.optional().description, "The order's id.");
  assert.equal(order.default("x").describe("Other.").presence, "default");
});

test("top-level defaults reach the model when JSON can carry them", () => {
  assert.deepEqual(
    inferToolParamsSchema({
      query: s.string("Query."),
      maxKm: s.number("Furthest distance.").default(Number.POSITIVE_INFINITY),
      limit: s.number("Result limit.").default(2.5),
      exact: s.boolean().default(false),
      tags: s.array(s.string()).default([]),
    }),
    {
      type: "object",
      properties: {
        query: { type: "string", description: "Query." },
        maxKm: { type: "number", description: "Furthest distance." },
        limit: { type: "number", description: "Result limit.", default: 2.5 },
        exact: { type: "boolean", default: false },
        tags: { type: "array", items: { type: "string" } },
      },
      required: ["query"],
    },
  );
  assert.deepEqual(inferToolParamsSchema(), { type: "object", properties: {} });
});

test("mismatches are explained as the Python SDK explains them", async () => {
  const cases: [Schema<unknown>, unknown, string][] = [
    [s.string(), 1, "argument 'value' must be a string, got int"],
    [s.string(), null, "argument 'value' cannot be null"],
    [s.integer(), true, "argument 'value' must be an integer, got bool"],
    [s.integer(), 1.5, "argument 'value' must be an integer, got float"],
    [s.number(), false, "argument 'value' must be a number, got bool"],
    [s.boolean(), 1, "argument 'value' must be a boolean, got int"],
    [
      s.enum(["fast", "slow"]),
      "it's",
      "argument 'value' must be one of ['fast', 'slow'], got \"it's\"",
    ],
    [s.enum(["a"]), "\"'\n\u200b", "argument 'value' must be one of ['a'], got '\"\\'\\n\\u200b'"],
    [s.enum({ LOW: "low" }), "x", "argument 'value' invalid enum value 'x'"],
    [s.array(s.string()), {}, "argument 'value' must be a list, got dict"],
    [s.array(s.string()), ["a", 1], "argument 'value[1]' must be a string, got int"],
    [s.record(s.integer()), [], "argument 'value' must be an object, got list"],
    [s.record(s.integer()), { k: "v" }, "argument 'value.k' must be an integer, got str"],
    [s.tuple([s.integer()]), [1, 2], "argument 'value' must have exactly 1 items, got 2"],
    [s.object({ a: s.string() }), {}, "argument 'value' missing required field 'a'"],
    [s.object({ a: s.string() }), { a: "x", b: 1 }, "argument 'value' has unexpected field 'b'"],
    [
      s.nullable(s.union([s.integer(), s.string()])),
      1.5,
      "argument 'value' did not match any allowed type: " +
        "argument 'value' must be an integer, got float; " +
        "argument 'value' must be a string, got float; " +
        "argument 'value' must be null, got float",
    ],
  ];
  for (const [schema, value, message] of cases) {
    await assert.rejects(read(schema, value), { message });
  }
});

test("an integer JavaScript cannot hold exactly is refused", async () => {
  const { id } = JSON.parse('{"id": 9007199254740993}') as { id: number };
  for (const value of [id, -id, 1e300]) {
    await assert.rejects(read(s.integer(), value), {
      message:
        "argument 'value' must be an integer from -9007199254740991 to 9007199254740991; " +
        "a larger one cannot be read exactly",
    });
  }
  assert.equal(await read(s.integer(), Number.MAX_SAFE_INTEGER), Number.MAX_SAFE_INTEGER);
});

test("null is accepted wherever a schema includes it", async () => {
  const query = s.object({ key: s.nullable(s.union([s.integer(), s.string()])) });
  assert.deepEqual(await read(query, { key: null }), { key: null });
  assert.deepEqual(await read(s.record(s.nullable(s.integer())), { a: null, b: 1 }), {
    a: null,
    b: 1,
  });
  assert.equal(await read(s.unknown(), null), null);
  const described = s.union([s.nullable(s.string(), "A name."), s.integer()]);
  assert.equal(await read(described, null), null);
  assert.deepEqual(await read(s.object({ who: described.optional() }), { who: null }), {
    who: null,
  });
  const anything = s.union([s.unknown(), s.integer()]);
  assert.equal(await read(anything, null), null);
  assert.deepEqual(anything.toJsonSchema(), {});
  await assert.rejects(read(s.union([s.string(), s.integer()]), null), /cannot be null/);
});

test("defaults are filled in and never shared between calls", async () => {
  const schema = s.object({
    tags: s.array(s.string()).default(["a"]),
    zoom: s.integer().default(3),
  });
  const first = (await read(schema, {})) as { tags: string[]; zoom: number };
  first.tags.push("b");
  assert.deepEqual(await read(schema, {}), { tags: ["a"], zoom: 3 });
  await assert.rejects(read(schema, { zoom: null }), /'value.zoom' cannot be null/);
});

test("null counts as left out for an optional field that does not accept it", async () => {
  const schema = s.object({
    days: s.integer().optional(),
    note: s.nullable(s.string()).optional(),
  });
  assert.deepEqual(await read(schema, { days: null, note: null }), { note: null });
  assert.deepEqual(await read(schema, {}), {});
});

test("keys that name object internals stay ordinary data", async () => {
  const value: unknown = JSON.parse('{"__proto__": 1, "constructor": 2}');
  const read1 = (await read(s.record(s.integer()), value)) as object;
  assert.deepEqual(Object.keys(read1), ["__proto__", "constructor"]);
  await assert.rejects(
    read(s.object({ toString: s.string() }), {}),
    /missing required field 'toString'/,
  );
});

test("jsonSchemaOf reads every kind of schema and refuses the rest", () => {
  const raw = { type: "object", properties: {} };
  assert.equal(jsonSchemaOf(raw), raw);
  const answer = { type: "object", properties: { n: { type: "number" } }, required: ["n"] };
  assert.deepEqual(jsonSchemaOf(s.object({ n: s.number() })), answer);
  assert.deepEqual(jsonSchemaOf({ n: s.number() }), answer);
  const fromZod = jsonSchemaOf(z.object({ n: z.number() }));
  assert.equal(fromZod?.type, "object");
  assert.deepEqual(fromZod?.required, ["n"]);
  assert.equal("$schema" in (fromZod ?? {}), false);
  for (const other of [null, undefined, "x", 3, [], () => 1, new Date()]) {
    assert.equal(jsonSchemaOf(other), null);
  }
  const bare = { "~standard": { version: 1, vendor: "acme", validate: () => ({ value: 1 }) } };
  assert.throws(() => jsonSchemaOf(bare), /acme schemas do not provide a JSON Schema/);
});

test("mistakes in a schema fail when it is made", () => {
  assert.throws(() => inferToolParamsSchema(s.string()), TypeError);
  assert.throws(() => inferToolParamsSchema(z.string()), TypeError);
  const mixed = { city: z.string() } as unknown as Record<string, Schema<string>>;
  assert.throws(() => inferToolParamsSchema(mixed), /field 'city' is not an s schema/);
  assert.throws(() => s.array("string" as unknown as Schema<string>), TypeError);
  const loose = s as unknown as Record<string, (...args: unknown[]) => unknown>;
  const wrong: [string, unknown[], RegExp][] = [
    ["enum", ["c", "f"], /^s\.enum takes an array of values or an object .* got 'c'$/],
    ["enum", [], /^s\.enum takes an array of values or an object .* got undefined$/],
    ["literal", [["c", "f"]], /^an allowed value must be .* got \[ 'c', 'f' \]$/],
    ["union", [s.string(), s.number()], /^s\.union takes an array .* got an instance of Schema$/],
    ["tuple", [s.string()], /^s\.tuple takes an array of schemas, got an instance of Schema$/],
    ["object", [{ city: "string" }], /^field 'city' is not an s schema .* got 'string';/],
  ];
  for (const [name, args, message] of wrong) {
    assert.throws(() => loose[name]?.(...args), { name: "TypeError", message });
  }
});

test("an argument error is a value error", () => {
  const error = new ToolArgumentError("bad");
  assert.ok(error instanceof BorrilValueError);
  assert.equal(error.name, "ToolArgumentError");
});
