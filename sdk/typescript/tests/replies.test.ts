import assert from "node:assert/strict";
import { test } from "node:test";
import { Reply } from "../src/replies.ts";

test("a scheduled turn's answer becomes a reply", () => {
  const params = {
    template_id: "coach",
    key: "ana",
    instance_id: "coach:ana",
    turn_id: "t1",
    outcome: "completed",
    output: "Time to run.",
  };
  assert.deepEqual(
    Reply.fromWire("schedule.turn_finished", params),
    new Reply({
      source: "schedule",
      templateId: "coach",
      key: "ana",
      instanceId: "coach:ana",
      turnId: "t1",
      outcome: "completed",
      text: "Time to run.",
      data: params,
    }),
  );
});

test("a suspended or failed turn says why", () => {
  const interaction = { interaction_id: "i1", kind: "tool_approval" };
  const waiting = Reply.fromWire("proactive.turn_suspended", { interaction, outcome: "x" });
  assert.equal(waiting.source, "proactive");
  assert.equal(waiting.outcome, "suspended");
  assert.deepEqual(waiting.interaction, interaction);
  const failed = Reply.fromWire("schedule.turn_finished", { outcome: "failed", detail: "boom" });
  assert.deepEqual([failed.outcome, failed.error, failed.text], ["failed", "boom", null]);
});
