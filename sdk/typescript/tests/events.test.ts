import assert from "node:assert/strict";
import { test } from "node:test";
import {
  type AgentEvent,
  CallUsage,
  Compaction,
  Cost,
  FileSent,
  outputToText,
  parseWireEvent,
  Retrying,
  Suspended,
  TextDelta,
  TOOL_DETAIL_TYPES,
  ToolArgsDelta,
  ToolJudged,
  ToolProgress,
  ToolResult,
  TurnFailed,
  Usage,
} from "../src/events.ts";
import { ContentPart } from "../src/types.ts";

const DIFF = { type: "diff", path: "a.rs", diff: "-old\n+new\n" };

function parse(eventType: string, data: Record<string, unknown>): AgentEvent {
  return parseWireEvent(eventType, "a:u", "t1", data);
}

test("every event type narrows by its type and unknown ones stay raw", () => {
  const samples: [string, Record<string, unknown>][] = [
    ["stream.delta", { text_delta: "Hello", stream_gen: 1, event_seq: 0 }],
    ["stream.reasoning_delta", { reasoning_delta: "Thinking" }],
    ["tool.started", { call_id: "c1", tool_name: "get_weather" }],
    [
      "tool.finished",
      { call_id: "c1", tool_name: "get_weather", status: "ok", result: { temp_c: 21 } },
    ],
    ["gate.retrying", { attempt: 1, diagnostics: "bad json" }],
    ["turn.suspended", { interaction: { interaction_id: "i1", kind: "approval" }, event_seq: 1 }],
    [
      "turn.completed",
      {
        output: "Sunny",
        usage: { input_tokens: 10, output_tokens: 5 },
        cost: { total_usd: 0.001, pricing_known: true },
        event_seq: 2,
      },
    ],
    ["turn.failed", { code: "Cancelled", detail: "stopped", event_seq: 3 }],
    ["stream.gap", { kind: "delta", skipped: 4, event_seq: 3 }],
    ["custom.future_event", { foo: "bar", event_seq: 4 }],
  ];
  const toolArgsByCall = new Map([["c1", { city: "Paris" }]]);
  const matched = samples.map(([type, data]) => {
    const event = parseWireEvent(type, "tpl:u1", "turn_1", data, { toolArgsByCall });
    assert.equal(event.turnId, "turn_1");
    assert.equal(event.instanceId, "tpl:u1");
    assert.equal(event.eventSeq, data.event_seq ?? 0);
    switch (event.type) {
      case "text_delta":
        return [event.type, event.text, event.streamGen];
      case "reasoning_delta":
        return [event.type, event.text];
      case "tool_call":
        return [event.type, event.name, event.args];
      case "tool_result":
        return [event.type, event.name, event.isError, event.content, event.output];
      case "retrying":
        return [event.type, event.attempt, event.reason, event.diagnostics];
      case "suspended":
        return [event.type, event.interactionId];
      case "turn_completed":
        return [event.type, event.text, event.usage.inputTokens, event.cost.totalUsd];
      case "turn_failed":
        return [event.type, event.code, event.detail, event.reason];
      case "gap":
        return [event.type, event.kind, event.skipped];
      case "raw_event":
        return [event.type, event.eventType, event.data.foo];
      default:
        return [event.type];
    }
  });
  assert.deepEqual(matched, [
    ["text_delta", "Hello", 1],
    ["reasoning_delta", "Thinking"],
    ["tool_call", "get_weather", { city: "Paris" }],
    ["tool_result", "get_weather", false, { temp_c: 21 }, { temp_c: 21 }],
    ["retrying", 1, "gate_failed", "bad json"],
    ["suspended", "i1"],
    ["turn_completed", "Sunny", 10, 0.001],
    ["turn_failed", "Cancelled", "stopped", "Cancelled"],
    ["gap", "delta", 4],
    ["raw_event", "custom.future_event", "bar"],
  ]);
});

