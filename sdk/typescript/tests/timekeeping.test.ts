import assert from "node:assert/strict";
import { test } from "node:test";
import { type Duration, durationMs, Proactive, TimeSettings } from "../src/timekeeping.ts";
import { BorrilValueError } from "../src/wire.ts";

test("durations are milliseconds or text with a unit", () => {
  const cases: [Duration, number][] = [
    [1_500, 1_500],
    ["250ms", 250],
    ["30s", 30_000],
    ["10m", 600_000],
    ["1.5h", 5_400_000],
    ["2d", 172_800_000],
    [0, 0],
    ["-1s", -1_000],
  ];
  for (const [value, ms] of cases) assert.equal(durationMs(value, "delay"), ms);
  for (const bad of ["30", "s", "10 m", "1w", "10M", "", true, null, Number.NaN, Infinity, {}]) {
    assert.throws(() => durationMs(bad as Duration, "delay"), {
      name: "TypeError",
      message: /^delay must be a number of milliseconds or a duration/,
    });
  }
});

test("settings serialize to the time field", () => {
  const settings = new TimeSettings({
    scheduling: true,
    timezone: "Europe/Berlin",
    turnBudget: "10m",
    proactive: new Proactive({
      every: "2h",
      instructions: "Check the calendar.",
      activeHours: ["08:00", "21:00"],
    }),
  });
  assert.deepEqual(settings.toWire(), {
    scheduling: true,
    timestamps: true,
    timezone: "Europe/Berlin",
    turn_budget_ms: 600_000,
    proactive: {
      every_ms: 7_200_000,
      instructions: "Check the calendar.",
      max_per_day: 4,
      active_hours: { start: "08:00", end: "21:00" },
    },
  });
  assert.deepEqual(new TimeSettings().toWire(), { scheduling: false, timestamps: true });
  assert.equal(new TimeSettings({ turnBudget: 90_000 }).toWire().turn_budget_ms, 90_000);
  assert.deepEqual(new Proactive({ heartbeatDoc: "heartbeat.md", maxPerDay: 1 }).toWire(), {
    instructions: "",
    max_per_day: 1,
    heartbeat_doc: "heartbeat.md",
  });
});

test("wrong settings are refused when they are sent", () => {
  assert.throws(() => new TimeSettings({ turnBudget: 0 }).toWire(), {
    name: "BorrilValueError",
    message: "turnBudget must be positive",
  });
  assert.throws(() => new Proactive({ every: -1 }).toWire(), BorrilValueError);
  assert.throws(() => new Proactive({ heartbeatDoc: "  " }).toWire(), BorrilValueError);
  assert.throws(() => new Proactive({ every: "often" as Duration }).toWire(), TypeError);
  assert.throws(() => new Proactive({ instructions: 3 as unknown as string }).toWire(), TypeError);
  assert.throws(() => new Proactive({ heartbeatDoc: 3 as unknown as string }).toWire(), TypeError);
  for (const hours of [["08:00"], ["08:00", 21], "08:00"]) {
    const activeHours = hours as unknown as [string, string];
    assert.throws(() => new Proactive({ activeHours }).toWire(), {
      name: "TypeError",
      message: 'activeHours must be a pair like ["08:00", "21:00"]',
    });
  }
});
