import { isObject, wireOptionalText, wireText } from "./wire.ts";

/**
 * The reply of a turn the host did not start, passed to `Agent.onReply`.
 *
 * Turns that a schedule starts, including wake-ups the agent set itself with `schedule_wakeup`, and
 * turns that a proactive check starts both end in a reply nobody is waiting for. The host decides
 * how it reaches the user.
 */
export class Reply {
  /** `"schedule"` or `"proactive"`. */
  readonly source: string;
  /** Template of the session. */
  readonly templateId: string;
  /** Key of the session, as passed to `Agent.session`. */
  readonly key: string;
  /** Session as `templateId:key`. */
  readonly instanceId: string;
  /** The turn. */
  readonly turnId: string;
  /**
   * `"completed"`, `"failed"`, `"gate_failed"`, or `"suspended"` when the turn waits for an
   * approval.
   */
  readonly outcome: string;
  /** The answer, when the turn completed with text, or `null`. */
  readonly text: string | null;
  /** What went wrong, for failed turns, or `null`. */
  readonly error: string | null;
  /**
   * The pending approval as the daemon stores it, for suspended turns, or `null`. Answer it with
   * `Session.resume`.
   */
  readonly interaction: Record<string, unknown> | null;
  /** The raw notification from the daemon. */
  readonly data: Record<string, unknown>;

  /**
   * Creates a reply.
   *
   * @param fields The reply's fields, named as the properties are.
   */
  constructor(fields: {
    source: string;
    templateId: string;
    key: string;
    instanceId: string;
    turnId: string;
    outcome: string;
    text?: string | null;
    error?: string | null;
    interaction?: Record<string, unknown> | null;
    data?: Record<string, unknown>;
  }) {
    this.source = fields.source;
    this.templateId = fields.templateId;
    this.key = fields.key;
    this.instanceId = fields.instanceId;
    this.turnId = fields.turnId;
    this.outcome = fields.outcome;
    this.text = fields.text ?? null;
    this.error = fields.error ?? null;
    this.interaction = fields.interaction ?? null;
    this.data = fields.data ?? {};
  }

  /**
   * Builds a reply from a `schedule.turn_*` or `proactive.turn_*` notification.
   *
   * @param method Notification method, such as `schedule.turn_finished`.
   * @param params Notification parameters.
   * @returns The reply.
   */
  static fromWire(method: string, params: Record<string, unknown>): Reply {
    return new Reply({
      source: method.startsWith("schedule.") ? "schedule" : "proactive",
      templateId: wireText(params.template_id),
      key: wireText(params.key),
      instanceId: wireText(params.instance_id),
      turnId: wireText(params.turn_id),
      outcome: method.endsWith("turn_suspended") ? "suspended" : wireText(params.outcome),
      text: typeof params.output === "string" ? params.output : null,
      error: wireOptionalText(params.error ?? params.detail),
      interaction: isObject(params.interaction) ? params.interaction : null,
      data: { ...params },
    });
  }
}
