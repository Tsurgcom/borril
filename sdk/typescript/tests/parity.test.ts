import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { type Exceptions, typescriptName } from "../scripts/parity.ts";

const CHECK = resolve(import.meta.dirname, "../scripts/check-parity.ts");

const PYTHON = `
from dataclasses import dataclass
from enum import Enum
from typing import Any, AsyncGenerator, Optional, TypedDict

LIMIT = 3


class Mode(str, Enum):
    ASK = "ask"
    AUTO = "auto"


class Usage(TypedDict):
    total_calls: int


@dataclass(frozen=True)
class Reply:
    turn_id: str
    text: str = ""
    _raw: Any = None

    @property
    def is_empty(self) -> bool:
        return not self.text

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "Reply":
        return cls(raw["turn_id"])


class Client:
    def __init__(self, socket: str, *, rpc_timeout: float = 30.0) -> None:
        self.socket = socket
        self._rpc_timeout = rpc_timeout

    async def fork(self, new_key: str, *, dry_run: bool = False) -> Reply:
        return Reply(new_key)

    async def watch(self, key: str) -> AsyncGenerator[Reply, None]:
        yield Reply(key)

    def _private(self) -> None:
        pass


def parse_reply(raw: Any) -> Optional[Reply]:
    return None
`;

const INIT = `
from .core import LIMIT, Client, Mode, Reply, Usage, parse_reply

__all__ = ["LIMIT", "Client", "Mode", "Reply", "Usage", "parse_reply"]
`;

const TYPESCRIPT = `
/** The limit. */
export const LIMIT = 3;
/** How to ask. */
export const Mode = { ASK: "ask", AUTO: "auto" } as const;
/** How to ask. */
export type Mode = (typeof Mode)[keyof typeof Mode];
/** Usage. */
export interface Usage {
  /** Calls. */
  readonly totalCalls: number;
}
/** What a reply is built from. */
export interface ReplyFields {
  /** The turn. */
  turnId: string;
  /** The text. */
  text?: string;
}
/** Options of a fork. */
export interface ForkOptions {
  /** Only report. */
  dryRun?: boolean;
}
/** A reply. */
export class Reply {
  /** The turn. */
  readonly turnId: string;
  /** The text. */
  readonly text: string;
  /** Creates a reply. */
  constructor(fields: ReplyFields) {
    this.turnId = fields.turnId;
    this.text = fields.text ?? "";
  }
  /** Whether it has no text. */
  get isEmpty(): boolean {
    return this.text === "";
  }
  /** Reads a reply. */
  static fromWire(raw: Record<string, unknown>): Reply {
    return new Reply({ turnId: String(raw.turn_id) });
  }
}
/** Options of a client. */
export interface ClientOptions {
  /** Milliseconds to wait. */
  rpcTimeoutMs?: number;
}
/** A client. */
export class Client {
  /** The socket. */
  readonly socket: string;
  /** Creates a client. */
  constructor(socket: string, options: ClientOptions = {}) {
    this.socket = socket + String(options.rpcTimeoutMs ?? "").slice(0, 0);
  }
  /**
   * Forks a session.
   *
   * @param key The new key.
   */
  async fork(key: string, options: ForkOptions = {}): Promise<Reply> {
    return new Reply({ turnId: options.dryRun ? "" : key });
  }
  /** Watches a session. */
  async *watch(key: string): AsyncGenerator<Reply> {
    yield new Reply({ turnId: key });
  }
}
/** Reads a reply. */
export function parseReply(raw: unknown): Reply | null {
  return raw === null ? null : new Reply({ turnId: "" });
}
`;

const NONE: Exceptions = { renamed: {}, omitted: {} };

