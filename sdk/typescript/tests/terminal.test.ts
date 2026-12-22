import assert from "node:assert/strict";
import { test } from "node:test";
import {
  type AgentEvent,
  Cost,
  ReasoningDelta,
  Retrying,
  Suspended,
  TextDelta,
  ToolCall,
  ToolResult,
  TurnCompleted,
  TurnFailed,
  Usage,
} from "../src/events.ts";
import {
  describeSuspension,
  formatCall,
  formatUsage,
  printHistory,
  stripControls,
  TerminalPrinter,
  type TerminalPrinterOptions,
} from "../src/terminal.ts";

const AT = { turnId: "", instanceId: "" };

function capture(options: TerminalPrinterOptions = {}) {
  const chunks: string[] = [];
  const out = { write: (text: string) => chunks.push(text) };
  const printer = new TerminalPrinter(out, { color: false, ...options });
  return { printer, text: () => chunks.join("") };
}

function render(events: AgentEvent[], options: TerminalPrinterOptions = {}): string {
  const { printer, text } = capture(options);
  printer.startTurn();
  for (const event of events) printer.handle(event);
  return text();
}

test("renders reasoning, tools, text and usage", () => {
  const text = render(
    [
      new ReasoningDelta({ ...AT, text: "Check Paris first." }),
      new ToolCall({ ...AT, name: "get_weather", args: { city: "Paris" } }),
      new ToolResult({ ...AT, content: { temp_c: 18 }, name: "get_weather" }),
      new TextDelta({ ...AT, text: "Paris is " }),
      new TextDelta({ ...AT, text: "18C." }),
      new TurnCompleted({
        ...AT,
        text: "Paris is 18C.",
        usage: new Usage({ inputTokens: 1200, outputTokens: 30 }),
        cost: new Cost({ totalUsd: 0.0042, pricingKnown: true }),
      }),
    ],
    { usage: true },
  );
  assert.equal(
    text,
    "Check Paris first.\n" +
      '→ get_weather(city="Paris")\n' +
      '  ← {"temp_c": 18}\n' +
      "Paris is 18C.\n" +
      "1,200 in · 30 out · $0.0042\n",
  );
});

test("separates reasoning from the answer that follows it", () => {
  const text = render([
    new ReasoningDelta({ ...AT, text: "Hmm." }),
    new TextDelta({ ...AT, text: "Yes." }),
    new TurnCompleted({ ...AT, text: "Yes." }),
  ]);
  assert.equal(text, "Hmm.\n\nYes.\n");
});

test("colored reasoning that ends its own line leaves one blank line", () => {
  const text = render(
    [
      new ReasoningDelta({ ...AT, text: "Hmm.\n" }),
      new ReasoningDelta({ ...AT, text: "\u0007" }),
      new TextDelta({ ...AT, text: "Yes." }),
    ],
    { color: true },
  );
  assert.equal(text, "\u001b[2m\u001b[3mHmm.\n\u001b[0m\nYes.");
});

test("hides reasoning and tools, and prints text that was not streamed", () => {
  const text = render(
    [
      new ReasoningDelta({ ...AT, text: "secret" }),
      new ToolCall({ ...AT, name: "t" }),
      new TurnCompleted({ ...AT, text: "final answer" }),
    ],
    { reasoning: false, tools: false },
  );
  assert.equal(text, "final answer\n");
});

test("renders failures, errors, retries and suspensions", () => {
  const text = render([
    new TextDelta({ ...AT, text: "partial" }),
    new ToolResult({ ...AT, content: "boom", name: "t", isError: true }),
    new ToolResult({ ...AT, content: "", name: "t", isError: true }),
    new Retrying({ ...AT, attempt: 2, reason: "overloaded", delayMs: 5 }),
    new TurnFailed({ ...AT, code: "Cancelled", detail: "stopped" }),
    new Suspended({
      ...AT,
      interactionId: "i1",
      kind: "tool_approval",
      payload: { tool: "delete_file", args: { path: "/tmp/x" } },
    }),
  ]);
  assert.equal(
    text,
    "partial\n" +
      "  ✗ boom\n" +
      "  ✗ failed\n" +
      "↻ retrying (overloaded, attempt 2)\n" +
      "error (Cancelled): stopped\n" +
      '⏸ Allow delete_file(path="/tmp/x")?\n',
  );
});

test("color wraps styles only when enabled", () => {
  const dim = "\u001b[2m";
  assert.equal(capture().printer.style("x", dim), "x");
  const { printer } = capture({ color: true });
  assert.equal(printer.style("x", dim), `${dim}x\u001b[0m`);
  assert.equal(printer.style("x"), "x");
});

