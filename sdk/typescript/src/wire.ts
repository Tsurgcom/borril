import type { Readable } from "node:stream";

/** Newest daemon protocol this SDK speaks. */
export const PROTOCOL_VERSION = "0.19";
/** Oldest daemon protocol this SDK accepts. */
export const MIN_PROTOCOL_VERSION = "0.16";
/** Largest frame body, in bytes, either side may send. */
export const MAX_FRAME_BYTES = 16 * 1024 * 1024;
/** Milliseconds allowed for the rest of a frame once its first byte arrives. */
export const DEFAULT_FRAME_BODY_TIMEOUT_MS = 30_000;
/** JSON-RPC code: the frame was not valid JSON. */
export const RPC_PARSE_ERROR = -32700;
/** JSON-RPC code: the frame was not a valid request. */
export const RPC_INVALID_REQUEST = -32600;
/** JSON-RPC code: the daemon does not know the method. */
export const RPC_METHOD_NOT_FOUND = -32601;
/** JSON-RPC code: the parameters are missing or wrong. */
export const RPC_INVALID_PARAMS = -32602;
/** JSON-RPC code: the other side failed unexpectedly. */
export const RPC_INTERNAL_ERROR = -32603;
/** JSON-RPC code: the daemon refused or failed the request. */
export const RPC_SERVER_ERROR = -32000;
/** The user reached their daily spending limit. */
export const DAILY_SPEND_LIMIT_CODE = -32007;
/** The request needs a person to confirm it first. */
export const CONFIRMATION_REQUIRED_CODE = -32008;
/** The daemon is overloaded; retry later. */
export const OVERLOADED_CODE = -32009;
/** An idempotency key was used again with a different request. */
export const IDEMPOTENCY_CONFLICT_CODE = -32010;
/** The interaction was already answered. */
export const ALREADY_ANSWERED_CODE = -32011;
/** The interaction is not waiting for an answer. */
export const INTERACTION_NOT_PENDING_CODE = -32012;
/** The connection's role may not call the method. */
export const ROLE_FORBIDDEN_CODE = -32013;
/** The request reaches outside the connection's scope. */
export const OUT_OF_SCOPE_CODE = -32014;
/** The event cursor is not valid. */
export const CURSOR_INVALID_CODE = -32015;
/** The event cursor points at events the daemon no longer keeps. */
export const CURSOR_EXPIRED_CODE = -32016;
/** Longest principal name, in characters. */
export const MAX_PRINCIPAL_CHARS = 256;

const HEADER_BYTES = 4;

/** The base class of every error Borril throws, except the built-in `TypeError`. */
export class BorrilError extends Error {
  override name = "BorrilError";
}

/** Thrown when an argument has the right type but a value Borril cannot accept. */
export class BorrilValueError extends BorrilError {
  override name = "BorrilValueError";
}

/** Thrown when something is refused for security or permission reasons. */
export class BorrilPermissionError extends BorrilError {
  override name = "BorrilPermissionError";
}

/** Thrown when an operation takes longer than it was allowed to. */
export class BorrilTimeoutError extends BorrilError {
  override name = "BorrilTimeoutError";
}

/** Thrown when a file, socket or program Borril needs does not exist. */
export class BorrilNotFoundError extends BorrilError {
  override name = "BorrilNotFoundError";
}

/** Thrown when a wire frame is malformed, too large, or truncated. */
export class WireError extends BorrilError {
  override name = "WireError";
}

/**
 * Receives the SDK's log messages.
 *
 * `console` satisfies it, and so do most logging libraries after a thin wrapper.
 */
export interface Logger {
  /** Logs detail that only helps while debugging. */
  debug(message: string, fields?: Record<string, unknown>): void;
  /** Logs something worth knowing that needs no action. */
  info(message: string, fields?: Record<string, unknown>): void;
  /** Logs a problem the SDK recovered from. */
  warn(message: string, fields?: Record<string, unknown>): void;
  /** Logs a failure. */
  error(message: string, fields?: Record<string, unknown>): void;
}

/** The logger used when none is given: warnings and errors go to stderr, the rest is dropped. */
export const defaultLogger: Logger = {
  debug() {},
  info() {},
  warn(message, fields) {
    if (fields === undefined) console.warn(message);
    else console.warn(message, fields);
  },
  error(message, fields) {
    if (fields === undefined) console.error(message);
    else console.error(message, fields);
  },
};

/**
 * Returns whether a value is a plain JSON object rather than an array or `null`.
 *
 * @internal
 */
export function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Reads a wire field as text; a missing or `null` one is `""`.
 *
 * @internal
 */
export function wireText(value: unknown): string {
  return value === undefined || value === null ? "" : String(value);
}