function check(
  typescript: string,
  exceptions: Exceptions = NONE,
): { status: number; text: string } {
  const directory = mkdtempSync(join(tmpdir(), "borril-parity-"));
  try {
    const python = join(directory, "python");
    mkdirSync(python);
    writeFileSync(join(python, "__init__.py"), INIT);
    writeFileSync(join(python, "core.py"), PYTHON);
    writeFileSync(join(directory, "index.ts"), typescript);
    writeFileSync(join(directory, "exceptions.json"), JSON.stringify(exceptions));
    const done = spawnSync(
      process.execPath,
      [
        CHECK,
        ...["--python", python],
        ...["--entry", join(directory, "index.ts")],
        ...["--exceptions", join(directory, "exceptions.json")],
      ],
      { encoding: "utf8" },
    );
    return { status: done.status ?? -1, text: done.stdout + done.stderr };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

function change(from: string, to: string): string {
  assert.ok(TYPESCRIPT.includes(from), from);
  return TYPESCRIPT.replace(from, to);
}

test("names follow the TypeScript convention", () => {
  for (const [python, typescript] of [
    ["ask", "ask"],
    ["max_turn_spend_usd", "maxTurnSpendUsd"],
    ["pass_", "pass"],
    ["sha256", "sha256"],
    ["ASK_USER_TOOL", "ASK_USER_TOOL"],
    ["TurnStream", "TurnStream"],
  ] as const) {
    assert.equal(typescriptName(python), typescript);
  }
});

test("a complete port passes", () => {
  assert.deepEqual(check(TYPESCRIPT), {
    status: 0,
    text: "6 Python names have a TypeScript counterpart, with 0 listed exceptions\n",
  });
});

test("each kind of gap is reported", () => {
  const gaps: [string, string, RegExp][] = [
    ["export function parseReply", "export function parse", /parse_reply is missing/],
    ["LIMIT = 3", "LIMIT = 4", /LIMIT is 3 in Python but 4/],
    [', AUTO: "auto"', "", /Mode\.AUTO is missing/],
    ['AUTO: "auto"', 'AUTO: "automatic"', /Mode\.AUTO is "auto" in Python but "automatic"/],
    ["totalCalls", "calls", /Usage\.total_calls is missing; expected totalCalls/],
    ["get isEmpty()", "get empty()", /Reply\.is_empty is missing/],
    ["  /** The text. */\n  text?: string;\n", "", /Reply\(text\) is missing/],
    ["static fromWire", "static read", /Reply\.from_wire is missing/],
    ["static fromWire", "fromWire", /Reply\.from_wire is missing/],
    ["rpcTimeoutMs?", "rpcTimeout?", /Client\(rpc_timeout\) is missing; expected rpcTimeoutMs/],
    ["dryRun?: boolean", "dry?: boolean", /Client\.fork\(dry_run\) is missing/],
    ["/** The socket. */", "", /no doc comment\n {2}Client\.socket/],
    ["  /** Only report. */\n", "", /Client\.fork\(options\.dryRun\)/],
    ["AsyncGenerator<Reply>", "AsyncIterator<Reply>", /is an async generator in Python/],
  ];
  for (const [from, to, expected] of gaps) {
    const { status, text } = check(change(from, to));
    assert.equal(status, 1, `${from} -> ${to}\n${text}`);
    assert.match(text, expected);
  }
});

test("a listed exception is accepted, and a stale one is reported", () => {
  const renamed = change("export function parseReply", "export function readReply");
  const entry = { to: "readReply", reason: "a test" };
  assert.equal(check(renamed, { renamed: { parse_reply: entry }, omitted: {} }).status, 0);
  const omitted = { parse_reply: { reason: "a test" } };
  assert.equal(check(renamed, { renamed: {}, omitted }).status, 0);

  const stale = check(TYPESCRIPT, { renamed: { parse_reply: entry }, omitted: {} });
  assert.equal(stale.status, 1);
  assert.match(stale.text, /exceptions\n {2}parse_reply is listed as renamed to readReply, but/);
  const present = check(TYPESCRIPT, { renamed: {}, omitted });
  assert.match(present.text, /parse_reply is listed as omitted, but parseReply exists/);
  const unknown = check(TYPESCRIPT, { renamed: {}, omitted: { "Client.gone": { reason: "x" } } });
  assert.match(unknown.text, /Client\.gone is listed as an exception, but the check never/);
});