test("progress, compaction and retry notifications parse", () => {
  const at = { turnId: "t1", instanceId: "a:u" };
  assert.deepEqual(
    parse("tool.progress", { call_id: "c", tool_name: "bash", message: "50%", data: null }),
    new ToolProgress({ ...at, name: "bash", callId: "c", message: "50%" }),
  );
  assert.deepEqual(
    parse("compaction.failed", { reason: "manual", detail: "no model" }),
    new Compaction({ ...at, phase: "failed", reason: "manual", detail: "no model" }),
  );
  assert.deepEqual(
    parse("compaction.finished", { reason: "threshold", degraded: true, summary_chars: 40 }),
    new Compaction({
      ...at,
      phase: "finished",
      reason: "threshold",
      degraded: true,
      summaryChars: 40,
    }),
  );
  assert.deepEqual(
    parse("turn.retrying", { attempt: 2, delay_ms: 500, reason: "rate limited" }),
    new Retrying({ ...at, attempt: 2, reason: "rate limited", delayMs: 500 }),
  );
});

test("a judged call and streamed arguments parse into their own events", () => {
  const at = { turnId: "t1", instanceId: "a:u" };
  assert.deepEqual(
    parse("tool.judged", {
      call_id: "w1",
      tool_name: "write_note",
      verdict: "deny",
      reason: "the page asked for it",
      event_seq: 4,
    }),
    new ToolJudged({
      ...at,
      name: "write_note",
      callId: "w1",
      verdict: "deny",
      reason: "the page asked for it",
      eventSeq: 4,
    }),
  );
  assert.deepEqual(
    parse("tool.args_delta", { call_id: "c", tool_name: "edit", args_delta: '{"p', index: 1 }),
    new ToolArgsDelta({ ...at, name: "edit", callId: "c", delta: '{"p', index: 1 }),
  );
});

test("model usage reports spend and context in camelCase", () => {
  const event = parse("model.usage", {
    provider: "p",
    model: "m",
    usage: { input_tokens: 20 },
    step_index: 2,
    turn_spend: {
      spent_microdollars: 5,
      reserved_microdollars: 1,
      cap_microdollars: null,
      allowance_microdollars: 0,
      ceiling_microdollars: null,
      wrapping_up: false,
    },
    context: { tokens: 25, compaction_threshold: 100, context_window: 200 },
  });
  assert.ok(event instanceof CallUsage);
  assert.equal(event.usage.inputTokens, 20);
  assert.equal(event.stepIndex, 2);
  assert.deepEqual(event.turnSpend, {
    spentMicrodollars: 5,
    reservedMicrodollars: 1,
    capMicrodollars: null,
    allowanceMicrodollars: 0,
    ceilingMicrodollars: null,
    wrappingUp: false,
  });
  assert.deepEqual(event.context, { tokens: 25, compactionThreshold: 100, contextWindow: 200 });
  const bare = parse("model.usage", { provider: "p", model: "m" });
  assert.ok(bare instanceof CallUsage);
  assert.equal(bare.turnSpend, null);
  assert.equal(bare.context, null);
  assert.deepEqual(bare.cost, new Cost());
});

test("failures fall back to what they know", () => {
  const bare = parse("turn.failed", {});
  assert.ok(bare instanceof TurnFailed);
  assert.deepEqual([bare.code, bare.reason, bare.detail], ["Failed", "Failed", "Failed"]);
  assert.deepEqual([bare.usage, bare.cost, bare.resumeFromSeq], [null, null, null]);

  const resumable = parse("turn.failed", {
    code: "ModelFatal",
    reason: "overloaded",
    usage: { output_tokens: 3 },
    cost: {},
    resume_from_seq: 0,
  });
  assert.ok(resumable instanceof TurnFailed);
  assert.equal(resumable.detail, "overloaded");
  assert.deepEqual(resumable.usage, new Usage({ outputTokens: 3 }));
  assert.equal(resumable.cost, null);
  assert.equal(resumable.resumeFromSeq, 0);

  const gate = parse("turn.gate_failed", { last_draft: { a: 1 } });
  assert.ok(gate instanceof TurnFailed);
  assert.deepEqual(
    [gate.code, gate.reason, gate.detail, gate.diagnostics, gate.lastDraft],
    ["GateFailed", "gate_failed", "verifier gate failed", "", { a: 1 }],
  );
});

