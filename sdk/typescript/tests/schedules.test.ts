import assert from "node:assert/strict";
import { test } from "node:test";
import { Schedule, scheduleTiming } from "../src/schedules.ts";
import { BorrilValueError } from "../src/wire.ts";

test("timing goes on the wire in milliseconds", () => {
  assert.deepEqual(scheduleTiming(new Date(1_700_000_000_000), null, "1h"), {
    at_ms: 1_700_000_000_000,
    every_ms: 3_600_000,
  });
  assert.deepEqual(scheduleTiming(null, 0, undefined), { delay_ms: 0 });
  assert.deepEqual(scheduleTiming(null, "30s", null), { delay_ms: 30_000 });
  assert.deepEqual(scheduleTiming(new Date(-5), null, null), { at_ms: 0 });
});

test("timing that makes no sense is refused", () => {
  assert.throws(() => scheduleTiming(new Date(), 5, null), {
    name: "BorrilValueError",
    message: "give at most one of `at` and `delay`",
  });
  assert.throws(() => scheduleTiming(null, undefined, null), /give `at`, `delay` or `every`/);
  assert.throws(() => scheduleTiming(null, -1, null), /delay must not be negative/);
  assert.throws(() => scheduleTiming(null, null, -1), BorrilValueError);
  assert.throws(() => scheduleTiming(new Date("nonsense"), null, null), TypeError);
  assert.throws(() => scheduleTiming("noon" as unknown as Date, null, null), TypeError);
});

test("a schedule parses with its next firing as a date", () => {
  const schedule = Schedule.fromWire({
    schedule_id: "s1",
    instance_id: "a:u",
    kind: "every",
    next_fire_at_ms: 1_700_000_000_000,
    interval_ms: 60_000,
    message: { text: "hi" },
    created_by: "agent",
    fire_count: 2,
    port_id: "chat",
  });
  assert.deepEqual(schedule.nextFireAt, new Date(1_700_000_000_000));
  assert.equal(schedule.intervalMs, 60_000);
  assert.deepEqual(schedule.message, { text: "hi" });
  assert.deepEqual([schedule.createdBy, schedule.fireCount, schedule.portId], ["agent", 2, "chat"]);

  const bare = Schedule.fromWire({ schedule_id: "s2" });
  assert.deepEqual([bare.kind, bare.createdBy, bare.nextFireAt], ["once", "host", null]);
  assert.throws(() => Schedule.fromWire({}), BorrilValueError);
});
