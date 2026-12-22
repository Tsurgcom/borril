/**
 * Serves a `Gateway` as JSON routes and server-sent events with `node:http`.
 *
 * Routes, each answered only for an authenticated principal:
 *
 *     POST /v1/messages              {"text", "idempotency_key"} -> {"turn_id"}
 *     GET  /v1/events?cursor=N       durable events after N, as JSON
 *     GET  /v1/events/stream         SSE; resumes after Last-Event-ID or ?cursor
 *     GET  /v1/approvals             pending approvals
 *     POST /v1/approvals/{id}        {"approve", "reason", "idempotency_key"}
 *                                    -> the applied answer
 *     POST /v1/cancel                {"turn_id"} -> {"cancelled", "turn_id"}
 *
 *     const gateway = new Gateway({ socket, agent: "shop" });
 *     await gateway.start();
 *     createServer(gatewayListener(gateway, authenticate)).listen(8080);
 *
 * Without an authenticator it refuses every request.
 */

import type { IncomingHttpHeaders, IncomingMessage, ServerResponse } from "node:http";
import {
  BadRequest,
  type Gateway,
  GatewayError,
  type GatewayEvent,
  type Principal,
} from "./core.ts";

const MAX_BODY_BYTES = 1024 * 1024;

/** Turns a request's headers into a principal, or `null` to refuse the request. */
export type Authenticator = (
  headers: IncomingHttpHeaders,
) => Principal | null | Promise<Principal | null>;

class BodyTooLarge extends GatewayError {
  override readonly status = 413;
  override readonly reason = "too_large";
}

type Fields = Record<string, unknown>;

/**
 * Authenticates nobody, so a gateway without an authenticator fails closed.
 *
 * @returns Always `null`.
 */
export function denyAll(): null {
  return null;
}

/**
 * Creates a request listener for `node:http` that serves a gateway.
 *
 * @param gateway The gateway the routes call; start it before you listen.
 * @param authenticate Turns request headers into a principal, or `null` to
 *   refuse the request. Defaults to {@link denyAll}. One that throws refuses the
 *   request too.
 * @returns A listener for `createServer`. Its promise settles when the response
 *   has ended, and never rejects.
 */
export function gatewayListener(
  gateway: Gateway,
  authenticate: Authenticator = denyAll,
): (request: IncomingMessage, response: ServerResponse) => Promise<void> {
  return async (request, response) => {
    response.on("error", () => {});
    try {
      const principal = await authenticate(request.headers);
      if (!principal) {
        sendJson(response, 401, { error: "unauthenticated" });
        return;
      }
      await route(gateway, principal, request, response);
    } catch (error) {
      if (response.headersSent) {
        response.destroy();
      } else if (error instanceof GatewayError) {
        sendJson(response, error.status, { error: error.reason, detail: error.message });
      } else {
        console.error("gateway request failed", error);
        sendJson(response, 500, { error: "internal" });
      }
    }
  };
}

async function route(
  gateway: Gateway,
  who: Principal,
  request: IncomingMessage,
  response: ServerResponse,
): Promise<void> {
  const [path = "", ...rest] = (request.url ?? "").split("?");
  const query = new URLSearchParams(rest.join("?"));
  const key = header(request, "idempotency-key");
  const target = `${request.method} ${path}`;
  if (target === "POST /v1/messages") {
    const body = await readBody(request);
    const sent = await gateway.send(who, text(body.text), key || text(body.idempotency_key));
    sendJson(response, 202, { turn_id: sent.turnId });
  } else if (target === "GET /v1/events") {
    const page = await gateway.events(who, parseCursor(query.get("cursor")));
    sendJson(response, 200, { events: page.events.map(eventFields), cursor: page.cursor });
  } else if (target === "GET /v1/events/stream") {
    const last = header(request, "last-event-id") || query.get("cursor");
    await streamEvents(gateway, who, parseCursor(last), response);
  } else if (target === "GET /v1/approvals") {
    const approvals = (await gateway.pending(who)).map((pending) => ({
      interaction_id: pending.interactionId,
      kind: pending.kind,
      prompt: pending.prompt,
      tool_name: pending.toolName,
      args: pending.args,
    }));
    sendJson(response, 200, { approvals });
  } else if (request.method === "POST" && path.startsWith("/v1/approvals/")) {
    const body = await readBody(request);
    const { approve = false, reason } = body;
    if (typeof approve !== "boolean") throw new BadRequest("approve must be true or false");
    const interactionId = decodePath(path.slice("/v1/approvals/".length));
    const answer = await gateway.answer(who, interactionId, approve, {
      reason: reason === undefined || reason === null ? null : text(reason),
      idempotencyKey: key || text(body.idempotency_key) || null,
    });
    sendJson(response, 200, {
      interaction_id: answer.interactionId,
      approved: answer.approved,
      turn_id: answer.turnId,
      replayed: answer.replayed,
    });
  } else if (target === "POST /v1/cancel") {
    const body = await readBody(request);
    const result = await gateway.cancel(who, text(body.turn_id) || null);
    sendJson(response, 200, { cancelled: result.cancelled, turn_id: result.turnId });
  } else {
    sendJson(response, 404, { error: "not_found" });
  }
}

