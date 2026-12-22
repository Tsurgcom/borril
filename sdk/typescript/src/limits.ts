import { inspect } from "node:util";
import { brand, hasBrand } from "./schema.ts";
import { BorrilValueError } from "./wire.ts";

/** The type of {@link UNLIMITED}, which lifts a limit instead of leaving it to the profile. */
export class Unlimited {
  static {
    brand(Unlimited, "Unlimited");
  }

  readonly #name = "UNLIMITED";

  /** Returns `"UNLIMITED"`. */
  toString(): string {
    return this.#name;
  }

  /** Returns `"UNLIMITED"`, so `console.log` shows the constant's name. */
  [inspect.custom](): string {
    return this.#name;
  }
}

/**
 * Returns whether a value is an `Unlimited`, from any copy of this package.
 *
 * @internal
 */
export function isUnlimited(value: unknown): value is Unlimited {
  return hasBrand(value, "Unlimited");
}

/** Lifts a limit explicitly. Passing `null` or nothing keeps the daemon profile's limit instead. */
export const UNLIMITED: Unlimited = new Unlimited();

/** A whole-number limit: a number, {@link UNLIMITED}, or `null` for the profile's default. */
export type Limit = number | Unlimited | null;

/** A limit in US dollars: a number, {@link UNLIMITED}, or `null` for the profile's default. */
export type MoneyLimit = number | Unlimited | null;

/**
 * The daemon profile whose defaults and startup checks apply.
 *
 * - `DEVELOPMENT`: lenient defaults for local work; the default profile.
 * - `PRODUCTION`: tighter limits, a durable database, and a refusal to start with a misconfigured
 *   model.
 */
export const Profile = {
  DEVELOPMENT: "development",
  PRODUCTION: "production",
} as const;

/** A {@link Profile} value: `"development"` or `"production"`. */
export type Profile = (typeof Profile)[keyof typeof Profile];

/**
 * Rounds to the nearest integer, and a half to the even one, as Python's `round` does.
 *
 * @internal
 */
export function roundHalfEven(value: number): number {
  const floor = Math.floor(value);
  const rest = value - floor;
  if (rest !== 0.5) return Math.round(value);
  return floor % 2 === 0 ? floor : floor + 1;
}

/**
 * Validates an integer limit and converts it to its wire form.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value An integer, `UNLIMITED`, or `null`.
 * @param options.minimum Smallest accepted integer. Defaults to 0.
 * @returns The integer, `"unlimited"`, or `null`.
 * @throws {TypeError} The value is not an integer, `UNLIMITED`, or `null`.
 * @throws {BorrilValueError} The integer is below `minimum`.
 */
export function limitToWire(
  name: string,
  value: unknown,
  options: { minimum?: number } = {},
): number | "unlimited" | null {
  const minimum = options.minimum ?? 0;
  if (value === null || value === undefined) return null;
  if (isUnlimited(value)) return "unlimited";
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new TypeError(`${name} must be an integer, UNLIMITED or null`);
  }
  if (value < minimum) throw new BorrilValueError(`${name} must be at least ${minimum}`);
  return value;
}

/**
 * Converts a fraction from 0 to 1 to wire permille, or `null`.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value A fraction between 0 and 1 inclusive, or `null`.
 * @returns The value in thousandths as an integer, or `null`.
 * @throws {TypeError} The value is not a number or `null`.
 * @throws {BorrilValueError} The value is outside 0 through 1.
 */
export function fractionToWire(name: string, value: unknown): number | null {
  if (value === null || value === undefined) return null;
  if (typeof value !== "number") {
    throw new TypeError(`${name} must be a fraction from 0 to 1 or null`);
  }
  if (!(value >= 0 && value <= 1)) {
    throw new BorrilValueError(`${name} must be a fraction from 0 to 1`);
  }
  return roundHalfEven(value * 1_000);
}

/**
 * Converts a dollar allowance to microdollars, rejecting `UNLIMITED`.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value A non-negative number of dollars, or `null`.
 * @returns The amount in microdollars as an integer, or `null`.
 * @throws {TypeError} The value is `UNLIMITED` or not a number or `null`.
 * @throws {BorrilValueError} The value is negative or not finite.
 */
export function allowanceToWire(name: string, value: unknown): number | null {
  if (isUnlimited(value)) {
    throw new TypeError(`${name} must be a number of dollars or null, not UNLIMITED`);
  }
  return usdToWire(name, value) as number | null;
}

/**
 * Converts a step limit to the wire, rejecting `UNLIMITED`.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value A non-negative integer, or `null`.
 * @returns The integer, or `null`.
 * @throws {TypeError} The value is `UNLIMITED` or not an integer or `null`.
 * @throws {BorrilValueError} The integer is negative.
 */
export function stepsToWire(name: string, value: unknown): number | null {
  if (isUnlimited(value)) {
    throw new TypeError(`${name} must be an integer or null, not UNLIMITED`);
  }
  return limitToWire(name, value) as number | null;
}

/**
 * Validates an optional boolean switch for the wire.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value `true`, `false`, or `null`.
 * @returns The value unchanged, with `undefined` as `null`.
 * @throws {TypeError} The value is not a boolean or `null`.
 */
export function switchToWire(name: string, value: unknown): boolean | null {
  if (value === null || value === undefined) return null;
  if (typeof value === "boolean") return value;
  throw new TypeError(`${name} must be true, false or null`);
}

/**
 * Builds the wire fields for the wrap-up settings.
 *
 * @internal
 * @param options.warningAt Fraction of the budget at which to warn, from 0 to 1.
 * @param options.allowanceUsd Dollar allowance for continuing after the budget, or `null`.
 * @param options.steps Number of wrap-up steps, or `null`.
 * @param options.noticeAmounts Whether to append amounts to notices, or `null`.
 * @returns Wire field names mapped to their validated values.
 */
export function wrapUpToWire(options: {
  warningAt?: unknown;
  allowanceUsd?: unknown;
  steps?: unknown;
  noticeAmounts?: unknown;
}): {
  wrap_up_warning_permille: number | null;
  wrap_up_allowance_microdollars: number | null;
  wrap_up_steps: number | null;
  wrap_up_notice_amounts: boolean | null;
} {
  return {
    wrap_up_warning_permille: fractionToWire("wrapUpWarningAt", options.warningAt),
    wrap_up_allowance_microdollars: allowanceToWire("wrapUpAllowanceUsd", options.allowanceUsd),
    wrap_up_steps: stepsToWire("wrapUpSteps", options.steps),
    wrap_up_notice_amounts: switchToWire("wrapUpNoticeAmounts", options.noticeAmounts),
  };
}

/**
 * Converts a dollar amount to wire microdollars, or `UNLIMITED` to `"unlimited"`.
 *
 * @internal
 * @param name Parameter name used in error messages.
 * @param value A non-negative number of dollars, `UNLIMITED`, or `null`.
 * @returns The amount in microdollars as an integer, `"unlimited"`, or `null`.
 * @throws {TypeError} The value is not a number, `UNLIMITED`, or `null`.
 * @throws {BorrilValueError} The value is negative or not finite.
 */
export function usdToWire(name: string, value: unknown): number | "unlimited" | null {
  if (value === null || value === undefined) return null;
  if (isUnlimited(value)) return "unlimited";
  if (typeof value !== "number") {
    throw new TypeError(`${name} must be a number of dollars, UNLIMITED or null`);
  }
  if (!(value >= 0 && value < Number.POSITIVE_INFINITY)) {
    throw new BorrilValueError(`${name} must be a non-negative number of dollars`);
  }
  return roundHalfEven(value * 1_000_000);
}
