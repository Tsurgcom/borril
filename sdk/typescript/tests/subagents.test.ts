import assert from "node:assert/strict";
import { test } from "node:test";
import { Subagent, SubagentResult } from "../src/subagents.ts";
import { BorrilValueError } from "../src/wire.ts";

function result(outcome: unknown): SubagentResult {
  return SubagentResult.fromWire({ subagent_id: "s1", template_id: "t", status: "x", outcome });
}

test("an outcome reads as output, error or interaction", () => {
  const done = result({ Completed: { output: { some_key: 1 } } });
  assert.deepEqual([done.output, done.error, done.interaction], [{ some_key: 1 }, null, null]);
  assert.equal(result({ Failed: { detail: "boom" } }).error, "boom");
  assert.equal(result({ GateFailed: { diagnostics: "bad" } }).error, "bad");
  const interaction = { interaction_id: "i1" };
  assert.deepEqual(result({ Suspended: { interaction } }).interaction, interaction);
  assert.equal(result({ Suspended: { interaction: "x" } }).interaction, null);
  for (const odd of [null, {}, "Completed", { Completed: { output: 1 }, Failed: {} }]) {
    const other = result(odd);
    assert.deepEqual([other.output, other.error, other.interaction], [null, null, null]);
  }
});

test("a record parses into a subagent with its own instance id", () => {
  const subagent = Subagent.fromWire({
    subagent_id: "s1",
    template_id: "researcher",
    status: "completed",
    outcome: { Completed: { output: "done" } },
    task: "Look it up",
    parent_id: "a:u",
    depth: 2,
    runs: 3,
    created_at_ms: 10,
    updated_at_ms: 20,
  });
  assert.ok(subagent instanceof SubagentResult);
  assert.equal(subagent.instanceId, "researcher:s1");
  assert.equal(subagent.output, "done");
  assert.deepEqual(
    [subagent.task, subagent.parentId, subagent.depth, subagent.runs],
    ["Look it up", "a:u", 2, 3],
  );
  assert.deepEqual([subagent.createdAtMs, subagent.updatedAtMs], [10, 20]);
  assert.equal(Subagent.fromWire({ subagent_id: "s2" }).depth, 1);
  assert.throws(() => Subagent.fromWire({}), BorrilValueError);
});
