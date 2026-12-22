import { roundHalfEven } from "./limits.ts";
import { type ConstructorOptions, type OptionNames, refuseUnknownOptions } from "./options.ts";
import { BorrilValueError } from "./wire.ts";

/**
 * A length of time: a number of milliseconds, or text such as `"500ms"`, `"30s"`, `"10m"`, `"2h"`
 * or `"1d"`.
 */
export type Duration = number | `${number}${"ms" | "s" | "m" | "h" | "d"}`;

const PROACTIVE_NAMES: OptionNames<ConstructorOptions<typeof Proactive>> = {
  instructions: true,
  every: true,
  activeHours: true,
  maxPerDay: true,
  heartbeatDoc: true,
};
const TIME_NAMES: OptionNames<ConstructorOptions<typeof TimeSettings>> = {
  scheduling: true,
  timestamps: true,
  timezone: true,
  turnBudget: true,
  proactive: true,
};

const UNIT_MS: Readonly<Record<string, number>> = {
  ms: 1,
  s: 1_000,
  m: 60_000,
  h: 3_600_000,
  d: 86_400_000,
};

/**
 * Converts a {@link Duration} to whole milliseconds.
 *
 * @param value A number of milliseconds or text such as `"30s"`.
 * @param name Parameter name used in error messages.
 * @returns The duration in milliseconds, rounded; it may be zero or negative.
 * @throws {TypeError} The value is neither a finite number nor a duration text.
 */