async function streamEvents(
  gateway: Gateway,
  who: Principal,
  cursor: number,
  response: ServerResponse,
): Promise<void> {
  const gone = new AbortController();
  response.on("close", () => gone.abort());
  if (response.destroyed) return;
  const events = gateway.follow(who, cursor, { signal: gone.signal });
  try {
    const opened = await events.next();
    if (opened.done || gone.signal.aborted) return;
    response.writeHead(200, {
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
    });
    response.flushHeaders();
    if (Object.keys(opened.value.data).length > 0) response.write(sseFrame(opened.value));
    for await (const event of events) {
      if (!response.write(sseFrame(event))) await drained(response, gone.signal);
    }
  } catch (error) {
    if (!response.headersSent || !(error instanceof GatewayError)) throw error;
  } finally {
    await events.return();
  }
  response.end();
}

function drained(response: ServerResponse, gone: AbortSignal): Promise<void> {
  if (gone.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const finish = () => {
      response.off("drain", finish);
      gone.removeEventListener("abort", finish);
      resolve();
    };
    response.once("drain", finish);
    gone.addEventListener("abort", finish, { once: true });
  });
}

function eventFields(event: GatewayEvent): Fields {
  return { seq: event.seq, type: event.type, turn_id: event.turnId, data: event.data };
}

function sseFrame(event: GatewayEvent): string {
  const id = event.seq === null ? "" : `id: ${event.seq}\n`;
  const data = JSON.stringify({ turn_id: event.turnId, ...event.data });
  return `${id}event: ${event.type}\ndata: ${data}\n\n`;
}

function header(request: IncomingMessage, name: string): string {
  const value = request.headers[name];
  return (Array.isArray(value) ? value[0] : value) ?? "";
}

function text(value: unknown): string {
  if (value === undefined || value === null) return "";
  return typeof value === "string" ? value : JSON.stringify(value);
}

function decodePath(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    throw new BadRequest("the path is not valid percent-encoding");
  }
}

function parseCursor(value: string | null): number {
  if (!value) return 0;
  const cursor = Number(value);
  if (!/^\s*[+-]?\d+\s*$/.test(value) || !Number.isSafeInteger(cursor)) {
    throw new BadRequest(`cursor ${JSON.stringify(value)} is not an integer`);
  }
  return cursor;
}

async function readBody(request: IncomingMessage): Promise<Fields> {
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of request.iterator({ destroyOnReturn: false })) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) throw new BodyTooLarge(`body is over ${MAX_BODY_BYTES} bytes`);
    chunks.push(chunk);
  }
  if (size === 0) return {};
  let data: unknown;
  try {
    data = JSON.parse(Buffer.concat(chunks).toString("utf8"));
  } catch {
    throw new BadRequest("body is not JSON");
  }
  if (typeof data !== "object" || data === null || Array.isArray(data)) {
    throw new BadRequest("body must be a JSON object");
  }
  return data as Fields;
}

function sendJson(response: ServerResponse, status: number, payload: unknown): void {
  const body = JSON.stringify(payload);
  response.writeHead(status, {
    "content-type": "application/json",
    "content-length": Buffer.byteLength(body),
  });
  response.end(body);
}