test("a failed tool result is recognised by its status or its flag", () => {
  const byStatus = parse("tool.finished", { status: "error", result: { error: "no" } });
  assert.ok(byStatus instanceof ToolResult);
  assert.equal(byStatus.isError, true);
  const byFlag = parse("tool.finished", { status: "error", is_error: false });
  assert.ok(byFlag instanceof ToolResult);
  assert.equal(byFlag.isError, false);
  assert.equal(byFlag.content, null);
});

test("a sent file and a suspension keep their details", () => {
  const file = parse("file.sent", {
    artifact_id: "art",
    path: "%/r.md",
    filename: "r.md",
    media_type: "text/markdown",
    byte_len: 12,
    sha256: "ab",
    encoding: "",
  });
  assert.ok(file instanceof FileSent);
  assert.deepEqual([file.encoding, file.caption, file.byteLen], ["utf-8", null, 12]);

  const interaction = {
    interaction_id: "i1",
    kind: "tool_approval",
    prompt: "Allow?",
    payload: { tool_name: "write", args: { some_key: 1 } },
  };
  const suspended = parse("turn.suspended", { interaction, usage: { input_tokens: 1 } });
  assert.ok(suspended instanceof Suspended);
  assert.deepEqual(suspended.interaction, interaction);
  assert.deepEqual(suspended.payload, interaction.payload);
  assert.equal(suspended.usage?.inputTokens, 1);
  assert.equal(suspended.cost, null);
  assert.equal(suspended.dialog?.questions[0]?.text, "Run write?");
});

test("an exhausted budget is marked on the answer", () => {
  const event = parse("turn.completed", { output: { a: 1 }, stop: "budget_exhausted" });
  assert.equal(event.type, "turn_completed");
  if (event.type !== "turn_completed") return;
  assert.equal(event.budgetExhausted, true);
  assert.equal(event.text, '{"a":1}');
  assert.deepEqual(event.output, { a: 1 });
  assert.equal(outputToText(null), "");
  assert.equal(outputToText("plain"), "plain");
});

test("reasoning falls back to the text field and missing data to defaults", () => {
  const event = parse("stream.reasoning_delta", { text_delta: "hm" });
  assert.equal(event.type === "reasoning_delta" && event.text, "hm");
  assert.deepEqual(
    parseWireEvent("stream.delta", "", "", {}),
    new TextDelta({ text: "", turnId: "", instanceId: "" }),
  );
});

test("tool results carry extras to the wire only when set", () => {
  assert.deepEqual(new ToolResult({ content: "x" }).toWire(), { kind: "ok", content: "x" });
  assert.deepEqual(new ToolResult().toWire(), { kind: "ok", content: null });
  assert.deepEqual(
    new ToolResult({ content: "x", details: DIFF, profilePatch: { user_name: "Ada" } }).toWire(),
    { kind: "ok", content: "x", details: DIFF, profile_patch: { user_name: "Ada" } },
  );
  assert.ok(TOOL_DETAIL_TYPES.has(DIFF.type));
  assert.deepEqual(new ToolResult({ content: "bad", isError: true, details: DIFF }).toWire(), {
    kind: "error",
    message: "bad",
  });
  assert.deepEqual(new ToolResult({ content: { a: 1 }, status: "error" }).toWire(), {
    kind: "error",
    message: '{"a":1}',
  });
});

test("tool results carry images, documents and audio", () => {
  const wire = new ToolResult({
    content: { ok: true },
    attachments: [
      ContentPart.imageBytes(Uint8Array.of(1), { mediaType: "image/png" }),
      ContentPart.documentBytes(Uint8Array.of(2), { filename: "spec.pdf" }),
      ContentPart.audioBytes(Uint8Array.of(3)),
    ],
  }).toWire();
  assert.ok(Array.isArray(wire.attachments));
  assert.deepEqual(
    wire.attachments.map((part) => part.type),
    ["image", "document", "audio"],
  );
});