/**
 * Reads a wire field as text, or `null` when it is missing or `null`.
 *
 * @internal
 */
export function wireOptionalText(value: unknown): string | null {
  return value === undefined || value === null ? null : String(value);
}

/**
 * Reads a wire field as a whole number; a missing, `null` or unreadable one is `fallback`.
 *
 * @internal
 */
export function wireInt(value: unknown, fallback = 0): number {
  const number = value === undefined || value === null ? fallback : Math.trunc(Number(value));
  return Number.isNaN(number) ? fallback : number;
}

/**
 * Reads a wire field as a whole number, or `null` when it is missing, `null` or unreadable.
 *
 * @internal
 */
export function wireOptionalInt(value: unknown): number | null {
  if (value === undefined || value === null) return null;
  const number = Math.trunc(Number(value));
  return Number.isNaN(number) ? null : number;
}

function bodyLength(header: Buffer): number {
  const length = header.readUInt32BE(0);
  if (length === 0) throw new WireError("received empty zero-length frame");
  if (length > MAX_FRAME_BYTES) {
    throw new WireError(`frame length ${length} exceeds max ${MAX_FRAME_BYTES} bytes`);
  }
  return length;
}

const NO_BYTES = Buffer.alloc(0);

class FrameSource {
  readonly #reader: Readable;
  #bytes: Buffer = NO_BYTES;
  #offset = 0;
  #later: Buffer[] = [];
  #unread = 0;
  #length: number | null = null;
  #wake: (() => void) | null = null;
  #busy = false;

  constructor(reader: Readable) {
    this.#reader = reader;
    for (const event of ["readable", "end", "close", "error"]) {
      reader.on(event, () => this.#wakeUp());
    }
  }

  buffered(): Buffer | null {
    return this.#busy ? null : (this.#body() ?? (this.#pull() ? this.#body() : null));
  }

  async next(timeoutMs: number | null): Promise<Buffer | null> {
    if (this.#busy) throw new BorrilError("another read is already waiting on this stream");
    this.#busy = true;
    const reader = this.#reader;
    let timer: NodeJS.Timeout | undefined;
    let timedOut = false;
    try {
      while (true) {
        const body = this.#body();
        if (body !== null) return body;
        if (this.#pull()) continue;
        if (timedOut) throw new WireError("timed out reading frame body");
        if (reader.errored) throw reader.errored;
        const partial = this.#unread > 0 || this.#length !== null;
        if (reader.readableEnded || reader.destroyed) {
          if (!partial) return null;
          const part = this.#length === null ? "length header" : "body";
          throw new WireError(`unexpected EOF reading frame ${part}`);
        }
        if (partial && timeoutMs !== null) {
          timer ??= setTimeout(() => {
            timedOut = true;
            this.#wakeUp();
          }, timeoutMs);
        }
        await new Promise<void>((resolve) => {
          this.#wake = resolve;
        });
      }
    } finally {
      clearTimeout(timer);
      this.#busy = false;
      this.#wake = null;
    }
  }

  #body(): Buffer | null {
    if (this.#length === null) {
      const header = this.#take(HEADER_BYTES);
      if (header === null) return null;
      this.#length = bodyLength(header);
    }
    const body = this.#take(this.#length);
    if (body !== null) this.#length = null;
    return body;
  }

  #take(size: number): Buffer | null {
    if (this.#unread < size) return null;
    if (this.#bytes.length - this.#offset < size) {
      this.#bytes = Buffer.concat([this.#bytes.subarray(this.#offset), ...this.#later]);
      this.#offset = 0;
      this.#later = [];
    }
    const start = this.#offset;
    this.#offset += size;
    this.#unread -= size;
    return this.#bytes.subarray(start, this.#offset);
  }

  #pull(): boolean {
    const chunk: Buffer | null = this.#reader.read();
    if (chunk === null) return false;
    if (this.#unread === 0) {
      this.#bytes = chunk;
      this.#offset = 0;
    } else {
      this.#later.push(chunk);
    }
    this.#unread += chunk.length;
    return true;
  }

  #wakeUp(): void {
    const resolve = this.#wake;
    this.#wake = null;
    resolve?.();
  }
}

const sources = new WeakMap<Readable, FrameSource>();

function sourceOf(reader: Readable): FrameSource {
  let source = sources.get(reader);
  if (source === undefined) {
    source = new FrameSource(reader);
    sources.set(reader, source);
  }
  return source;
}

const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

function typeName(value: unknown): string {
  if (value === null) return "null";
  return Array.isArray(value) ? "array" : typeof value;
}

