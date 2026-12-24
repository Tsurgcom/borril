import { inspect } from "node:util";
import { type Duration, durationMs } from "./timekeeping.ts";
import { BorrilValueError, wireInt, wireText } from "./wire.ts";

/**
 * What the holder of a client token may do: `"read"` the conversation, `"send"` messages and answer
 * questions, or `"approve"` and reject tool calls.
 */
export type ClientPermission = "read" | "send" | "approve";

/** What the holder of a client token may see besides messages. */
export type ClientDetail = "tools" | "reasoning";

/** What a new client token allows. */
export interface ClientTokenOptions {
  /** What the client may do. Defaults to `["read", "send"]`. */
  allow?: readonly ClientPermission[] | null;
  /** What else the client may see. Defaults to nothing. */
  show?: readonly ClientDetail[] | null;
  /**
   * How long the token works, from one minute to 24 hours. A number is milliseconds. Defaults to 15
   * minutes.
   */
  ttl?: Duration | null;
  /**
   * Who holds the token, stored with what they send. Defaults to the principal of the request, or
   * the session key.
   */
  principal?: string | null;
  /** Facts to send as `hostTruth` with each of the client's messages, at most 16 KiB of JSON. */
  hostTruth?: Record<string, unknown> | null;
}

/**
 * Builds the wire fields that say what a new client token allows.
 *
 * @internal
 * @param options What the token allows.
 * @returns The given fields under their wire names.
 * @throws {BorrilValueError} `ttl` is negative.
 * @throws {TypeError} `allow` or `show` is not an array, or `ttl` is not a duration.
 */
export function clientTokenParams(options: ClientTokenOptions): Record<string, unknown> {
  const params: Record<string, unknown> = {};
  for (const name of ["allow", "show"] as const) {
    const names: unknown = options[name];
    if (names === undefined || names === null) continue;
    if (!Array.isArray(names)) throw new TypeError(`${name} must be an array of names`);
    params[name] = [...names];
  }
  if (options.ttl !== undefined && options.ttl !== null) {
    const ms = durationMs(options.ttl, "ttl");
    if (ms < 0) throw new BorrilValueError("ttl must not be negative");
    params.ttl_ms = ms;
  }
  if (options.principal !== undefined && options.principal !== null) {
    params.principal = options.principal;
  }
  if (options.hostTruth !== undefined && options.hostTruth !== null) {
    params.host_truth = options.hostTruth;
  }
  return params;
}

function names(value: unknown): string[] {
  return Array.isArray(value) ? value.map(String) : [];
}

/**
 * A new token that lets one user's client reach one session, and nothing else.
 *
 * The daemon keeps only a hash of it, so this object is the one place that has the token itself.
 * `console.log` leaves the token out; `JSON.stringify` writes it.
 */
export class ClientToken {
  /** The token to hand to the client. Treat it like a password. */
  readonly token: string;
  /**
   * Names the token in `Session.clientTokens` and revokes it with `Session.revokeClientTokens`.
   * Not a secret.
   */
  readonly tokenId: string;
  /** When the token stops working, in milliseconds since the Unix epoch. */
  readonly expiresAtMs: number;

  /**
   * Creates a token record.
   *
   * @param fields The record's fields, named as the properties are.
   */
  constructor(fields: { token: string; tokenId: string; expiresAtMs: number }) {
    this.token = fields.token;
    this.tokenId = fields.tokenId;
    this.expiresAtMs = fields.expiresAtMs;
  }

  /**
   * Builds a `ClientToken` from the daemon's wire object.
   *
   * @param raw The reply from the daemon.
   * @returns The parsed token.
   */
  static fromWire(raw: Readonly<Record<string, unknown>>): ClientToken {
    return new ClientToken({
      token: wireText(raw.token),
      tokenId: wireText(raw.token_id),
      expiresAtMs: wireInt(raw.expires_at_ms),
    });
  }

  /**
   * Returns what the client needs, so a web route can reply with the token directly.
   *
   * @returns An object with `token` and `expires_at_ms`.
   */
  toJSON(): { token: string; expires_at_ms: number } {
    return { token: this.token, expires_at_ms: this.expiresAtMs };
  }

  /** @internal */
  [inspect.custom](): string {
    return `ClientToken(${inspect(this.tokenId)}, expiresAtMs: ${this.expiresAtMs})`;
  }
}

/** A client token that still works, without the token itself. */
export class ClientTokenInfo {
  /** ID of the token. */
  readonly tokenId: string;
  /** Who holds the token. */
  readonly principal: string;
  /** What the client may do: `"read"`, `"send"`, `"approve"`. */
  readonly allow: readonly string[];
  /** What else the client may see: `"tools"`, `"reasoning"`. */
  readonly show: readonly string[];
  /** When it was issued, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
  /** When it stops working, in milliseconds since the Unix epoch. */
  readonly expiresAtMs: number;

  /**
   * Creates a token description.
   *
   * @param fields The record's fields, named as the properties are.
   */
  constructor(fields: {
    tokenId: string;
    principal: string;
    allow: readonly string[];
    show: readonly string[];
    createdAtMs: number;
    expiresAtMs: number;
  }) {
    this.tokenId = fields.tokenId;
    this.principal = fields.principal;
    this.allow = fields.allow;
    this.show = fields.show;
    this.createdAtMs = fields.createdAtMs;
    this.expiresAtMs = fields.expiresAtMs;
  }

  /**
   * Builds a `ClientTokenInfo` from the daemon's wire object.
   *
   * @param raw One entry of the daemon's list.
   * @returns The parsed description.
   */
  static fromWire(raw: Readonly<Record<string, unknown>>): ClientTokenInfo {
    return new ClientTokenInfo({
      tokenId: wireText(raw.token_id),
      principal: wireText(raw.principal),
      allow: names(raw.allow),
      show: names(raw.show),
      createdAtMs: wireInt(raw.created_at_ms),
      expiresAtMs: wireInt(raw.expires_at_ms),
    });
  }
}
