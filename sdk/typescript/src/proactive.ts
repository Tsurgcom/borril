import { wireOptionalText, wireText } from "./wire.ts";

/**
 * Something that happened because of a proactive wake, passed to `Agent.onProactive`.
 *
 * Checks that decide not to act, or are skipped, send no event. The daemon stores every event but
 * `"turn_started"`, and sends stored events in order once a host that registered the template is
 * connected, so they also cover time the host was away and proactive turns that recovery ended
 * after a restart. A failed check is also listed in the session's `eventsSince` as a
 * `ProactiveCheckFailed` event.
 */
export class ProactiveEvent {
  /** `"turn_started"`, `"turn_suspended"`, `"turn_finished"` or `"check_failed"`. */
  readonly kind: string;
  /** Template of the session. */
  readonly templateId: string;
  /** Key of the session, as passed to `Agent.session`. */
  readonly key: string;
  /** Session as `templateId:key`. */
  readonly instanceId: string;
  /** The proactive turn, or `null` for `"check_failed"`. */
  readonly turnId: string | null;
  /** For `"turn_finished"`: `"completed"`, `"failed"` or `"gate_failed"`; otherwise `null`. */
  readonly outcome: string | null;
  /** The turn's answer when it completed with text, or `null`. */
  readonly text: string | null;
  /** What went wrong, for `"check_failed"` and failed turns, or `null`. */
  readonly error: string | null;
  /**
   * Position of a stored event in the daemon's event log, or `null` for `"turn_started"`. Later
   * events have larger cursors.
   */
  readonly cursor: number | null;
  /** The raw notification from the daemon. */
  readonly data: Record<string, unknown>;

  /**
   * Creates an event.
   *
   * @param fields The event's fields, named as the properties are.
   */
  constructor(fields: {
    kind: string;
    templateId: string;
    key: string;
    instanceId: string;
    turnId?: string | null;
    outcome?: string | null;
    text?: string | null;
    error?: string | null;
    cursor?: number | null;
    data?: Record<string, unknown>;
  }) {
    this.kind = fields.kind;
    this.templateId = fields.templateId;
    this.key = fields.key;
    this.instanceId = fields.instanceId;
    this.turnId = fields.turnId ?? null;
    this.outcome = fields.outcome ?? null;
    this.text = fields.text ?? null;
    this.error = fields.error ?? null;
    this.cursor = fields.cursor ?? null;
    this.data = fields.data ?? {};
  }

  /**
   * Builds an event from a `proactive.*` notification.
   *
   * @param method Notification method, such as `proactive.turn_finished`.
   * @param params Notification parameters.
   * @returns The event.
   */
  static fromWire(method: string, params: Record<string, unknown>): ProactiveEvent {
    return new ProactiveEvent({
      kind: method.slice(method.indexOf(".") + 1),
      templateId: wireText(params.template_id),
      key: wireText(params.key),
      instanceId: wireText(params.instance_id),
      turnId: wireOptionalText(params.turn_id),
      outcome: wireOptionalText(params.outcome),
      text: typeof params.output === "string" ? params.output : null,
      error: wireOptionalText(params.error ?? params.detail),
      cursor: Number.isInteger(params.cursor) ? Number(params.cursor) : null,
      data: { ...params },
    });
  }
}
