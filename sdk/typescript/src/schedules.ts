import { type Duration, durationMs } from "./timekeeping.ts";
import { BorrilValueError, wireInt, wireOptionalInt, wireText } from "./wire.ts";

function intervalToWire(value: Duration, name: string): number {
  const ms = durationMs(value, name);
  if (ms < 0) throw new BorrilValueError(`${name} must not be negative`);
  return ms;
}

/**
 * Builds the wire timing fields for a schedule request.
 *
 * @internal
 * @param at Absolute time to fire, or `null`.
 * @param delay Delay before firing, or `null`.
 * @param every Repeat interval, or `null`.
 * @returns Wire timing field names mapped to milliseconds.
 * @throws {BorrilValueError} No timing was given, both `at` and `delay` were given, or an interval
 *   is negative.
 * @throws {TypeError} `at` is not a valid `Date` or an interval is not a duration.
 */
export function scheduleTiming(
  at: Date | null | undefined,
  delay: Duration | null | undefined,
  every: Duration | null | undefined,
): { at_ms?: number; delay_ms?: number; every_ms?: number } {
  const hasAt = at !== null && at !== undefined;
  const hasDelay = delay !== null && delay !== undefined;
  const hasEvery = every !== null && every !== undefined;
  if (hasAt && hasDelay) throw new BorrilValueError("give at most one of `at` and `delay`");
  if (!hasAt && !hasDelay && !hasEvery) {
    throw new BorrilValueError("give `at`, `delay` or `every`");
  }
  const timing: { at_ms?: number; delay_ms?: number; every_ms?: number } = {};
  if (hasAt) {
    if (!(at instanceof Date) || Number.isNaN(at.getTime())) {
      throw new TypeError("at must be a valid Date");
    }
    timing.at_ms = Math.max(0, at.getTime());
  }
  if (hasDelay) timing.delay_ms = intervalToWire(delay, "delay");
  if (hasEvery) timing.every_ms = intervalToWire(every, "every");
  return timing;
}

/**
 * A durable schedule that sends a message to an agent session later.
 *
 * Schedules survive daemon restarts when the daemon uses a database file, and wake a hibernated
 * session when they fire. The turn a schedule starts is recorded like any other, so read its result
 * with `Session.history` or by subscribing to the instance.
 */
export class Schedule {
  /** Schedule ID, used to cancel it. */
  readonly id: string;
  /** Session the schedule sends to, as `templateId:key`. */
  readonly instanceId: string;
  /** `"once"` or `"every"`. */
  readonly kind: string;
  /**
   * Next firing in milliseconds since the Unix epoch, or `null` once a one-off schedule has fired
   * or the schedule is cancelled.
   */
  readonly nextFireAtMs: number | null;
  /** Repeat interval in milliseconds, or `null` for a one-off schedule. */
  readonly intervalMs: number | null;
  /** Message payload the schedule sends. */
  readonly message: unknown;
  /**
   * `"host"` for schedules the application created, `"agent"` for wake-ups the agent set itself.
   */
  readonly createdBy: string;
  /** How many times the schedule has fired. */
  readonly fireCount: number;
  /** Port that receives the message. */
  readonly portId: string;

  /**
   * Creates a schedule record.
   *
   * @param fields The record's fields, named as the properties are.
   */
  constructor(fields: {
    id: string;
    instanceId: string;
    kind: string;
    nextFireAtMs: number | null;
    intervalMs: number | null;
    message: unknown;
    createdBy: string;
    fireCount?: number;
    portId?: string;
  }) {
    this.id = fields.id;
    this.instanceId = fields.instanceId;
    this.kind = fields.kind;
    this.nextFireAtMs = fields.nextFireAtMs;
    this.intervalMs = fields.intervalMs;
    this.message = fields.message;
    this.createdBy = fields.createdBy;
    this.fireCount = fields.fireCount ?? 0;
    this.portId = fields.portId ?? "";
  }

  /** The next firing as a `Date`, or `null` if it will not fire again. */
  get nextFireAt(): Date | null {
    return this.nextFireAtMs === null ? null : new Date(this.nextFireAtMs);
  }

  /**
   * Builds a schedule from the daemon's wire representation.
   *
   * @param data A schedule object as returned by `schedule.create` or `schedule.list`.
   * @returns The parsed schedule.
   * @throws {BorrilValueError} The object has no `schedule_id`.
   */
  static fromWire(data: Record<string, unknown>): Schedule {
    if (data.schedule_id === undefined) {
      throw new BorrilValueError("the daemon sent a schedule without a schedule_id");
    }
    return new Schedule({
      id: wireText(data.schedule_id),
      instanceId: wireText(data.instance_id),
      kind: data.kind === undefined ? "once" : wireText(data.kind),
      nextFireAtMs: wireOptionalInt(data.next_fire_at_ms),
      intervalMs: wireOptionalInt(data.interval_ms),
      message: data.message ?? null,
      createdBy: data.created_by === undefined ? "host" : wireText(data.created_by),
      fireCount: wireInt(data.fire_count),
      portId: wireText(data.port_id),
    });
  }
}
