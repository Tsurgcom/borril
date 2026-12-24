/**
 * Gateway operations, each scoped to the authenticated principal that calls it.
 *
 * A framework-free reference gateway between a web backend and `borrild`.
 * `Gateway` maps an authenticated principal to its own session and exposes
 * send, follow, pending, answer and cancel. `http.ts` serves those as JSON
 * routes and a server-sent event stream with `node:http`. Neither uses anything
 * but the names `borril` exports.
 */

import { createHash } from "node:crypto";
import {
  ALREADY_ANSWERED_CODE,
  BorrilClient,
  BorrilConnectionLost,
  type BorrilEvent,
  BorrilRpcError,
  type CancelResult,
  CURSOR_EXPIRED_CODE,
  CURSOR_INVALID_CODE,
  IDEMPOTENCY_CONFLICT_CODE,
  INTERACTION_NOT_PENDING_CODE,
  OUT_OF_SCOPE_CODE,
  OVERLOADED_CODE,
  ResumeDecision,
  RPC_INVALID_PARAMS,
} from "borril";

/** An end user the web backend has already authenticated. */
export interface Principal {
  /** The backend's stable id for the user. */
  readonly userId: string;
}

/** A gateway operation failed in a way the HTTP layer can report. */
export class GatewayError extends Error {
  /** HTTP status to answer with. */
  readonly status: number = 502;
  /** Short machine-readable reason. */
  readonly reason: string = "upstream";
}

/** The request is malformed. */
export class BadRequest extends GatewayError {
  override readonly status = 400;
  override readonly reason = "bad_request";
}

/** The request conflicts with the session's state. */
export class Conflict extends GatewayError {
  override readonly status = 409;
  override readonly reason = "conflict";
}

/** A follow cursor points past anything the session has stored. */
export class CursorInvalid extends GatewayError {
  override readonly status = 409;
  override readonly reason = "cursor_invalid";
}

/**
 * A follow cursor points into events that are gone, such as those of an erased
 * session; resync from history.
 */
export class CursorExpired extends GatewayError {
  override readonly status = 409;
  override readonly reason = "cursor_expired";
}

/** The daemon connection dropped and could not be restored in time. */
export class ConnectionLost extends GatewayError {
  override readonly status = 503;
  override readonly reason = "connection_lost";
}

/** The daemon refused the request because the connection is saturated. */
export class Overloaded extends GatewayError {
  override readonly status = 503;
  override readonly reason = "overloaded";
}

/** The turn a message started. */
export interface SendResult {
  /** The daemon's turn id; the same for a replayed idempotency key. */
  readonly turnId: string;
}

/** One event of the principal's session. */
export interface GatewayEvent {
  /** Durable position to resume after, or `null` for a live-only event. */
  readonly seq: number | null;
  /** The event type, such as `"turn.completed"`. */
  readonly type: string;
  /** The turn the event belongs to. */
  readonly turnId: string;
  /** The event's fields as the daemon sent them. */
  readonly data: Readonly<Record<string, unknown>>;
}

/** A question the principal's session is waiting on. */
export interface PendingApproval {
  /** Id to answer it with. */
  readonly interactionId: string;
  /** Interaction kind, such as `"tool_approval"`. */
  readonly kind: string;
  /** Text to show the user. */
  readonly prompt: string;
  /** The tool waiting for approval, if any. */
  readonly toolName: string | null;
  /** The tool call's arguments, if any. */
  readonly args: Readonly<Record<string, unknown>>;
}

/** An answer the daemon applied to an approval. */
export interface Answer {
  /** The interaction answered. */
  readonly interactionId: string;
  /** Whether it was approved. */
  readonly approved: boolean;
  /** The resumed turn. */
  readonly turnId: string;
  /** Whether this was a retry of an answer already applied. */
  readonly replayed: boolean;
}

/** Options of a {@link Gateway}. */
export interface GatewayOptions {
  /** The daemon's Unix socket. */
  readonly socket: string | URL;
  /** The agent's name, the template id the host registered. */
  readonly agent: string;
  /** The agent's input port. Defaults to `"chat"`. */
  readonly port?: string;
  /**
   * The connection's label, shown with the principal as the `by` of what this
   * gateway sends. Defaults to `"gateway"`.
   */
  readonly label?: string;
  /** Milliseconds to wait for each daemon reply. Defaults to 10 seconds. */
  readonly rpcTimeoutMs?: number;
  /**
   * Milliseconds to keep reconnecting after the daemon restarts before a request
   * fails with {@link ConnectionLost}. Defaults to 30 seconds.
   */
  readonly reconnectTimeoutMs?: number;
}

