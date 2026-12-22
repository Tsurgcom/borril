import { BorrilValueError, isObject, wireInt, wireText } from "./wire.ts";

function outcomeParts(
  outcome: Record<string, unknown> | null,
): [string | null, Record<string, unknown>] {
  const entries = outcome === null ? [] : Object.entries(outcome);
  const [entry] = entries;
  if (entry === undefined || entries.length !== 1) return [null, {}];
  const [kind, body] = entry;
  return [kind, isObject(body) ? body : {}];
}

function subagentId(data: Record<string, unknown>): string {
  if (data.subagent_id === undefined) {
    throw new BorrilValueError("the daemon sent a subagent without a subagent_id");
  }
  return wireText(data.subagent_id);
}

/**
 * How one run of a subagent ended.
 *
 * A stopped subagent keeps its history, so resume it with `Session.resumeSubagent` instead of
 * spawning a new one.
 */
export class SubagentResult {
  /** Stable subagent ID, used to resume, stop or discard it. */
  readonly id: string;
  /** Template the subagent runs. */
  readonly templateId: string;
  /**
   * `"running"`, `"waiting"` (for an approval), `"stopped"` (interrupted, work kept),
   * `"completed"` or `"failed"`.
   */
  readonly status: string;
  /**
   * The run's outcome as the daemon sent it, keyed by `Completed`, `Failed`, `GateFailed` or
   * `Suspended`, or `null` before the first run ends.
   */
  readonly outcome: Record<string, unknown> | null;

  /**
   * Creates a result.
   *
   * @param fields The result's fields, named as the properties are.
   */
  constructor(fields: {
    id: string;
    templateId: string;
    status: string;
    outcome?: Record<string, unknown> | null;
  }) {
    this.id = fields.id;
    this.templateId = fields.templateId;
    this.status = fields.status;
    this.outcome = fields.outcome ?? null;
  }

  /** The reply of a completed run, or `null`. */
  get output(): unknown {
    const [kind, body] = outcomeParts(this.outcome);
    return kind === "Completed" ? (body.output ?? null) : null;
  }

  /** Why a failed or stopped run ended, or `null`. */
  get error(): string | null {
    const [kind, body] = outcomeParts(this.outcome);
    if (kind === "Failed") return wireText(body.detail);
    if (kind === "GateFailed") return wireText(body.diagnostics);
    return null;
  }

  /** The approval a waiting subagent asks for, as the daemon stores it, or `null`. */
  get interaction(): Record<string, unknown> | null {
    const [kind, body] = outcomeParts(this.outcome);
    return kind === "Suspended" && isObject(body.interaction) ? body.interaction : null;
  }

  /**
   * Builds a result from the daemon's `subagent.resume` reply.
   *
   * @param data The reply object.
   * @returns The parsed result.
   * @throws {BorrilValueError} The object has no `subagent_id`.
   */
  static fromWire(data: Record<string, unknown>): SubagentResult {
    return new SubagentResult({
      id: subagentId(data),
      templateId: wireText(data.template_id),
      status: wireText(data.status),
      outcome: isObject(data.outcome) ? data.outcome : null,
    });
  }
}

/**
 * A durable subagent that an agent spawned, with its task and latest outcome.
 *
 * Subagents persist like sessions. Stopping one, by cancelling its parent's turn, with
 * `Session.stopSubagent` or by restarting the daemon, keeps its history, and only
 * `Session.discardSubagent` deletes it.
 */
export class Subagent extends SubagentResult {
  /** The brief the parent gave it. */
  readonly task: unknown;
  /** Instance that spawned it, as `templateId:key`. */
  readonly parentId: string;
  /** How deep it sits below the session, starting at 1. */
  readonly depth: number;
  /** How many times it has run. */
  readonly runs: number;
  /** When it was spawned, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
  /** When its status last changed, in milliseconds since the Unix epoch. */
  readonly updatedAtMs: number;

  /**
   * Creates a subagent record.
   *
   * @param fields The record's fields, named as the properties are.
   */
  constructor(fields: {
    id: string;
    templateId: string;
    status: string;
    outcome?: Record<string, unknown> | null;
    task?: unknown;
    parentId?: string;
    depth?: number;
    runs?: number;
    createdAtMs?: number;
    updatedAtMs?: number;
  }) {
    super(fields);
    this.task = fields.task ?? null;
    this.parentId = fields.parentId ?? "";
    this.depth = fields.depth ?? 1;
    this.runs = fields.runs ?? 0;
    this.createdAtMs = fields.createdAtMs ?? 0;
    this.updatedAtMs = fields.updatedAtMs ?? 0;
  }

  /** The subagent's own instance ID, as `templateId:subagentId`. */
  get instanceId(): string {
    return `${this.templateId}:${this.id}`;
  }

  /**
   * Builds a subagent from a record in the daemon's `subagent.list` reply.
   *
   * @param data One record from the reply.
   * @returns The parsed subagent.
   * @throws {BorrilValueError} The record has no `subagent_id`.
   */
  static override fromWire(data: Record<string, unknown>): Subagent {
    return new Subagent({
      id: subagentId(data),
      templateId: wireText(data.template_id),
      status: wireText(data.status),
      outcome: isObject(data.outcome) ? data.outcome : null,
      task: data.task,
      parentId: wireText(data.parent_id),
      depth: wireInt(data.depth, 1),
      runs: wireInt(data.runs),
      createdAtMs: wireInt(data.created_at_ms),
      updatedAtMs: wireInt(data.updated_at_ms),
    });
  }
}
