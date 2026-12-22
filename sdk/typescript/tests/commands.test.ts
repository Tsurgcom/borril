import assert from "node:assert/strict";
import { test } from "node:test";
import { Command, command, HANDLER_TOOL_PREFIX } from "../src/commands.ts";
import { s } from "../src/schema.ts";
import type { ToolContext } from "../src/types.ts";

test("each kind of command has its wire form", () => {
  assert.deepEqual(Command.prompt("review", "Review it.", { description: "Reviews." }).toWire(), {
    name: "review",
    kind: "prompt",
    description: "Reviews.",
    prompt: "Review it.",
    arg_hint: "[message]",
  });
  assert.equal("arg_hint" in Command.prompt("x", "Y", { argHint: null }).toWire(), false);
  assert.deepEqual(Command.skill("cr", "code-review").toWire(), {
    name: "cr",
    kind: "skill",
    description: "",
    skill: "code-review",
  });
  assert.deepEqual(Command.ui("theme", { description: "Picks a theme." }).toWire(), {
    name: "theme",
    kind: "ui",
    description: "Picks a theme.",
  });
});

test("a handler command runs a hidden tool with typed arguments", async () => {
  const status = command({
    name: "order-status.v2",
    description: "Shows an order's status.",
    argHint: "[order]",
    params: { order: s.string("Order number."), full: s.boolean().default(false) },
    run: ({ order, full }) => `${order.toUpperCase()} ${full}`,
  });
  assert.equal(status.kind, "handler");
  assert.equal(status.handler?.name, `${HANDLER_TOOL_PREFIX}order_status_v2`);
  assert.equal(status.handler?.description, "Shows an order's status.");
  assert.deepEqual(status.toWire(), {
    name: "order-status.v2",
    kind: "handler",
    description: "Shows an order's status.",
    tool: "command__order_status_v2",
    args_schema: {
      type: "object",
      properties: {
        order: { type: "string", description: "Order number." },
        full: { type: "boolean", default: false },
      },
      required: ["order"],
    },
    arg_hint: "[order]",
  });
  const args = await status.handler?.validateAndCoerce({ order: "a1" });
  assert.equal(await status.handler?.invoke({} as ToolContext, args), "A1 false");
});

test("a command without a description shows none but names its tool", () => {
  const plain = command({ name: "ping", run: () => "pong" });
  assert.equal(plain.description, "");
  assert.equal(plain.handler?.description, "ping");
});

test("a command with a raw JSON Schema takes untyped arguments", async () => {
  const paramsSchema = { type: "object", properties: { order: { type: "string" } } };
  const raw = command({ name: "raw", paramsSchema, run: (args) => [args.order] });
  assert.deepEqual(raw.toWire().args_schema, paramsSchema);
  assert.deepEqual(await raw.handler?.invoke({} as ToolContext, { order: 1 }), [1]);
});

test("run is called on the definition it came from", async () => {
  class Status {
    readonly name = "status";
    private readonly text = "open";
    run(): string {
      return this.text;
    }
  }
  assert.equal(await command(new Status()).handler?.invoke({} as ToolContext, {}), "open");
});

test("a missing name, function or option is named", () => {
  const make = command as (definition?: unknown) => Command;
  assert.throws(() => make({ run: () => 1 }), {
    name: "TypeError",
    message: "a command needs a name, got undefined",
  });
  assert.throws(() => make(), { name: "TypeError", message: /needs a run function/ });
  assert.throws(() => make({ name: "x" }), { name: "TypeError", message: /needs a run function/ });
  assert.throws(() => Command.ui(undefined as unknown as string), /a command needs a name/);
  const Bare = Command as unknown as new (name: string) => Command;
  assert.throws(() => new Bare("x"), { name: "TypeError", message: /needs options with a kind/ });
});

test("names outside the allowed set are refused", () => {
  for (const name of ["", "Upper", "-x", "a b", "a/b", "a\n", "x".repeat(65)]) {
    assert.throws(() => Command.ui(name), { name: "BorrilValueError" });
  }
  assert.equal(Command.ui(`a${"_.:-".repeat(15)}`).name.length, 61);
  assert.throws(() => command({ name: "No", run: () => 1 }), /invalid command name 'No'/);
});
