import assert from "node:assert/strict";
import { test } from "node:test";
import { inspect } from "node:util";
import {
  limitToWire,
  Profile,
  roundHalfEven,
  switchToWire,
  UNLIMITED,
  usdToWire,
  wrapUpToWire,
} from "../src/limits.ts";
import { BorrilValueError } from "../src/wire.ts";

test("UNLIMITED shows its name", () => {
  assert.equal(String(UNLIMITED), "UNLIMITED");
  assert.equal(inspect(UNLIMITED), "UNLIMITED");
  assert.equal(Profile.PRODUCTION, "production");
});

test("integer limits are checked", () => {
  assert.equal(limitToWire("maxSteps", null), null);
  assert.equal(limitToWire("maxSteps", undefined), null);
  assert.equal(limitToWire("maxSteps", UNLIMITED), "unlimited");
  assert.equal(limitToWire("maxSteps", 0), 0);
  for (const bad of [1.5, true, "3", Number.NaN, Infinity]) {
    assert.throws(() => limitToWire("maxSteps", bad), {
      name: "TypeError",
      message: "maxSteps must be an integer, UNLIMITED or null",
    });
  }
  assert.throws(() => limitToWire("maxSteps", -1), BorrilValueError);
  assert.throws(() => limitToWire("maxSteps", 0, { minimum: 1 }), /maxSteps must be at least 1/);
});

test("dollars become microdollars", () => {
  assert.equal(usdToWire("maxUsd", 0.5), 500_000);
  assert.equal(usdToWire("maxUsd", UNLIMITED), "unlimited");
  assert.equal(usdToWire("maxUsd", null), null);
  for (const bad of [-1, Number.NaN, Infinity]) {
    assert.throws(() => usdToWire("maxUsd", bad), BorrilValueError);
  }
  assert.throws(() => usdToWire("maxUsd", "1"), TypeError);
});

test("halves round to the even number, as Python rounds", () => {
  assert.deepEqual([0.5, 1.5, 2.5, 2.4, 2.6].map(roundHalfEven), [0, 2, 2, 2, 3]);
});

test("wrap-up settings are checked before they are sent", () => {
  assert.deepEqual(wrapUpToWire({ warningAt: 0.75, allowanceUsd: 0.5, steps: 2 }), {
    wrap_up_warning_permille: 750,
    wrap_up_allowance_microdollars: 500_000,
    wrap_up_steps: 2,
    wrap_up_notice_amounts: null,
  });
  assert.equal(wrapUpToWire({ noticeAmounts: false }).wrap_up_notice_amounts, false);
  for (const warningAt of [1.5, -0.1, Number.NaN]) {
    assert.throws(() => wrapUpToWire({ warningAt }), BorrilValueError);
  }
  assert.throws(() => wrapUpToWire({ warningAt: "half" }), TypeError);
  assert.throws(
    () => wrapUpToWire({ allowanceUsd: UNLIMITED }),
    /wrapUpAllowanceUsd must be a number of dollars or null, not UNLIMITED/,
  );
  assert.throws(() => wrapUpToWire({ steps: UNLIMITED }), TypeError);
  assert.throws(() => switchToWire("wrapUpNoticeAmounts", 1), TypeError);
});