export function durationMs(value: Duration, name: string): number {
  let ms = Number.NaN;
  if (typeof value === "number") {
    ms = value;
  } else if (typeof value === "string") {
    const match = /^([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?)(ms|s|m|h|d)$/i.exec(value);
    const unit = UNIT_MS[match?.[2] ?? ""];
    if (match !== null && unit !== undefined) ms = Number(match[1]) * unit;
  }
  if (!Number.isFinite(ms)) {
    throw new TypeError(
      `${name} must be a number of milliseconds or a duration such as "30s", "10m" or "2h"`,
    );
  }
  return roundHalfEven(ms);
}

function positiveMs(value: Duration, name: string): number {
  const ms = durationMs(value, name);
  if (ms <= 0) throw new BorrilValueError(`${name} must be positive`);
  return ms;
}

/**
 * A standing instruction the agent checks on an interval or on demand.
 *
 * The daemon checks proactive wakes only inside the active hours, in the session's time zone, and
 * at most `maxPerDay` times a day. With no `every`, nothing is checked on a timer: the host calls
 * `Session.checkProactive`, usually with the event that prompted it.
 *
 * @example
 * ```ts
 * new Proactive({
 *   every: "2h",
 *   instructions: "Remind the user of overdue tasks.",
 *   activeHours: ["08:00", "21:00"],
 * });
 * new Proactive({ every: "1h", heartbeatDoc: "heartbeat.md" });
 * new Proactive({ instructions: "Tell the user when a flight they booked is delayed." });
 * ```
 */
export class Proactive {
  /** What the agent checks for on each wake. */
  readonly instructions: string;
  /** How often to check, at least one hour. `null` checks only when the host asks. */
  readonly every: Duration | null;
  /**
   * Local start and end time, such as `["08:00", "21:00"]`. An end before the start wraps past
   * midnight. `null` allows any time.
   */
  readonly activeHours: readonly [string, string] | null;
  /** Most wakes that may start a turn per local day. */
  readonly maxPerDay: number;
  /**
   * Notebook document path, such as `"heartbeat.md"`, that gates proactive checks, or `null`. When
   * set and no event context is given, a check skips with `"empty_heartbeat"` and no model call
   * whenever the document is absent or blank.
   */
  readonly heartbeatDoc: string | null;

  /**
   * Creates a standing instruction.
   *
   * @param options.instructions What the agent checks for on each wake.
   * @param options.every How often to check: milliseconds or text such as `"2h"`, at least an hour.
   *   Left out, it checks only when the host asks.
   * @param options.activeHours Local start and end time, such as `["08:00", "21:00"]`. Any time by
   *   default.
   * @param options.maxPerDay Most wakes that may start a turn per local day. Defaults to 4.
   * @param options.heartbeatDoc Notebook document path that gates checks when it is blank.
   */
  constructor(
    options: {
      instructions?: string;
      every?: Duration | null;
      activeHours?: readonly [string, string] | null;
      maxPerDay?: number;
      heartbeatDoc?: string | null;
    } = {},
  ) {
    refuseUnknownOptions("Proactive", options, PROACTIVE_NAMES);
    this.instructions = options.instructions ?? "";
    this.every = options.every ?? null;
    this.activeHours = options.activeHours ?? null;
    this.maxPerDay = options.maxPerDay ?? 4;
    this.heartbeatDoc = options.heartbeatDoc ?? null;
  }

  /**
   * Returns the `proactive` object of the template's `time` field.
   *
   * @returns The settings in the daemon's wire format.
   * @throws {TypeError} `instructions` or `heartbeatDoc` is not a string, `every` is not a
   *   duration, or `activeHours` is not a pair of strings.
   * @throws {BorrilValueError} `every` is not positive or `heartbeatDoc` is blank.
   */
  toWire(): Record<string, unknown> {
    if (typeof this.instructions !== "string") {
      throw new TypeError("instructions must be a string");
    }
    const wire: Record<string, unknown> = {
      instructions: this.instructions,
      max_per_day: this.maxPerDay,
    };
    if (this.every !== null) wire.every_ms = positiveMs(this.every, "every");
    if (this.activeHours !== null) {
      const hours: readonly unknown[] = Array.isArray(this.activeHours) ? this.activeHours : [];
      if (hours.length !== 2 || !hours.every((time) => typeof time === "string")) {
        throw new TypeError('activeHours must be a pair like ["08:00", "21:00"]');
      }
      wire.active_hours = { start: hours[0], end: hours[1] };
    }
    if (this.heartbeatDoc !== null) {
      if (typeof this.heartbeatDoc !== "string") {
        throw new TypeError("heartbeatDoc must be a string");
      }
      if (this.heartbeatDoc.trim() === "") {
        throw new BorrilValueError("heartbeatDoc must not be empty");
      }
      wire.heartbeat_doc = this.heartbeatDoc;
    }
    return wire;
  }
}

/**
 * How an agent keeps time.
 *
 * Borril stamps incoming messages with local time. After the first stamp, it repeats the date and
 * zone only when they change. In `[09:05 · idle 3h 12m]`, idle time runs from the last finished
 * reply to the incoming message.
 *
 * @example
 * ```ts
 * new Agent({
 *   model: "anthropic/claude-sonnet-5-5",
 *   time: new TimeSettings({
 *     scheduling: true,
 *     timezone: "Europe/Berlin",
 *     turnBudget: "10m",
 *   }),
 * });
 * ```
 */
export class TimeSettings {
  /**
   * Whether the model gets the `schedule_wakeup`, `list_schedules` and `cancel_schedule` tools, so
   * it can follow up later on its own. Use a database file so schedules survive a restart.
   * Scheduling and cancelling a wake-up are mutating calls, so they are judged in `auto` and ask a
   * person in `ask`.
   */
  readonly scheduling: boolean;
  /** Whether messages that start a turn are stamped with the time. */
  readonly timestamps: boolean;
  /**
   * IANA time zone for new sessions, such as `Europe/Berlin`. `null` means UTC.
   * `Session.setTimezone` overrides it per session.
   */
  readonly timezone: string | null;
  /**
   * Wall-clock time a turn may take, or `null`. Each tool result then notes the time used and left,
   * and a turn that runs out answers with what it has.
   */
  readonly turnBudget: Duration | null;
  /** Proactive wakes, or `null` for none. */
  readonly proactive: Proactive | null;

  /**
   * Creates time settings.
   *
   * @param options.scheduling Give the model tools to schedule its own wake-ups. Off by default.
   * @param options.timestamps Stamp messages that start a turn. On by default.
   * @param options.timezone IANA time zone for new sessions. UTC by default.
   * @param options.turnBudget Wall-clock time a turn may take: milliseconds or text such as
   *   `"10m"`.
   * @param options.proactive Proactive wakes. None by default.
   */
  constructor(
    options: {
      scheduling?: boolean;
      timestamps?: boolean;
      timezone?: string | null;
      turnBudget?: Duration | null;
      proactive?: Proactive | null;
    } = {},
  ) {
    refuseUnknownOptions("TimeSettings", options, TIME_NAMES);
    this.scheduling = options.scheduling ?? false;
    this.timestamps = options.timestamps ?? true;
    this.timezone = options.timezone ?? null;
    this.turnBudget = options.turnBudget ?? null;
    this.proactive = options.proactive ?? null;
  }

  /**
   * Returns the template's `time` field.
   *
   * @returns The settings in the daemon's wire format.
   * @throws {TypeError} A duration has the wrong type.
   * @throws {BorrilValueError} A duration is not positive.
   */
  toWire(): Record<string, unknown> {
    const wire: Record<string, unknown> = {
      scheduling: this.scheduling,
      timestamps: this.timestamps,
    };
    if (this.timezone !== null) wire.timezone = this.timezone;
    if (this.turnBudget !== null) wire.turn_budget_ms = positiveMs(this.turnBudget, "turnBudget");
    if (this.proactive !== null) wire.proactive = this.proactive.toWire();
    return wire;
  }
}