const CONFLICT_CODES: ReadonlySet<number> = new Set([
  IDEMPOTENCY_CONFLICT_CODE,
  ALREADY_ANSWERED_CODE,
  INTERACTION_NOT_PENDING_CODE,
  OUT_OF_SCOPE_CODE,
]);

function translate(error: unknown): unknown {
  if (error instanceof BorrilConnectionLost) {
    return new ConnectionLost(`daemon connection lost: ${error.message}`, { cause: error });
  }
  if (!(error instanceof BorrilRpcError)) return error;
  const { code, message } = error;
  const options = { cause: error };
  if (code === CURSOR_INVALID_CODE) return new CursorInvalid(message, options);
  if (code === CURSOR_EXPIRED_CODE) return new CursorExpired(message, options);
  if (code === OVERLOADED_CODE) return new Overloaded(message, options);
  if (CONFLICT_CODES.has(code)) return new Conflict(message, options);
  if (code === RPC_INVALID_PARAMS) return new BadRequest(message, options);
  return new GatewayError(message, options);
}

function record(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function gatewayEvent(event: BorrilEvent): GatewayEvent {
  if (event.type === "instance.subscribed") {
    const active = event.data.active_turn;
    return {
      seq: null,
      type: "subscribed",
      turnId: event.turnId,
      data: active ? { active_turn: active } : {},
    };
  }
  return { seq: event.eventSeq, type: event.type, turnId: event.turnId, data: { ...event.data } };
}

/**
 * Serves one agent's sessions to authenticated end users.
 *
 * Each principal has exactly one session, whose key the gateway derives from the
 * principal alone. The gateway connects to `borrild` with the `client` role,
 * scoped to the `u-` keys it derives, so a separate host process must have
 * registered the agent. Every request names the principal it acts for, and the
 * daemon stores it with the messages and answers it sends.
 */
export class Gateway {
  /** The agent's name. */
  readonly agent: string;
  /** The agent's input port. */
  readonly port: string;
  /** The gateway's daemon connection. */
  readonly client: BorrilClient;

  /** @param options The daemon's socket, the agent and the connection's limits. */
  constructor(options: GatewayOptions) {
    this.agent = options.agent;
    this.port = options.port ?? "chat";
    this.client = BorrilClient.connectUds(options.socket, {
      hostId: "gateway",
      role: "client",
      label: options.label ?? "gateway",
      reconnectTimeoutMs: options.reconnectTimeoutMs ?? 30_000,
      rpcTimeoutMs: options.rpcTimeoutMs ?? 10_000,
      scope: { keyPrefix: "u-" },
    });
  }

  /** Connects to the daemon. */
  async start(): Promise<void> {
    await this.client.connect();
  }

  /** Closes the daemon connection. */
  async close(): Promise<void> {
    await this.client.close();
  }

  /** Closes the daemon connection when an `await using` block ends. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /**
   * Returns the instance id of the principal's only session.
   *
   * @param principal The authenticated user.
   * @returns `agent:key`, with a key that encodes the user id so no user id can
   *   name another user's session.
   * @throws {BadRequest} The user id is empty.
   */
  instanceFor(principal: Principal): string {
    if (!principal.userId) throw new BadRequest("empty principal");
    const digest = createHash("sha256").update(principal.userId, "utf8").digest("hex");
    return `${this.agent}:u-${digest.slice(0, 40)}`;
  }

  async #call<T>(principal: Principal, op: (client: BorrilClient) => Promise<T>): Promise<T> {
    try {
      return await op(this.client.actingAs(principal.userId));
    } catch (error) {
      throw translate(error);
    }
  }

  /**
   * Starts a turn in the principal's session.
   *
   * @param principal The authenticated user.
   * @param text The user's message.
   * @param idempotencyKey The client's key for this message; a retry with the
   *   same key returns the same turn.
   * @returns The started turn.
   * @throws {BadRequest} The key or text is empty.
   * @throws {Conflict} The key was used for a different message.
   * @throws {Overloaded} The daemon connection is saturated.
   */
  async send(principal: Principal, text: string, idempotencyKey: string): Promise<SendResult> {
    if (!idempotencyKey || !text) throw new BadRequest("text and idempotency_key are required");
    const instance = this.instanceFor(principal);
    const turnId = await this.#call(principal, (client) =>
      client.dispatch(instance, this.port, text, { idempotencyKey }),
    );
    return { turnId };
  }

  /**
   * Returns the principal's durable events after a cursor.
   *
   * @param principal The authenticated user.
   * @param cursor The last position the caller has seen.
   * @param limit Most events to return.
   * @returns The events and the cursor to pass next.
   * @throws {CursorInvalid} The cursor is past anything stored.
   * @throws {CursorExpired} The cursor points into events that are gone.
   */
  async events(
    principal: Principal,
    cursor = 0,
    limit = 100,
  ): Promise<{ events: GatewayEvent[]; cursor: number }> {
    const instance = this.instanceFor(principal);
    const page = await this.#call(principal, (client) =>
      client.eventsSince(instance, { afterSeq: cursor, limit }),
    );
    const events = page.events.map((stored) => ({
      seq: stored.eventSeq,
      type: stored.type,
      turnId: stored.turnId,
      data: stored.data,
    }));
    return { events, cursor: page.nextCursor || cursor };
  }

  /**
   * Yields the principal's stored events after a cursor, then live ones.
   *
   * First comes a `subscribed` event once the daemon has accepted the cursor,
   * whose data holds `active_turn`, the turn running now, when one is. Then
   * comes each event; durable ones carry `seq` and come in `seq` order, once
   * each. When the gateway's own connection to the daemon was restored, another
   * `subscribed` event replaces the text shown so far.
   *
   * @param principal The authenticated user.
   * @param cursor The last durable position the caller has seen.
   * @param options.signal Unsubscribes and ends the stream when it aborts, also
   *   while it waits for an event.
   * @throws {CursorInvalid} The cursor is past anything stored.
   * @throws {CursorExpired} The cursor points into events that are gone.
   */
  async *follow(
    principal: Principal,
    cursor = 0,
    options: { signal?: AbortSignal } = {},
  ): AsyncGenerator<GatewayEvent, void, undefined> {
    const { signal } = options;
    const stream = this.client.subscribeStream(this.instanceFor(principal), {
      afterSeq: cursor,
      idleTimeoutMs: null,
      snapshot: true,
      signal,
    });
    try {
      for await (const event of stream) yield gatewayEvent(event);
    } catch (error) {
      if (signal?.aborted) return;
      throw translate(error);
    }
  }

  /**
   * Lists what the principal's session waits for a person to answer.
   *
   * @param principal The authenticated user.
   * @returns The pending approvals, empty when none.
   */
  async pending(principal: Principal): Promise<PendingApproval[]> {
    const key = this.instanceFor(principal).slice(this.agent.length + 1);
    const listed = await this.#call(principal, (client) =>
      client.listInstances({ templateId: this.agent, lifecycle: "suspended", key }),
    );
    return listed.flatMap(({ suspendedInteraction }) => {
      if (!suspendedInteraction) return [];
      const { interactionId, kind, prompt } = suspendedInteraction;
      const payload = record(suspendedInteraction.payload);
      return [
        {
          interactionId,
          kind,
          prompt,
          toolName: typeof payload.tool_name === "string" ? payload.tool_name : null,
          args: { ...record(payload.args) },
        },
      ];
    });
  }

  /**
   * Approves or rejects one of the principal's pending approvals.
   *
   * The daemon stores the answer with the principal that gave it.
   *
   * @param principal The authenticated user answering.
   * @param interactionId The approval to answer.
   * @param approve `true` to approve, `false` to reject.
   * @param options.reason Why it was rejected, shown to the model.
   * @param options.idempotencyKey The client's key for this answer; a retry with
   *   the same key returns the applied answer again.
   * @returns The applied answer.
   * @throws {Conflict} The approval is not pending in this principal's session,
   *   because it is stale, already answered or someone else's.
   */
  async answer(
    principal: Principal,
    interactionId: string,
    approve: boolean,
    options: { reason?: string | null; idempotencyKey?: string | null } = {},
  ): Promise<Answer> {
    const instance = this.instanceFor(principal);
    const decision = approve
      ? ResumeDecision.approve()
      : ResumeDecision.reject(options.reason || "rejected");
    const applied = await this.#call(principal, (client) =>
      client.resume(instance, interactionId, decision, {
        idempotencyKey: options.idempotencyKey,
      }),
    );
    return {
      interactionId,
      approved: approve,
      turnId: applied.turnId,
      replayed: applied.replayed,
    };
  }

  /**
   * Cancels the principal's running turn, or one named turn.
   *
   * @param principal The authenticated user.
   * @param turnId Cancel only this turn: running, suspended or queued.
   * @returns Whether a turn was cancelled, and which.
   */
  async cancel(principal: Principal, turnId: string | null = null): Promise<CancelResult> {
    const instance = this.instanceFor(principal);
    return await this.#call(principal, (client) => client.cancel(instance, { turnId }));
  }
}
