import assert from "node:assert/strict";
import { test } from "node:test";
import { ProactiveEvent } from "../src/proactive.ts";

test("a finished turn carries its answer and cursor", () => {
  const params = {
    template_id: "coach",
    key: "ana",
    instance_id: "coach:ana",
    turn_id: "t1",
    outcome: "completed",
    output: "Your flight is late.",
    cursor: 7,
  };
  assert.deepEqual(
    ProactiveEvent.fromWire("proactive.turn_finished", params),
    new ProactiveEvent({
      kind: "turn_finished",
      templateId: "coach",
      key: "ana",
      instanceId: "coach:ana",
      turnId: "t1",
      outcome: "completed",
      text: "Your flight is late.",
      cursor: 7,
      data: params,
    }),
  );
});

test("a failure explains itself and structured output is not text", () => {
  const failed = ProactiveEvent.fromWire("proactive.check_failed", { detail: "no model" });
  assert.deepEqual([failed.kind, failed.error, failed.turnId], ["check_failed", "no model", null]);
  const both = ProactiveEvent.fromWire("proactive.turn_finished", { error: "E", detail: "D" });
  assert.equal(both.error, "E");
  const structured = ProactiveEvent.fromWire("proactive.turn_finished", {
    output: { a: 1 },
    cursor: "7",
  });
  assert.deepEqual([structured.text, structured.cursor], [null, null]);
});