function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function decodeBody(body: Buffer): Record<string, unknown> {
  let payload: unknown;
  try {
    payload = JSON.parse(decoder.decode(body));
  } catch (error) {
    throw new WireError(`invalid frame body: ${messageOf(error)}`, { cause: error });
  }
  if (!isObject(payload)) {
    throw new WireError(`invalid frame body: expected a JSON object, got ${typeName(payload)}`);
  }
  return payload;
}

/**
 * Reads the next frame of a stream if all of it has already arrived.
 *
 * @param reader Byte stream that is read with {@link readFrame}.
 * @returns The decoded payload, or `null` when the frame is not complete yet or another read waits.
 * @throws {WireError} The length is zero or too large, or the body is not a UTF-8 JSON object.
 */
export function readBufferedFrame(reader: Readable): Record<string, unknown> | null {
  const body = sourceOf(reader).buffered();
  return body === null ? null : decodeBody(body);
}

/**
 * Reads one length-prefixed JSON frame from a stream.
 *
 * Bytes after the frame are kept for the next call. Read a stream only through this function and
 * {@link readBufferedFrame} once it has been passed here, and call it once at a time.
 *
 * @param reader Byte stream to read the frame header and body from.
 * @param options.bodyTimeoutMs Milliseconds allowed for the rest of the header and the body once
 *   the first byte arrives, or `null` to wait indefinitely. Defaults to 30 seconds.
 * @returns The decoded payload, or `null` on a clean end of stream before a header.
 * @throws {WireError} The stream ends mid-frame, reading the rest times out, the length is zero or
 *   too large, or the body is not a UTF-8 JSON object.
 */
export async function readFrame(
  reader: Readable,
  options: { bodyTimeoutMs?: number | null } = {},
): Promise<Record<string, unknown> | null> {
  const bodyTimeoutMs =
    options.bodyTimeoutMs === undefined ? DEFAULT_FRAME_BODY_TIMEOUT_MS : options.bodyTimeoutMs;
  const body = await sourceOf(reader).next(bodyTimeoutMs);
  return body === null ? null : decodeBody(body);
}

function rejectLoneSurrogate(value: string): void {
  if (!value.isWellFormed()) throw new RangeError("a string holds a lone surrogate");
}

function jsonForm(value: unknown): unknown {
  if (typeof value === "bigint") return String(value);
  if (value instanceof Set) return [...value];
  if (!(value instanceof Map)) return value;
  for (const key of value.keys()) {
    if (!["string", "number", "bigint", "boolean"].includes(typeof key)) {
      throw new TypeError(`a Map key must be a string, number or boolean, got ${typeName(key)}`);
    }
  }
  return Object.fromEntries(value);
}

function rejectUnsendable(value: unknown): void {
  if (typeof value === "string") {
    rejectLoneSurrogate(value);
  } else if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new RangeError(`out of range number: ${value}`);
  } else if (Array.isArray(value)) {
    for (const item of value) rejectUnsendable(item);
  } else if (isObject(value)) {
    if (typeof value.toJSON === "function") {
      rejectUnsendable(value.toJSON());
      return;
    }
    if (value instanceof Map || value instanceof Set) {
      rejectUnsendable(jsonForm(value));
      return;
    }
    for (const key of Object.keys(value)) {
      rejectLoneSurrogate(key);
      rejectUnsendable(value[key]);
    }
  }
}

/**
 * Encodes a payload as a length-prefixed compact JSON frame.
 *
 * Values are written as `JSON.stringify` writes them: fields that are `undefined` are left out, a
 * `Date` becomes an ISO 8601 string and a class instance an object of its own fields. Unlike there,
 * a `Map` becomes an object, a `Set` an array and a bigint a string.
 *
 * @param payload Object to send.
 * @returns The four-byte big-endian length followed by the UTF-8 JSON body.
 * @throws {WireError} The payload holds a value JSON cannot carry, such as `NaN`, an infinite
 *   number, a `Map` with objects as keys, a cycle or a lone surrogate, or the encoded body exceeds
 *   `MAX_FRAME_BYTES`.
 */
export function encodeFrame(payload: Record<string, unknown>): Buffer {
  let raw: string;
  try {
    raw = JSON.stringify(payload, (_key, value: unknown) => jsonForm(value));
    rejectUnsendable(payload);
  } catch (error) {
    throw new WireError(`payload cannot be sent as JSON: ${messageOf(error)}`, { cause: error });
  }
  const length = Buffer.byteLength(raw, "utf8");
  if (length > MAX_FRAME_BYTES) {
    throw new WireError(`outbound frame length ${length} exceeds max ${MAX_FRAME_BYTES} bytes`);
  }
  const frame = Buffer.allocUnsafe(HEADER_BYTES + length);
  frame.writeUInt32BE(length, 0);
  frame.write(raw, HEADER_BYTES, "utf8");
  return frame;
}