test("color follows NO_COLOR, then FORCE_COLOR, then the terminal", (t) => {
  const { NO_COLOR, FORCE_COLOR } = process.env;
  t.after(() => {
    for (const [key, value] of Object.entries({ NO_COLOR, FORCE_COLOR })) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  });
  const color = (isTTY: boolean) => new TerminalPrinter({ write() {}, isTTY }).color;
  delete process.env.NO_COLOR;
  delete process.env.FORCE_COLOR;
  assert.deepEqual([color(true), color(false)], [true, false]);
  process.env.FORCE_COLOR = "1";
  assert.equal(color(false), true);
  process.env.NO_COLOR = "1";
  assert.equal(color(true), false);
});

test("strips escape sequences, control characters and bidirectional overrides", () => {
  assert.equal(stripControls("a\u001b[31mred\u001b[0m b"), "ared b");
  assert.equal(stripControls("\u001b]8;;http://x\u0007link\u001b]8;;\u001b\\"), "link");
  assert.equal(stripControls("tab\tline\nkept\r\u0000\u009b\u202e\u2066"), "tab\tline\nkept");
});

test("formats calls on one line and shortens them by whole characters", () => {
  assert.equal(
    formatCall("t", { a: { b: [1, "x, y: z"] }, c: null, big: 5n }),
    't(a={"b": [1, "x, y: z"]}, c=null, big="5")',
  );
  const long = formatCall("t", { text: "🙂".repeat(200) });
  assert.ok(long.endsWith("…)"), long);
  assert.ok(!/[\ud800-\udbff](?![\udc00-\udfff])/.test(long));
  assert.equal(Array.from(formatCall("t".repeat(50), {}, 10)).length, 10);
  const cycle: Record<string, unknown> = {};
  cycle.self = cycle;
  assert.equal(formatCall("t", { cycle }), "t(cycle=[object Object])");
});

test("formats usage without unknown prices or missing counts", () => {
  const usage = new Usage({
    inputTokens: 12_345,
    cachedReadTokens: 1000,
    outputTokens: 7,
    reasoningTokens: 3,
  });
  assert.equal(formatUsage(usage, new Cost()), "12,345 in · 1,000 cached · 7 out · 3 reasoning");
  assert.equal(formatUsage(null, null), "");
});

test("describes each kind of suspension", () => {
  const describe = (fields: Partial<ConstructorParameters<typeof Suspended>[0]>) =>
    describeSuspension(new Suspended({ ...AT, interactionId: "i", kind: "custom", ...fields }));
  const call = { tool_name: "wipe", args: { all: true } };
  assert.equal(describe({ kind: "tool_approval", payload: call }), "Allow wipe(all=true)?");
  assert.equal(describe({ prompt: "Sure?", payload: call }), "Sure?\n  wipe(all=true)");
  assert.equal(describe({ prompt: "Sure?\u001b[2J" }), "Sure?");
  assert.equal(describe({ payload: call }), "approval needed to run wipe(all=true)");
  assert.equal(describe({ payload: { a: 1 } }), 'custom: {"a": 1}');
  assert.equal(describe({ payload: {} }), "custom awaiting a decision");
  assert.equal(describe({ kind: "" }), "interaction awaiting a decision");
});

test("prints stored history with turns apart and interruptions marked", () => {
  const { printer, text } = capture();
  printHistory(printer, [
    { turn_id: "1", kind: { UserInput: { payload: { message: "weather?" } } } },
    {
      turn_id: "1",
      kind: {
        AssistantToolCalls: { text: "Looking.", calls: [{ tool_name: "w", args: { c: "Oslo" } }] },
      },
    },
    { turn_id: "1", kind: { ToolResult: { content: { t: -3 } } } },
    { turn_id: "1", kind: { ToolResult: { content: "bad", is_error: true } } },
    { turn_id: "1", kind: { AssistantText: { text: "Col" } }, metadata: { interrupted: true } },
    "not an entry",
    { turn_id: "2", kind: { UserInput: { payload: { a: 1, b: 2 } } } },
    { turn_id: "2", kind: { SystemNotice: { text: "undone" } } },
    { turn_id: "2", kind: { Unknown: {} } },
  ]);
  assert.equal(
    text(),
    "> weather?\n" +
      "Looking.\n" +
      '→ w(c="Oslo")\n' +
      '  ← {"t": -3}\n' +
      "  ✗ bad\n" +
      "Col (interrupted)\n" +
      "\n" +
      '> {"a": 1, "b": 2}\n' +
      "· undone\n",
  );
});
