import { AsyncLocalStorage } from "node:async_hooks";
import { type ChildProcess, spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  accessSync,
  constants,
  existsSync,
  lstatSync,
  readFileSync,
  realpathSync,
  statSync,
} from "node:fs";
import { createRequire } from "node:module";
import { createConnection, isIP, type Socket } from "node:net";
import { delimiter, dirname, join, resolve as resolvePath } from "node:path";
import type { Readable, Writable } from "node:stream";
import { connect as tlsConnect } from "node:tls";
import { fileURLToPath } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { type Command, HANDLER_TOOL_PREFIX } from "./commands.ts";
import { isToolResult, type ToolResult } from "./events.ts";
import { type Limit, limitToWire, type MoneyLimit, usdToWire, wrapUpToWire } from "./limits.ts";
import { type MethodOptionNames, type OptionNames, refuseUnknownOptions } from "./options.ts";
import {
  isPlugin,
  isWasmPlugin,
  type McpServer,
  type Plugin,
  reloadEntry,
  WasmPlugin,
} from "./plugins.ts";
import { ProactiveEvent } from "./proactive.ts";
import { type PromptChoice, promptToWire } from "./prompts.ts";
import { Reply } from "./replies.ts";
import { isFile, pathString, type Skill } from "./skills.ts";
import type { TimeSettings } from "./timekeeping.ts";
import {
  type AnyTool,
  type AnyToolDefinition,
  normalizeTool,
  type RawToolDefinition,
  runsSameFunction,
  type Tool,
  type ToolArgs,
  type ToolDefinition,
  type ToolOptions,
  type ToolParams,
  tool,
} from "./tools.ts";
import {
  BorrilConnectionLost,
  BorrilEvent,
  BorrilProtocolError,
  BorrilRpcError,
  GateContext,
  isContentPart,
  isGateResult,
  isNotebookConfig,
  isSuspendResult,
  type ModelPricing,
  type NotebookConfig,
  type OnSteerPolicy,
  type PermissionMode,
  type ProviderSpec,
  permissionMode,
  type ReasoningEffort,
  rpcError,
  StreamMode,
  type SuspendResult,
  type Template,
  ToolContext,
} from "./types.ts";
import {
  BorrilError,
  BorrilNotFoundError,
  BorrilPermissionError,
  BorrilTimeoutError,
  BorrilValueError,
  CURSOR_EXPIRED_CODE,
  CURSOR_INVALID_CODE,
  defaultLogger,
  encodeFrame,
  isObject,
  type Logger,
  MIN_PROTOCOL_VERSION,
  OVERLOADED_CODE,
  PROTOCOL_VERSION,
  RPC_INTERNAL_ERROR,
  RPC_METHOD_NOT_FOUND,
  RPC_SERVER_ERROR,
  readBufferedFrame,
  readFrame,
  WireError,
} from "./wire.ts";

type Wire = Record<string, unknown>;

/** The names of the hooks `client.hook` accepts. */
export const VALID_HOOK_NAMES: ReadonlySet<string> = new Set([
  "before_provider_request",
  "before_tool",
  "after_tool",
  "on_yield",
  "before_compact",
  "after_compact",
]);

const SESSION_GRANT_AND_UTILITY_PROTOCOL = "0.17";
const COMPACT_AT_PROTOCOL = "0.18";
const TOOL_RECEIPT_PROTOCOL = "0.19";
const MAX_UNCLAIMED_PROACTIVE = 1000;
const MAX_TOOL_ARGS_CACHED = 512;
const TOOL_ARGS_WAIT_MS = 50;
const STDERR_TAIL_LINES = 256;
const MAX_STDERR_LINE_BYTES = 64 * 1024;
const DEFAULT_OVERLOAD_RETRY_MS = 100;
const MAX_OVERLOAD_RETRY_MS = 5_000;
const MAX_OVERLOAD_RETRIES = 8;
const MAX_TIMER_MS = 2 ** 31 - 1;
const FLUSH_TIMEOUT_MS = 1_000;
const EXIT_TIMEOUT_MS = 3_000;
const TERMINATE_TIMEOUT_MS = 2_000;
const STARTUP_FAILURE_TIMEOUT_MS = 2_000;
const LAST_LOG_LINES_TIMEOUT_MS = 100;
const MIN_STREAM_QUEUE_SIZE = 16;
const FRAMES_PER_TURN = MIN_STREAM_QUEUE_SIZE;
const INSTALL_SCRIPT = "curl -fsSL https://borril.com/install.sh | sh";

const REPLY_METHODS: ReadonlySet<string> = new Set([
  "proactive.turn_finished",
  "proactive.turn_suspended",
  "schedule.turn_finished",
  "schedule.turn_suspended",
]);

const EPHEMERAL_EVENT_TYPES: ReadonlySet<string> = new Set([
  "stream.delta",
  "stream.reasoning_delta",
  "tool.args_delta",
  "tool.progress",
]);

const DAEMON_LOG_LEVELS: ReadonlyMap<string, keyof Logger> = new Map([
  ["TRACE", "debug"],
  ["DEBUG", "debug"],
  ["INFO", "info"],
  ["WARN", "warn"],
  ["ERROR", "error"],
]);

/** @internal */
export const principalStorage: AsyncLocalStorage<string | undefined> = new AsyncLocalStorage();

/** Receives each proactive event of a template's sessions. It may be async. */
export type ProactiveCallback = (event: ProactiveEvent) => unknown;

/** Receives the reply of each turn the host did not start. It may be async. */
export type ReplyCallback = (reply: Reply) => unknown;

/** The sessions a connection may reach: exactly these keys, or every key with this prefix. */
export type ConnectionScope = { readonly keys: readonly string[] } | { readonly keyPrefix: string };

/** Options of a `BorrilClient`. */
export interface ConnectionOptions {
  /**
   * Path of the daemon's Unix socket. Left out, the client uses `BORRIL_SOCKET`, then
   * `$XDG_RUNTIME_DIR/borril.sock`, then `/run/user/<uid>/borril.sock`, and on macOS
   * `/tmp/borril-<uid>/borril.sock`, when it connects.
   */
  socket?: string | URL | null;
  /**
   * Connect over TCP to a daemon started with `--listen`, as `HOST:PORT` or `tls://HOST:PORT` for
   * TLS, or `tcp://HOST:PORT` for plaintext to a loopback address only. `socket` is then ignored.
   */
  address?: string | null;
  /** With `address`, the token the daemon's TCP listener checks. Left out, `BORRIL_AUTH_TOKEN`. */
  authToken?: string | null;
  /**
   * With `address`, PEM file of the certificate authority that signed the daemon's certificate.
   * Left out, the system's authorities are trusted.
   */
  tlsCaFile?: string | URL | null;
  /** With `address`, the name the daemon's certificate must carry. Defaults to its host. */
  tlsServerName?: string | null;
  /** Name the client gives the daemon. Defaults to `"borril-ts"`. */
  hostId?: string;
  /**
   * `"host"`, `"client"` or `"observer"`. Left out, it is `"host"` when the client started its own
   * daemon or when tools, templates, hooks or other definitions were added to it, else
   * `"observer"`.
   */
  role?: "host" | "client" | "observer" | null;
  /**
   * Join as a host alongside an active host connection instead of failing the handshake. This
   * connection becomes the default host for callbacks; the earlier host keeps its role and its
   * registrations until it disconnects. With `pool`, the definitions this connection registers
   * replace the pool's, for a rolling deploy; only the first connection takes over, and reconnects
   * join the pool as it then is.
   */
  takeover?: boolean;
  /**
   * Join the host pool of this name as a host, beside the other worker processes of the same app.
   * The daemon sends each tool call, gate, hook and reply callback to one live member, the one with
   * the fewest calls in flight, and refuses a member whose tools, agents or hooks differ from the
   * pool's. The pool name is the connection's host name. Left out, the connection joins no pool.
   */
  pool?: string | null;
  /** Handle daemon requests one at a time, in order. */
  orderedRequests?: boolean;
  /** Notification names the daemon should not send to this client. */
  optOutNotifications?: readonly string[] | null;
  /**
   * Milliseconds to wait for each daemon reply, and for a TCP connection with its TLS handshake,
   * before throwing `BorrilTimeoutError`. Defaults to 30,000.
   */
  rpcTimeoutMs?: number;
  /**
   * Milliseconds a turn stream may stay silent before the client checks whether its turn is still
   * running or queued. `null` never checks. Defaults to 120,000.
   */
  streamIdleTimeoutMs?: number | null;
  /**
   * Number of queued events past which a slow subscriber skips text and argument deltas and tool
   * progress, reported by a `Gap`. Other events are always queued. Values below 16 are raised to
   * 16. Defaults to 512.
   */
  streamQueueSize?: number;
  /**
   * Reconnect after a lost socket. A host, or a client with subscribers or callbacks, reconnects
   * at once; any other client reconnects on its next request. A host registers its definitions
   * again on the new connection. Requests made meanwhile wait for the connection. When it cannot
   * be restored, they throw `BorrilConnectionLost`. Defaults to `false`.
   */
  autoReconnect?: boolean;
  /**
   * Most connection attempts per reconnect, or `null`, the default, to keep trying until
   * `reconnectTimeoutMs`. Values below 1 are raised to 1.
   */
  maxReconnectAttempts?: number | null;
  /** Milliseconds one reconnect keeps trying. Defaults to 30,000. */
  reconnectTimeoutMs?: number;
  /** The name other terminals see when this client answers an approval. */
  label?: string | null;
  /**
   * The uid the socket must belong to, for a daemon that runs as another user and lets this one
   * connect with `--allow-uid`. Left out, only the current effective uid is trusted.
   *
   * Node.js cannot ask the kernel which user runs the process behind a socket. Instead the client
   * checks the owner of the socket file before and after connecting, checks that it is still the
   * same socket, and refuses a socket in a directory where any user could replace it. It does not
   * check the directory's group: whoever can write there can replace the socket, so trust them too.
   */
  trustedDaemonUid?: number | null;
  /**
   * The sessions this connection may reach, `{ keys: [...] }` or `{ keyPrefix: "..." }`. The
   * daemon refuses requests that name a session outside it, and the client refuses to connect when
   * the daemon does not confirm it. Left out, the connection reaches every user's sessions.
   */
  scope?: ConnectionScope | null;
  /**
   * Receives the log messages of the SDK and of a daemon it started. Defaults to warnings and
   * errors on stderr.
   */
  logger?: Logger | null;
}

/** What the daemon answers when a client connects. */
export interface ConnectionHandshake {
  /** The protocol version both sides use on this connection. */
  readonly protocolVersion: string;
  /** Newest protocol version the daemon speaks. */
  readonly serverProtocolVersion: string;
  /** Oldest protocol version the daemon accepts. */
  readonly minProtocolVersion: string;
  /** The name this client gave the daemon. */
  readonly hostId: string;
  /** The role the daemon gave this connection. */
  readonly role: string;
  /** Number of this connection within the daemon. */
  readonly connId: number;
  /** Id of the running daemon process; it changes when the daemon restarts. */
  readonly daemonBootId: string;
  /** Id of the daemon's event store, or `null` when the store could not be read. */
  readonly eventLog: string | null;
  /** Work of an earlier daemon process this daemon cleaned up when it started. */
  readonly reapedOrphans: readonly string[];
  /** Most requests the daemon handles at once for this connection, or `null` when it sets none. */
  readonly maxInflightRequests: number | null;
  /** What the daemon supports, by the daemon's own names. */
  readonly capabilities: Readonly<Record<string, unknown>>;
  /** The reply as the daemon sent it. */
  readonly raw: Readonly<Record<string, unknown>>;
}

/** The daemon's reply to registering a provider. */
export interface ProviderRegistration {
  /** Whether the provider was registered. */
  readonly ok: boolean;
  /** The provider's id. */
  readonly id: string;
  /** The provider's kind, such as `"anthropic"`. */
  readonly kind: string;
}

/** The daemon's reply to registering model prices. */
export interface PricingRegistration {
  /** Whether the prices were registered. */
  readonly ok: boolean;
  /** The pattern the prices apply to. */
  readonly modelPattern: string;
}

/** The daemon's reply to registering a skill. */
export interface SkillRegistration {
  /** Whether the skill was registered. */
  readonly ok: boolean;
  /** The skill's name. */
  readonly id: string;
  /** SHA-256 of the skill's instructions. */
  readonly sha256: string;
  /** Digest of the whole version, its resources included. */
  readonly digest: string;
  /** Whether this became a new version. */
  readonly changed: boolean;
}

/** The daemon's reply to registering a tool. */
export interface ToolRegistration {
  /** Whether the tool was registered. */
  readonly ok: boolean;
  /** The tool's name. */
  readonly name: string;
}

/** The daemon's reply to registering a plugin. */
export interface PluginRegistration {
  /** Whether the plugin was registered. */
  readonly ok: boolean;
  /** The plugin's name. */
  readonly name: string;
  /** Whether this became a new version. */
  readonly changed: boolean;
}

/** The daemon's reply to registering an MCP server. */
export interface McpServerRegistration {
  /** Whether the server was registered. */
  readonly ok: boolean;
  /** The server's name. */
  readonly id: string;
  /** False when the same settings were already registered. */
  readonly changed: boolean;
  /** The qualified tool names, when the daemon connected to the server, else `null`. */
  readonly tools: readonly string[] | null;
}

/** The daemon's reply to registering a template. */
export interface TemplateRegistration {
  /** Whether the template was registered. */
  readonly ok: boolean;
  /** The template's id. */
  readonly id: string;
}

/** The daemon's reply to registering a template from a model and a list of tools. */
export interface SimpleTemplateRegistration extends TemplateRegistration {
  /** The template's input port. */
  readonly portId: string;
  /** Provider of the template's model. */
  readonly provider: string;
  /** The template's model, without its provider. */
  readonly model: string;
}

/** The daemon's reply to registering hooks. */
export interface HooksRegistration {
  /** Whether the hooks were registered. */
  readonly ok: boolean;
  /** The enabled hooks, sorted. */
  readonly hooks: readonly string[];
  /** The default milliseconds the daemon waits for a hook handler. */
  readonly timeoutMs: number;
}

/** Input of the `before_provider_request` hook. */
export interface BeforeProviderRequestInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** Number of the model call in the turn. */
  readonly stepIndex: number;
  /** Id of the provider the request goes to. */
  readonly provider: string;
  /** The model asked. */
  readonly model: string;
}

/** What a `before_provider_request` hook may change about the request. */
export interface ProviderRequestOverrides {
  /** Fields added to the provider's request body, by the provider's names. */
  readonly extraBody?: Readonly<Record<string, unknown>>;
  /** Headers added to the request. */
  readonly extraHeaders?: Readonly<Record<string, string>> | readonly (readonly [string, string])[];
  /** Reasoning effort for this request. */
  readonly reasoningEffort?: ReasoningEffort | null;
  /** Most tokens the model may answer with. */
  readonly maxOutputTokens?: number | null;
}

/** Input of the `before_tool` hook. */
export interface BeforeToolInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** Id of the tool call. */
  readonly callId: string;
  /** Name of the tool. */
  readonly toolName: string;
  /** The arguments the model gave. */
  readonly args: unknown;
  /** Whether the call was already approved. */
  readonly approved: boolean;
}

/** An interaction a tool call is suspended on. */
export interface HookInteraction {
  /** Id the host answers the interaction by. */
  readonly interactionId: string;
  /** Interaction kind the host understands. */
  readonly kind: string;
  /** Prompt for the host or person. */
  readonly prompt: string;
  /** Structured payload of the interaction. */
  readonly payload?: unknown;
  /** Whether a steering message keeps or cancels the wait. */
  readonly onSteer?: OnSteerPolicy;
}

/** What a `before_tool` hook decides about a call. */
export type BeforeToolDecision =
  | { readonly action: "allow" }
  | { readonly action: "edit_args"; readonly args: unknown }
  | { readonly action: "deny"; readonly reason: string }
  | { readonly action: "suspend"; readonly interaction: HookInteraction };

/** What a tool call came to, as the `after_tool` hook sees it. */
export type HookToolOutcome =
  | {
      readonly kind: "ok";
      /** The tool's result. */
      readonly content: unknown;
      /** Size of the result in bytes of JSON. */
      readonly rawByteLen: number;
      /** Details for clients that the model does not see, or `null`. */
      readonly details: unknown;
      /** Changes to the agent's core profile as the daemon stores them, or `null`. */
      readonly profilePatch: unknown;
      /** Files attached to the result, as the daemon stores them. */
      readonly attachments: readonly unknown[];
    }
  | { readonly kind: "error"; readonly message: string }
  | { readonly kind: "suspend"; readonly interaction: HookInteraction };

/** Input of the `after_tool` hook. */
export interface AfterToolInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** Id of the tool call. */
  readonly callId: string;
  /** Name of the tool. */
  readonly toolName: string;
  /** The arguments the tool ran with. */
  readonly args: unknown;
  /** What the call came to. */
  readonly outcome: HookToolOutcome;
}

/** Input of the `on_yield` hook. */
export interface OnYieldInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** The reply the turn is about to end with. */
  readonly output: unknown;
  /** How often this hook already continued the turn. */
  readonly yieldCount: number;
}

/** What an `on_yield` hook decides about a turn that is about to end. */
export type OnYieldDecision =
  { readonly action: "finish" } | { readonly action: "continue"; readonly message: string };

/** Why a transcript is compacted. */
export type CompactionReason = "threshold" | "overflow" | "background" | "idle" | "manual";

/** Input of the `before_compact` hook. */
export interface BeforeCompactInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** Why the transcript is compacted. */
  readonly reason: CompactionReason;
  /** Number of transcript entries to compact. */
  readonly entriesCount: number;
  /** Sequence number of the checkpoint about to be made. */
  readonly newCheckpointSeq: number;
  /** The summary the last compaction made, or `null`. */
  readonly previousSummary: string | null;
}

/** What a `before_compact` hook decides. */
export type BeforeCompactDecision =
  | { readonly action: "proceed" }
  | { readonly action: "decline" }
  | { readonly action: "custom_summary"; readonly summary: string };

/** Input of the `after_compact` hook. */
export interface AfterCompactInput {
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The running turn. */
  readonly turnId: string;
  /** Why the transcript was compacted. */
  readonly reason: CompactionReason;
  /** Sequence number of the new checkpoint. */
  readonly newCheckpointSeq: number;
  /** Length of the summary in characters. */
  readonly summaryChars: number;
}

/** The input each hook's handler receives, by hook name. */
export interface HookInputs {
  /** Input of `before_provider_request`. */
  before_provider_request: BeforeProviderRequestInput;
  /** Input of `before_tool`. */
  before_tool: BeforeToolInput;
  /** Input of `after_tool`. */
  after_tool: AfterToolInput;
  /** Input of `on_yield`. */
  on_yield: OnYieldInput;
  /** Input of `before_compact`. */
  before_compact: BeforeCompactInput;
  /** Input of `after_compact`. */
  after_compact: AfterCompactInput;
}

/** What each hook's handler returns, by hook name. */
export interface HookResults {
  /** Changes to the request, or `null` for none. */
  before_provider_request: ProviderRequestOverrides | null | undefined;
  /** Whether the call runs, and with which arguments. */
  before_tool: BeforeToolDecision;
  /** A result that replaces the tool's own, the outcome with changes, or `null` to keep it. */
  after_tool: ToolResult | SuspendResult | HookToolOutcome | null | undefined;
  /** Whether the turn ends, or `null` to let it end. */
  on_yield: OnYieldDecision | null | undefined;
  /** Whether to compact, or `null` to go ahead. */
  before_compact: BeforeCompactDecision | null | undefined;
  /** Ignored. */
  after_compact: unknown;
}

/** Name of a hook the daemon runs during turns. */
export type HookName = keyof HookInputs;

/** What the daemon does when a hook handler fails or times out. */
export type HookErrorPolicy = "deny" | "allow";

/** What a hook or gate handler receives besides its input. */
export interface CallbackContext {
  /** Aborted when the daemon stops waiting for the handler or the client closes. */
  readonly signal: AbortSignal;
}

/** Handles one hook of a client. It may be async. */
export type HookHandler<Name extends HookName = HookName> = (
  input: HookInputs[Name],
  callback: CallbackContext,
) => HookResults[Name] | Promise<HookResults[Name]>;

/** A verdict a gate handler may return as a plain object instead of a `GateResult`. */
export interface GateVerdict {
  /** Whether the draft is accepted. */
  readonly verdict: "pass" | "fail";
  /** Replacement output when the gate normalized it. */
  readonly normalizedOutput?: unknown;
  /** Why the gate rejected the draft. */
  readonly diagnostics?: string;
  /** Whether a rejection allows another model attempt. */
  readonly retryable?: boolean;
}

/**
 * Checks a draft reply before the turn ends. It may be async.
 *
 * It returns a `GateResult`, a {@link GateVerdict}, or any other value to accept the draft with
 * that value as its normalized output.
 */
export type GateHandler = (
  context: GateContext,
  draft: unknown,
  callback: CallbackContext,
) => unknown;

/** Options of `client.hook`. */
export interface HookOptions {
  /**
   * Milliseconds the daemon waits for this hook before treating it as failed. Left out, the
   * default timeout applies.
   */
  timeoutMs?: number | null;
  /**
   * What the daemon does when the handler fails or times out. `"deny"` is the default for
   * `before_tool` and `"allow"` for the other hooks.
   */
  onError?: HookErrorPolicy | null;
}

/** Options of `client.registerHooks`. */
export interface RegisterHooksOptions {
  /** Default milliseconds the daemon waits for each hook handler. Defaults to 15,000. */
  timeoutMs?: number | null;
  /** Milliseconds by hook name, over the ones given to `hook`. */
  hookTimeoutsMs?: Readonly<Record<string, number>> | null;
  /** Failure policy by hook name, over the ones given to `hook`. */
  onError?: Readonly<Record<string, HookErrorPolicy>> | null;
}

/** Options of `client.close`. */
export interface CloseOptions {
  /**
   * Milliseconds to wait for running handlers and callbacks, and then again for a shared daemon to
   * let go of this host. Defaults to 2000. A handler that ignores its abort signal keeps running
   * after this.
   */
  drainTimeoutMs?: number;
}

/** Options of `client.upsertTemplate`. */
export interface UpsertTemplateOptions {
  /** Template id that sessions are created from. */
  id: string;
  /** Model as `provider/model`. */
  model: string;
  /** System instructions. */
  instructions?: string;
  /** Tools by name or object. */
  tools?: readonly (string | AnyTool | AnyToolDefinition)[] | null;
  /** Skills the model loads on demand, by name or object. */
  skills?: readonly (string | Skill)[] | null;
  /** Skills always included in the prompt. */
  pinnedSkills?: readonly (string | Skill)[] | null;
  /** Model used when the primary model fails. */
  fallbackModel?: string | null;
  /**
   * Model as `provider/model` that summarizes a transcript when the prompt cache has expired or
   * the context overflowed. Left out, the cheap model the catalog names for the primary model's
   * provider is used.
   */
  utilityModel?: string | null;
  /**
   * Models, as `provider/model`, that the host or the user may switch a session to with
   * `switchModel`. The primary and fallback models are always allowed.
   */
  switchableModels?: readonly string[] | null;
  /** Reasoning effort for models that support it. */
  reasoningEffort?: ReasoningEffort | null;
  /** Name of the template's input port. Defaults to `"chat"`. */
  portId?: string;
  /** How the reply is streamed. Defaults to `StreamMode.LIVE_TEXT`. */
  streamMode?: StreamMode;
  /**
   * JSON Schema the model is asked to answer with. It is added to the prompt and requested as
   * strict structured output where the provider supports it. Borril does not validate the reply, so
   * check `TurnReply.output` yourself.
   */
  outputSchema?: Readonly<Record<string, unknown>> | null;
  /**
   * Most model calls in one turn. Left out, the daemon's profile decides: no limit in
   * development, 50 in production. `UNLIMITED` lifts it.
   */
  maxStepsPerTurn?: Limit;
  /**
   * Dollars one turn may spend across its subagents, the permission judge and compaction. Left
   * out, the profile decides: $15 in development, $3 in production.
   */
  maxTurnSpendUsd?: MoneyLimit;
  /** Model calls one turn's whole subagent tree may make. Left out, the profile decides. */
  maxTurnModelCalls?: Limit;
  /**
   * Share of the step and spend limits, from 0 to 1, at which the turn's agents are told it is
   * getting close to its limit. Left out, the profile decides.
   */
  wrapUpWarningAt?: number | null;
  /**
   * Dollars the root agent may spend to wrap up once the turn reaches its spend limit. 0 stops
   * strictly at the limit. Left out, the profile decides.
   */
  wrapUpAllowanceUsd?: number | null;
  /**
   * Extra model calls to wrap up once the turn reaches its step limit. Left out, the profile
   * decides.
   */
  wrapUpSteps?: number | null;
  /**
   * Whether the limit notices tell the model the dollar amounts. Left out, the profile decides.
   */
  wrapUpNoticeAmounts?: boolean | null;
  /** How deep subagents may nest. Left out, the profile decides. */
  maxSubagentDepth?: Limit;
  /**
   * The most context the agent uses, even on larger models. Left out together with
   * `compactAtTokens`, the daemon uses its defaults. Given alone, the agent compacts when this
   * window is almost full.
   */
  maxContextTokens?: number | null;
  /**
   * Context size at which the agent compacts. `null` waits until the window is almost full, and
   * leaving it out keeps the daemon's default. A daemon that speaks a protocol below 0.18 gets it
   * as a smaller window instead.
   */
  compactAtTokens?: number | null;
  /** Idle milliseconds before an instance hibernates. */
  idleEvictMs?: number | null;
  /** Template version. Defaults to `"0.1.0"`. */
  version?: string;
  /**
   * Scheduling tools, message stamps, the default time zone, a turn budget and proactive wakes.
   * Left out, the defaults apply: stamps on, UTC, no scheduling tools.
   */
  time?: TimeSettings | null;
  /**
   * Plugins to enable, by name for plugins built into the daemon or already loaded, or as `Plugin`
   * or `WasmPlugin` objects, which are registered or loaded first if needed.
   */
  plugins?: readonly (string | Plugin | WasmPlugin)[] | null;
  /** Template ids the model may delegate to with the built-in `spawn_subagent` tool. */
  subagents?: readonly string[] | null;
  /**
   * Also give the model `list_subagents`, `resume_subagent` and `discard_subagent` for the
   * subagents it spawned. Needs `subagents`. Spawning, resuming and discarding are mutating calls,
   * so they are judged in `auto` and ask a person in `ask`.
   */
  manageSubagents?: boolean;
  /**
   * Slash commands for the template. One with the name of a built-in, skill or plugin command
   * replaces it. Handler commands are registered first if needed.
   */
  commands?: readonly Command[] | null;
  /** Names of commands to remove, whatever their source. */
  disabledCommands?: readonly string[] | null;
  /**
   * Mode the template's sessions run in unless one has its own. Left out, the daemon's current
   * default stays, which starts as `PermissionMode.AUTO`.
   */
  permissionMode?: PermissionMode | null;
  /**
   * Model that judges calls in auto mode, as `provider/model`. Left out, the current one stays,
   * which starts as the template's utility model.
   */
  judgeModel?: string | null;
  /** One line saying who the agent serves and what for, shown right after the base rules. */
  purpose?: string | null;
  /**
   * The harness rules at the start of the system prompt: `"default"`, `"minimal"`, `"none"` or a
   * `CustomPrompt`.
   */
  basePrompt?: PromptChoice;
  /**
   * Project or app instructions by source, such as `{ "AGENTS.md": text }`, ranked below the base
   * rules and `instructions`.
   */
  projectInstructions?: Readonly<Record<string, string>> | null;
  /**
   * The environment block at the end of the system prompt: `"default"`, `"none"` or a
   * `CustomPrompt`.
   */
  environment?: PromptChoice;
  /** Where the agent is used, such as `"a chat app"`, named in the default environment block. */
  surface?: string | null;
  /** Whether sessions keep a notebook, or its settings. Left out, the daemon decides. */
  notebook?: boolean | NotebookConfig | null;
}

const CONNECTION_NAMES: OptionNames<ConnectionOptions> = {
  socket: true,
  address: true,
  authToken: true,
  tlsCaFile: true,
  tlsServerName: true,
  hostId: true,
  role: true,
  takeover: true,
  pool: true,
  orderedRequests: true,
  optOutNotifications: true,
  rpcTimeoutMs: true,
  streamIdleTimeoutMs: true,
  streamQueueSize: true,
  autoReconnect: true,
  maxReconnectAttempts: true,
  reconnectTimeoutMs: true,
  label: true,
  trustedDaemonUid: true,
  scope: true,
  logger: true,
};

const UPSERT_TEMPLATE_NAMES: OptionNames<UpsertTemplateOptions> = {
  id: true,
  model: true,
  instructions: true,
  tools: true,
  skills: true,
  pinnedSkills: true,
  fallbackModel: true,
  utilityModel: true,
  switchableModels: true,
  reasoningEffort: true,
  portId: true,
  streamMode: true,
  outputSchema: true,
  maxStepsPerTurn: true,
  maxTurnSpendUsd: true,
  maxTurnModelCalls: true,
  wrapUpWarningAt: true,
  wrapUpAllowanceUsd: true,
  wrapUpSteps: true,
  wrapUpNoticeAmounts: true,
  maxSubagentDepth: true,
  maxContextTokens: true,
  compactAtTokens: true,
  idleEvictMs: true,
  version: true,
  time: true,
  plugins: true,
  subagents: true,
  manageSubagents: true,
  commands: true,
  disabledCommands: true,
  permissionMode: true,
  judgeModel: true,
  purpose: true,
  basePrompt: true,
  projectInstructions: true,
  environment: true,
  surface: true,
  notebook: true,
};

const CONNECTION_METHODS: MethodOptionNames<Omit<BorrilConnection, "subscribe" | `_${string}`>> = {
  hook: { timeoutMs: true, onError: true },
  registerHooks: { timeoutMs: true, hookTimeoutsMs: true, onError: true },
  close: { drainTimeoutMs: true },
};

/** @internal */
export interface Definitions {
  providers?: readonly ProviderSpec[];
  pricing?: readonly (readonly [string, ModelPricing])[];
  skills?: readonly Skill[];
  tools?: readonly AnyTool[];
  plugins?: readonly Plugin[];
  wasmPlugins?: readonly WasmPlugin[];
  mcpServers?: readonly McpServer[];
  templates?: readonly Template[];
  simpleTemplates?: readonly (readonly [string, Wire])[];
  includeHooks?: boolean;
  protocolVersion?: string | null;
}

/** @internal */
export interface ManagedDaemon {
  stdio: boolean;
  db: string | null;
  bin: string | null;
  otelFile: string | null;
  args: string[];
}

function messageOf(error: unknown): string {
  if (error instanceof BorrilRpcError || !(error instanceof Error)) return String(error);
  return error.message || error.name;
}

function text(value: unknown): string {
  return value === undefined || value === null ? "" : String(value);
}

function textOrNull(value: unknown): string | null {
  return value === undefined || value === null ? null : String(value);
}

function object(value: unknown): Wire {
  return isObject(value) ? value : {};
}

function seconds(milliseconds: number): string {
  return `${milliseconds / 1000} seconds`;
}

function startTimer(milliseconds: number, fn: () => void): NodeJS.Timeout | undefined {
  return milliseconds > MAX_TIMER_MS ? undefined : setTimeout(fn, Math.max(0, milliseconds));
}

function sleep(milliseconds: number, signal?: AbortSignal | null): Promise<void> {
  if (signal?.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const finish = () => {
      clearTimeout(timer);
      signal?.removeEventListener("abort", finish);
      resolve();
    };
    const timer = startTimer(milliseconds, finish);
    signal?.addEventListener("abort", finish);
  });
}

async function settledWithin(work: Promise<unknown>, milliseconds: number): Promise<boolean> {
  const stop = new AbortController();
  try {
    return await Promise.race([
      work.then(
        () => true,
        () => true,
      ),
      sleep(milliseconds, stop.signal).then(() => false),
    ]);
  } finally {
    stop.abort();
  }
}

/** @internal */
export class AsyncQueue<T> {
  #items: T[] = [];
  #head = 0;
  #waiter: ((item: T) => void) | null = null;

  get size(): number {
    return this.#items.length - this.#head;
  }

  put(item: T): void {
    const waiter = this.#waiter;
    this.#waiter = null;
    if (waiter === null) this.#items.push(item);
    else waiter(item);
  }

  tryGet(): T | undefined {
    if (this.size === 0) return undefined;
    const item = this.#items[this.#head];
    this.#head += 1;
    if (this.#head === this.#items.length) {
      this.#items = [];
      this.#head = 0;
    } else if (this.#head >= 1024 && this.#head * 2 >= this.#items.length) {
      this.#items = this.#items.slice(this.#head);
      this.#head = 0;
    }
    return item;
  }

  setWaiter(waiter: ((item: T) => void) | null): void {
    this.#waiter = waiter;
  }
}

/** @internal */
export class QueueReader<T> {
  readonly #queue: AsyncQueue<T>;
  readonly #halt: AbortSignal;
  readonly #timeoutMs: number | null;
  readonly #onAbort = () => this.#giveUp(this.#halt.reason);
  #reject: ((reason: unknown) => void) | null = null;
  #timer: NodeJS.Timeout | undefined;
  #waitingSince = 0;

  constructor(queue: AsyncQueue<T>, halt: AbortSignal, timeoutMs: number | null = null) {
    this.#queue = queue;
    this.#halt = halt;
    this.#timeoutMs = timeoutMs;
    halt.addEventListener("abort", this.#onAbort);
  }

  next(): T | Promise<T> {
    if (this.#halt.aborted) return Promise.reject(this.#halt.reason);
    const ready = this.#queue.tryGet();
    if (ready !== undefined) return ready;
    return new Promise((resolve, reject) => {
      this.#reject = reject;
      this.#queue.setWaiter((item) => {
        this.#reject = null;
        resolve(item);
      });
      if (this.#timeoutMs === null) return;
      this.#waitingSince = performance.now();
      this.#timer ??= startTimer(this.#timeoutMs, () => this.#checkIdle(this.#timeoutMs ?? 0));
    });
  }

  close(): void {
    this.#halt.removeEventListener("abort", this.#onAbort);
    clearTimeout(this.#timer);
  }

  #checkIdle(timeoutMs: number): void {
    this.#timer = undefined;
    if (this.#reject === null) return;
    const left = this.#waitingSince + timeoutMs - performance.now();
    if (left < 1) this.#giveUp(new BorrilTimeoutError(`no event within ${seconds(timeoutMs)}`));
    else this.#timer = startTimer(left, () => this.#checkIdle(timeoutMs));
  }

  #giveUp(reason: unknown): void {
    if (this.#reject === null) return;
    this.#queue.setWaiter(null);
    this.#reject(reason);
    this.#reject = null;
  }
}

class Semaphore {
  #free: number;
  readonly #waiters: Set<() => void> = new Set();

  constructor(permits: number) {
    this.#free = permits;
  }

  acquire(timeoutMs: number | null): Promise<boolean> {
    if (this.#free > 0) {
      this.#free -= 1;
      return Promise.resolve(true);
    }
    return new Promise((resolve) => {
      let timer: NodeJS.Timeout | undefined;
      const grant = () => {
        clearTimeout(timer);
        this.#waiters.delete(grant);
        resolve(true);
      };
      if (timeoutMs !== null) {
        timer = startTimer(timeoutMs, () => {
          this.#waiters.delete(grant);
          resolve(false);
        });
      }
      this.#waiters.add(grant);
    });
  }

  release(): void {
    const [grant] = this.#waiters;
    if (grant === undefined) this.#free += 1;
    else grant();
  }
}

class Mutex {
  #tail: Promise<unknown> = Promise.resolve();

  run<T>(work: () => Promise<T>): Promise<T> {
    const turn = this.#tail.then(work);
    this.#tail = turn.catch(() => {});
    return turn;
  }
}

class WatchedMap<K, V> extends Map<K, V> {
  readonly #changed: () => void;

  constructor(changed: () => void) {
    super();
    this.#changed = changed;
  }

  override set(key: K, value: V): this {
    super.set(key, value);
    this.#changed();
    return this;
  }

  override delete(key: K): boolean {
    const removed = super.delete(key);
    this.#changed();
    return removed;
  }

  override clear(): void {
    super.clear();
    this.#changed();
  }
}

/** @internal */
export class StreamClosed {
  readonly error: Error | null;

  constructor(error: Error | null = null) {
    this.error = error;
  }
}

/** @internal */
export interface SubscriberSlotOptions {
  queue?: AsyncQueue<BorrilEvent | StreamClosed>;
  turnId?: string | null;
  subscribeDeltas?: boolean;
  untilTerminal?: boolean;
  afterSeq?: number;
  subscriptionId?: string | null;
  limit?: number;
  snapshot?: boolean;
  streamId?: string;
}

/** @internal */
export class SubscriberSlot {
  readonly queue: AsyncQueue<BorrilEvent | StreamClosed>;
  turnId: string | null;
  subscribeDeltas: boolean;
  untilTerminal: boolean;
  afterSeq: number;
  subscriptionId: string | null;
  limit: number;
  readonly snapshot: boolean;
  droppedEphemeral = 0;
  held: BorrilEvent[] | null = null;
  readonly streamId: string;

  constructor(options: SubscriberSlotOptions = {}) {
    this.queue = options.queue ?? new AsyncQueue();
    this.turnId = options.turnId ?? null;
    this.subscribeDeltas = options.subscribeDeltas ?? true;
    this.untilTerminal = options.untilTerminal ?? false;
    this.afterSeq = options.afterSeq ?? 0;
    this.subscriptionId = options.subscriptionId ?? null;
    this.limit = options.limit ?? 0;
    this.snapshot = options.snapshot ?? false;
    this.streamId = options.streamId ?? randomUUID().replaceAll("-", "");
  }
}

/** @internal */
export function snapshotEvent(instanceId: string, reply: Wire): BorrilEvent {
  return new BorrilEvent({
    type: "instance.subscribed",
    instanceId,
    turnId: text(object(reply.active_turn).turn_id),
    data: { ...reply },
  });
}

function reconnectGap(
  instanceId: string,
  slot: SubscriberSlot,
  running: string | null,
): BorrilEvent | null {
  if (!running || !slot.subscribeDeltas || (slot.turnId && slot.turnId !== running)) return null;
  const data = {
    instance_id: instanceId,
    turn_id: running,
    kind: "reconnected",
    skipped: 0,
    durable: false,
  };
  return new BorrilEvent({ type: "stream.gap", instanceId, turnId: running, data });
}

/** @internal */
export class WatchSlot {
  readonly queue: AsyncQueue<Wire | StreamClosed>;
  watchId: string | null;

  constructor(options: { queue?: AsyncQueue<Wire | StreamClosed>; watchId?: string | null } = {}) {
    this.queue = options.queue ?? new AsyncQueue();
    this.watchId = options.watchId ?? null;
  }
}

class Unsent extends Error {
  readonly lost: BorrilConnectionLost;

  constructor(lost: BorrilConnectionLost) {
    super(lost.message);
    this.lost = lost;
  }
}

class CallbackTask {
  readonly #controller = new AbortController();
  finished: Promise<void> = Promise.resolve();

  get signal(): AbortSignal {
    return this.#controller.signal;
  }

  cancel(): void {
    this.#controller.abort(new DOMException("Cancelled by host", "AbortError"));
  }
}

class Link {
  readonly readable: Readable;
  readonly writable: Writable;
  closed = false;
  ended = false;

  constructor(readable: Readable, writable: Writable) {
    this.readable = readable;
    this.writable = writable;
    for (const stream of new Set<Readable | Writable>([readable, writable])) {
      stream.on("error", () => {});
    }
  }

  destroy(): void {
    this.closed = true;
    this.writable.destroy();
    this.readable.destroy();
  }

  async finish(): Promise<void> {
    this.closed = true;
    const { writable } = this;
    const flushed = writeTurns(writable).run(async () => {
      if (writable.destroyed || writable.writableFinished) return;
      await new Promise<void>((resolve) => {
        writable.once("finish", resolve);
        writable.once("close", resolve);
        writable.end();
      });
    });
    await settledWithin(flushed, FLUSH_TIMEOUT_MS);
  }
}

const turnsByWriter = new WeakMap<Writable, Mutex>();

function writeTurns(writer: Writable): Mutex {
  let turns = turnsByWriter.get(writer);
  if (turns === undefined) {
    turns = new Mutex();
    turnsByWriter.set(writer, turns);
  }
  return turns;
}

interface PendingRequest {
  resolve(result: unknown): void;
  reject(error: Error): void;
}

const PACKAGE_ROOT = dirname(dirname(fileURLToPath(import.meta.url)));

function readSdkVersion(): string {
  try {
    const manifest: unknown = JSON.parse(readFileSync(join(PACKAGE_ROOT, "package.json"), "utf8"));
    return isObject(manifest) && typeof manifest.version === "string"
      ? manifest.version
      : "unknown";
  } catch {
    return "unknown";
  }
}

/** Version of this SDK, such as `"1.2.3"`. */
export const SDK_VERSION: string = readSdkVersion();

/** @internal */
export function _sdkUpgradeCommand(): string {
  const manager = (process.env.npm_config_user_agent ?? "").split("/", 1)[0];
  if (manager === "pnpm" || manager === "yarn" || manager === "bun") {
    return `${manager} add borril@latest`;
  }
  return "npm install borril@latest";
}

function isExecutable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK);
    return isFile(path);
  } catch {
    return false;
  }
}

/** @internal */
export function _bundledBin(name: "borrild" | "borril"): string | null {
  try {
    const manifest = createRequire(import.meta.url).resolve(
      `@borril/${process.platform}-${process.arch}/package.json`,
    );
    const path = join(dirname(manifest), "bin", name);
    return isFile(path) ? path : null;
  } catch {
    return null;
  }
}

function cliHint(path: string): boolean {
  return process.env.BORRIL_CLI_BORRILD === path;
}

function findOnPath(name: string): string | null {
  for (const entry of (process.env.PATH ?? "").split(delimiter)) {
    const candidate = join(entry || ".", name);
    if (isExecutable(candidate)) return candidate;
  }
  return null;
}

/** @internal */
export function _findBorrildBin(explicit: string | URL | null = null): string {
  if (explicit !== null) return pathString(explicit);
  const fromEnv = process.env.BORRILD_BIN;
  if (fromEnv && !cliHint(fromEnv)) return fromEnv;
  const bundled = _bundledBin("borrild");
  if (bundled !== null) return bundled;
  if (fromEnv) return fromEnv;
  const installed = findOnPath("borrild");
  if (installed !== null) return installed;
  const checkout = resolvePath(PACKAGE_ROOT, "..", "..");
  for (const profile of ["release", "debug"]) {
    const candidate = join(checkout, "target", profile, "borrild");
    if (existsSync(candidate)) return candidate;
  }
  throw new BorrilNotFoundError(
    "this borril package has no bundled `borrild` (none is built for this platform, or its " +
      "optional dependencies were not installed) and none is on PATH; install the daemon with " +
      `\`${INSTALL_SCRIPT} -s -- --release v${SDK_VERSION}\`, or set BORRILD_BIN`,
  );
}

function defaultSocketPath(): string {
  const fromEnv = process.env.BORRIL_SOCKET;
  if (fromEnv?.trim()) return fromEnv;
  const runtime = process.env.XDG_RUNTIME_DIR;
  if (runtime?.trim()) return join(runtime, "borril.sock");
  const euid = process.geteuid?.();
  if (euid !== undefined) {
    const directory = `/run/user/${euid}`;
    const stats = statSync(directory, { throwIfNoEntry: false });
    if (stats?.isDirectory() && stats.uid === euid) return join(directory, "borril.sock");
    if (process.platform === "darwin") return `/tmp/borril-${euid}/borril.sock`;
  }
  throw new BorrilError(
    "No UDS socket path available (BORRIL_SOCKET and XDG_RUNTIME_DIR are unset). " +
      "Use BorrilClient.local() / new Agent({...}) for embedded --stdio mode, or pass socket " +
      "explicitly.",
  );
}

/**
 * Returns the attach socket of the process that holds a SQLite database.
 *
 * The socket lives in `$XDG_RUNTIME_DIR/borril`, else in `/tmp/borril-UID`, and is named after a
 * hash of the database's canonical path, the same way `borrild` and the `borril` CLI name it.
 *
 * @param dbPath The database file.
 * @returns The socket's path.
 * @throws {BorrilNotFoundError} The database does not exist.
 *
 * @example
 * ```ts
 * console.log(attachSocketPath("./app.db"));
 * ```
 */
export function attachSocketPath(dbPath: string | URL): string {
  const path = pathString(dbPath);
  let canonical: string;
  try {
    canonical = realpathSync(path);
  } catch (error) {
    throw new BorrilNotFoundError(resolvePath(path), { cause: error });
  }
  const digest = createHash("sha256").update(canonical).digest("hex").slice(0, 16);
  const runtime = process.env.XDG_RUNTIME_DIR;
  const directory = runtime ? join(runtime, "borril") : `/tmp/borril-${process.geteuid?.() ?? 0}`;
  return join(directory, `attach-${digest}.sock`);
}

/** @internal */
export interface SocketIdentity {
  readonly dev: bigint;
  readonly ino: bigint;
}

/** @internal */
export function _verifySocketOwner(
  socketPath: string,
  trustedUid: number | null = null,
): SocketIdentity | null {
  const euid = process.geteuid?.();
  if (euid === undefined) return null;
  const expected = BigInt(trustedUid ?? euid);
  let resolved: string;
  try {
    resolved = realpathSync(socketPath);
  } catch {
    return null;
  }
  const socket = lstatSync(resolved, { bigint: true, throwIfNoEntry: false });
  if (socket === undefined) return null;
  if (!socket.isSocket()) {
    throw new BorrilPermissionError(`Refusing to connect to '${socketPath}': it is not a socket`);
  }
  if (socket.uid !== expected) {
    throw new BorrilPermissionError(
      `Refusing to connect to UDS socket '${socketPath}' owned by uid ${socket.uid} ` +
        `(expected ${expected})`,
    );
  }
  for (const directory of new Set([dirname(resolvePath(socketPath)), dirname(resolved)])) {
    const { mode } = statSync(directory);
    if ((mode & 0o002) !== 0 && (mode & 0o1000) === 0) {
      throw new BorrilPermissionError(
        `Refusing to connect to UDS socket '${socketPath}': any user can replace files in ` +
          `'${directory}'`,
      );
    }
  }
  return { dev: socket.dev, ino: socket.ino };
}

/** @internal */
export function _verifySameSocket(
  socketPath: string,
  trustedUid: number | null,
  before: SocketIdentity | null,
): void {
  if (process.geteuid === undefined) return;
  const after = _verifySocketOwner(socketPath, trustedUid);
  if (before === null || after === null || !isDeepStrictEqual(before, after)) {
    throw new BorrilPermissionError(
      `Refusing the process on UDS socket '${socketPath}': the socket was replaced while ` +
        "connecting",
    );
  }
}

function systemError(what: string, error: Error): BorrilError {
  const code = "code" in error ? error.code : null;
  const message = `${what}: ${error.message}`;
  if (code === "ENOENT") return new BorrilNotFoundError(message, { cause: error });
  if (code === "EACCES" || code === "EPERM") {
    return new BorrilPermissionError(message, { cause: error });
  }
  return new BorrilError(message, { cause: error });
}

const AUTH_TOKEN_ENV = "BORRIL_AUTH_TOKEN";
const TCP_KEEPALIVE_MS = 30_000;

interface TcpTarget {
  host: string;
  port: number;
  tls: boolean;
}

function isLoopback(host: string): boolean {
  if (host === "localhost") return true;
  if (isIP(host) === 4) return host.split(".")[0] === "127";
  if (isIP(host) === 6) return host === "::1" || host === "0:0:0:0:0:0:0:1";
  return false;
}

/** @internal */
export function _parseTcpAddress(address: string): TcpTarget {
  let rest = address.trim();
  let tls = true;
  if (rest.startsWith("tls://")) rest = rest.slice("tls://".length);
  else if (rest.startsWith("tcp://")) {
    rest = rest.slice("tcp://".length);
    tls = false;
  } else if (rest.includes("://")) {
    throw new BorrilValueError(
      `address '${address}' must be HOST:PORT, tls://HOST:PORT or tcp://HOST:PORT`,
    );
  }
  const colon = rest.lastIndexOf(":");
  let host = colon < 0 ? "" : rest.slice(0, colon);
  const portText = colon < 0 ? "" : rest.slice(colon + 1);
  if (host.startsWith("[") && host.endsWith("]")) host = host.slice(1, -1);
  const port = Number(portText);
  if (host === "" || !/^\d+$/.test(portText) || port <= 0 || port >= 65536) {
    throw new BorrilValueError(
      `address '${address}' needs a host and a port, such as borrild:7443`,
    );
  }
  if (!tls && !isLoopback(host)) {
    throw new BorrilValueError(
      `address '${address}': plaintext tcp:// is allowed only to a loopback address; use tls://`,
    );
  }
  return { host, port, tls };
}

function connectTcpSocket(
  target: TcpTarget,
  tls: { ca: string | null; servername: string | null },
  signal: AbortSignal,
  timeoutMs: number,
): Promise<Socket> {
  const failure = `cannot connect to borrild at ${target.host}:${target.port}`;
  return new Promise((resolve, reject) => {
    const socket = target.tls
      ? tlsConnect({
          host: target.host,
          port: target.port,
          servername: tls.servername ?? (isIP(target.host) === 0 ? target.host : undefined),
          ...(tls.ca === null ? {} : { ca: readFileSync(tls.ca, "utf8") }),
          minVersion: "TLSv1.2",
        })
      : createConnection({ host: target.host, port: target.port });
    const ready = target.tls ? "secureConnect" : "connect";
    const timer = startTimer(timeoutMs, () => {
      stop();
      socket.destroy();
      reject(new BorrilTimeoutError(`${failure}: no answer within ${seconds(timeoutMs)}`));
    });
    const stop = () => {
      clearTimeout(timer);
      socket.off(ready, onConnect);
      signal.removeEventListener("abort", onAbort);
    };
    const onConnect = () => {
      stop();
      socket.setNoDelay(true);
      socket.setKeepAlive(true, TCP_KEEPALIVE_MS);
      resolve(socket);
    };
    const onAbort = () => {
      stop();
      socket.destroy();
      reject(new BorrilError("BorrilClient closed"));
    };
    socket.on(ready, onConnect);
    socket.on("error", (error) => {
      stop();
      reject(systemError(failure, error));
    });
    if (signal.aborted) onAbort();
    else signal.addEventListener("abort", onAbort);
  });
}

function connectSocket(path: string, signal: AbortSignal): Promise<Socket> {
  return new Promise((resolve, reject) => {
    const socket = createConnection({ path });
    const stop = () => {
      socket.off("connect", onConnect);
      signal.removeEventListener("abort", onAbort);
    };
    const onConnect = () => {
      stop();
      resolve(socket);
    };
    const onAbort = () => {
      stop();
      socket.destroy();
      reject(new BorrilError("BorrilClient closed"));
    };
    socket.on("connect", onConnect);
    socket.on("error", (error) => {
      stop();
      reject(systemError(`cannot connect to borrild on ${path}`, error));
    });
    if (signal.aborted) onAbort();
    else signal.addEventListener("abort", onAbort);
  });
}

function toolsIn(template: Template): (AnyTool | AnyToolDefinition)[] {
  const entries: readonly unknown[] = template.allowedTools ?? [];
  return entries.filter(
    (entry): entry is AnyTool | AnyToolDefinition =>
      isObject(entry) &&
      !Array.isArray(entry.toolNames) &&
      typeof entry.name === "string" &&
      typeof entry.run === "function",
  );
}

function protocolParts(version: string): number[] {
  const parts = version.split(".");
  return parts.every((part) => /^\d+$/.test(part)) ? parts.map(Number) : [0];
}

function protocolBelow(version: string, required: string): boolean {
  const left = protocolParts(version);
  const right = protocolParts(required);
  for (let index = 0; index < Math.max(left.length, right.length); index += 1) {
    const a = left[index] ?? -1;
    const b = right[index] ?? -1;
    if (a !== b) return a < b;
  }
  return false;
}

function fitCompaction(budget: Wire, version: string | null): Wire {
  if (
    !("compact_at_tokens" in budget) ||
    version === null ||
    !protocolBelow(version, COMPACT_AT_PROTOCOL)
  ) {
    return budget;
  }
  const { compact_at_tokens: compactAt, ...older } = budget;
  if (typeof compactAt === "number") {
    older.max_context_tokens = Math.min(Number(older.max_context_tokens) || compactAt, compactAt);
  }
  return older;
}

/** @internal */
export function _overloadRetryDelayMs(error: BorrilRpcError, attempt: number): number {
  const raw = object(error.data).retry_after_ms;
  const base = typeof raw === "number" && raw > 0 ? raw : DEFAULT_OVERLOAD_RETRY_MS;
  return Math.max(Math.min(base * 1.5 ** attempt, MAX_OVERLOAD_RETRY_MS), 1);
}

function parseDaemonLogLine(line: string): {
  level: keyof Logger;
  message: string;
  fields: Wire;
} {
  let entry: unknown = null;
  try {
    entry = JSON.parse(line);
  } catch {
    entry = null;
  }
  if (!isObject(entry) || !isObject(entry.fields)) {
    return { level: "warn", message: line, fields: {} };
  }
  const { message, ...fields } = entry.fields;
  const target = text(entry.target);
  const pairs = Object.entries(fields).map(
    ([key, value]) =>
      ` ${key}=${typeof value === "object" ? JSON.stringify(value) : String(value)}`,
  );
  return {
    level: DAEMON_LOG_LEVELS.get(text(entry.level).toUpperCase()) ?? "warn",
    message: `${target ? `${target}: ` : ""}${text(message)}${pairs.join("")}`,
    fields: { target, fields },
  };
}

function renameKeys(value: Wire, names: ReadonlyMap<string, string>): Wire {
  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => [names.get(key) ?? key, item]),
  );
}

const OVERRIDE_KEYS: ReadonlyMap<string, string> = new Map([
  ["extraBody", "extra_body"],
  ["extraHeaders", "extra_headers"],
  ["reasoningEffort", "reasoning_effort"],
  ["maxOutputTokens", "max_output_tokens"],
]);

const OUTCOME_KEYS: ReadonlyMap<string, string> = new Map([
  ["rawByteLen", "raw_byte_len"],
  ["profilePatch", "profile_patch"],
]);

const INTERACTION_KEYS: ReadonlyMap<string, string> = new Map([
  ["interactionId", "interaction_id"],
  ["onSteer", "on_steer"],
]);

const VERDICT_KEYS: ReadonlyMap<string, string> = new Map([
  ["normalizedOutput", "normalized_output"],
]);

function hookResultToWire(result: unknown): unknown {
  if (result === undefined || result === null) return null;
  if (isToolResult(result) || isSuspendResult(result)) return result.toWire();
  if (!isObject(result)) return result;
  const wire = renameKeys(result, "kind" in result ? OUTCOME_KEYS : OVERRIDE_KEYS);
  if (isObject(wire.extra_headers)) wire.extra_headers = Object.entries(wire.extra_headers);
  if ((wire.action === "suspend" || wire.kind === "suspend") && isObject(wire.interaction)) {
    wire.interaction = renameKeys(wire.interaction, INTERACTION_KEYS);
  }
  return wire;
}

function hookOutcome(raw: unknown): HookToolOutcome {
  const wire = object(raw);
  if (wire.kind === "error") return { kind: "error", message: text(wire.message) };
  if (wire.kind === "suspend") {
    const interaction = object(wire.interaction);
    return {
      kind: "suspend",
      interaction: {
        interactionId: text(interaction.interaction_id),
        kind: text(interaction.kind),
        prompt: text(interaction.prompt),
        payload: interaction.payload ?? null,
        onSteer: interaction.on_steer as OnSteerPolicy,
      },
    };
  }
  return {
    kind: "ok",
    content: wire.content ?? null,
    rawByteLen: Number(wire.raw_byte_len ?? 0),
    details: wire.details ?? null,
    profilePatch: wire.profile_patch ?? null,
    attachments: Array.isArray(wire.attachments) ? wire.attachments : [],
  };
}

function hookInput(name: string, raw: unknown): HookInputs[HookName] {
  const wire = object(raw);
  const base = { instanceId: text(wire.instance_id), turnId: text(wire.turn_id) };
  const call = {
    ...base,
    callId: text(wire.call_id),
    toolName: text(wire.tool_name),
    args: wire.args ?? null,
  };
  const compaction = {
    ...base,
    reason: text(wire.reason) as CompactionReason,
    newCheckpointSeq: Number(wire.new_checkpoint_seq ?? 0),
  };
  switch (name) {
    case "before_provider_request":
      return {
        ...base,
        stepIndex: Number(wire.step_index ?? 0),
        provider: text(wire.provider),
        model: text(wire.model),
      };
    case "before_tool":
      return { ...call, approved: wire.approved === true };
    case "after_tool":
      return { ...call, outcome: hookOutcome(wire.outcome) };
    case "on_yield":
      return {
        ...base,
        output: wire.output ?? null,
        yieldCount: Number(wire.yield_count ?? 0),
      };
    case "before_compact":
      return {
        ...compaction,
        entriesCount: Number(wire.entries_count ?? 0),
        previousSummary: textOrNull(wire.previous_summary),
      };
    default:
      return { ...compaction, summaryChars: Number(wire.summary_chars ?? 0) };
  }
}

function gateResultToWire(result: unknown): Wire {
  if (isGateResult(result)) return result.toWire();
  if (isObject(result) && "verdict" in result) return renameKeys(result, VERDICT_KEYS);
  return { verdict: "pass", normalized_output: result ?? null };
}

function toolResultToWire(result: unknown): Wire {
  if (isSuspendResult(result) || isToolResult(result)) return result.toWire();
  if (isContentPart(result)) {
    const summary: Wire = { attached: result.type };
    if (result.mediaType !== null) summary.media_type = result.mediaType;
    if (result.filename !== null) summary.filename = result.filename;
    return { kind: "ok", content: summary, attachments: [result.toWire()] };
  }
  return { kind: "ok", content: result ?? null };
}

function checkHookName(name: string): void {
  if (VALID_HOOK_NAMES.has(name)) return;
  const known = [...VALID_HOOK_NAMES].sort().map((hook) => `'${hook}'`);
  throw new BorrilValueError(`unknown hook '${name}'; expected one of [${known.join(", ")}]`);
}

/**
 * Tools registered under a shared name prefix.
 *
 * Created with `client.toolGroup(prefix)`. Each tool is named `<prefix>_<name>`, and the group can
 * be listed in a template's `allowedTools` to allow all of its tools.
 *
 * @example
 * ```ts
 * const notes = client.toolGroup("notes");
 * notes.tool({ name: "list", description: "Lists the notes.", run: () => ["todo"] });
 * console.log(notes.toolNames);
 * ```
 */
export class ToolGroup {
  readonly #client: BorrilConnection;
  /** The name prefix, without a trailing separator. */
  readonly prefix: string;
  /** Full names of the tools registered so far. */
  readonly toolNames: string[] = [];

  /**
   * Creates a group; prefer `client.toolGroup(prefix)`.
   *
   * @param client The client that registers the tools.
   * @param prefix The name prefix; trailing `_` and `.` are stripped.
   */
  constructor(client: BorrilConnection, prefix: string) {
    this.#client = client;
    this.prefix = prefix.trim().replace(/[_.]+$/, "");
  }

  /**
   * Registers a copy of a tool whose name is prefixed with the group's prefix.
   *
   * @param existing The tool. Its name, or `options.name`, comes after the prefix.
   * @param options The options to change.
   * @returns The registered tool, under its full name.
   * @throws {BorrilValueError} `permission` is not a known permission.
   */
  tool<Args, Result>(existing: Tool<Args, Result>, options?: ToolOptions): Tool<Args, Result>;
  /**
   * Registers a tool made from a raw JSON Schema under the group's prefix.
   *
   * @param definition The tool, as `tool()` takes it. Its name comes after the prefix.
   * @returns The registered tool, under its full name.
   * @throws {BorrilValueError} `permission` is not a known permission.
   */
  tool<Result>(definition: RawToolDefinition<Result>): Tool<Record<string, unknown>, Result>;
  /**
   * Registers a tool whose name is prefixed with the group's prefix.
   *
   * @param definition The tool, as `tool()` takes it. Its name comes after the prefix.
   * @returns The registered tool, under its full name.
   * @throws {BorrilValueError} `permission` is not a known permission.
   */
  tool<Result, P extends ToolParams = Record<never, never>>(
    definition: ToolDefinition<P, Result>,
  ): Tool<ToolArgs<P>, Result>;
  tool(source: AnyTool | AnyToolDefinition, options: ToolOptions = {}): AnyTool {
    const existing = normalizeTool(source);
    const name = `${this.prefix}_${options.name ?? existing.name}`;
    const registered = this.#client.addTool(tool(existing, { ...options, name }));
    if (!this.toolNames.includes(name)) this.toolNames.push(name);
    return registered;
  }
}

/**
 * The part of `BorrilClient` that connects to the daemon and registers definitions with it.
 *
 * Use `BorrilClient`; this class exists only for it to extend.
 */
export abstract class BorrilConnection {
  /** The sessions this connection may reach, or `null` for every session. */
  readonly scope: ConnectionScope | null;
  /** The uid the daemon's socket must belong to, or `null` for the current user's. */
  readonly trustedDaemonUid: number | null;
  /** The name other terminals see when this client answers an approval. */
  readonly label: string | null;
  /** Path of the daemon's socket, or `null` over stdio or before the default path was looked up. */
  socketPath: string | null;
  /** The daemon's TCP address, or `null` when the client does not connect over TCP. */
  readonly address: string | null;
  #tcp: TcpTarget | null;
  #authToken: string | null;
  #tlsCaFile: string | null;
  #tlsServerName: string | null;
  /** Name the client gives the daemon. */
  hostId: string;
  /** The role this client connects with. */
  role: string;
  /** Whether to join as a host alongside an active host. */
  takeover: boolean;
  /** The host pool this client joins, or `null`. */
  pool: string | null;
  /** Whether the daemon handles this client's requests one at a time. */
  orderedRequests: boolean;
  /** Notification names the daemon does not send to this client. */
  optOutNotifications: string[];
  /** Milliseconds to wait for each daemon reply. */
  rpcTimeoutMs: number;
  /** Milliseconds a turn stream may stay silent before the client checks on its turn. */
  streamIdleTimeoutMs: number | null;
  /** Number of queued events past which a slow subscriber skips deltas. */
  streamQueueSize: number;
  /** Whether the client reconnects after a lost socket. */
  autoReconnect: boolean;
  /** Most connection attempts per reconnect, or `null` for no limit. */
  maxReconnectAttempts: number | null;
  /** Milliseconds one reconnect keeps trying. */
  reconnectTimeoutMs: number;
  /** Receives log messages. */
  logger: Logger;

  /** Id of the running daemon process, or `null` before the first connection. */
  daemonBootId: string | null = null;
  /** Number of this connection within the daemon, or `null` before the first connection. */
  connId: number | null = null;
  /** Work of an earlier daemon process this daemon cleaned up when it started. */
  reapedOrphans: string[] = [];
  /** What the daemon supports, by the daemon's own names. */
  serverCapabilities: Record<string, unknown> = {};
  /** The protocol version in use, or `null` before the first connection. */
  negotiatedProtocolVersion: string | null = null;
  /** Most requests the daemon handles at once for this connection, or `null` for no limit. */
  maxInflightRequests: number | null = null;

  /** @internal */
  _writer: Writable | null = null;
  /** @internal */
  _closing = false;
  /** @internal */
  _lost = false;
  /** @internal */
  _pipes: { readable: Readable; writable: Writable } | null = null;
  /** @internal */
  _managed: ManagedDaemon = { stdio: false, db: null, bin: null, otelFile: null, args: [] };
  /** @internal */
  _managedProcess: ChildProcess | null = null;
  /** @internal */
  readonly _subscribers: Map<string, SubscriberSlot[]>;
  /** @internal */
  readonly _streams: Map<string, SubscriberSlot> = new Map();
  /** @internal */
  readonly _watches: Map<string, WatchSlot[]>;
  /** @internal */
  readonly _proactiveHandlers: Map<string, ProactiveCallback[]> = new Map();
  /** @internal */
  readonly _replyHandlers: Map<string, ReplyCallback[]> = new Map();
  /** @internal */
  readonly _unclaimedProactive: Map<string, ProactiveEvent[]> = new Map();
  /** @internal */
  readonly _unclaimedReplies: Map<string, Reply[]> = new Map();
  /** @internal */
  readonly _proactiveCursors: Map<string, number> = new Map();
  /** @internal */
  _eventLog: string | null = null;
  /** @internal */
  readonly _toolArgsCache: Map<string, Wire> = new Map();
  /** @internal */
  readonly _toolArgsWaiters: Map<string, AbortController> = new Map();
  /** @internal */
  readonly _pending: Map<unknown, PendingRequest> = new Map();
  /** @internal */
  readonly _providers: Map<string, ProviderSpec> = new Map();
  /** @internal */
  readonly _pricing: Map<string, ModelPricing> = new Map();
  /** @internal */
  readonly _skills: Map<string, Skill> = new Map();
  /** @internal */
  readonly _tools: Map<string, AnyTool> = new Map();
  /** @internal */
  readonly _toolOwners: Map<string, object | string> = new Map();
  /** @internal */
  readonly _plugins: Map<string, Plugin> = new Map();
  /** @internal */
  readonly _pluginContents: Map<string, unknown> = new Map();
  /** @internal */
  readonly _pluginsSent: Set<string> = new Set();
  /** @internal */
  readonly _wasmPlugins: Map<string, WasmPlugin> = new Map();
  /** @internal */
  readonly _mcpServers: Map<string, McpServer> = new Map();
  /** @internal */
  readonly _gates: Map<string, GateHandler> = new Map();
  /** @internal */
  readonly _hooks: Map<string, (input: never, callback: CallbackContext) => unknown> = new Map();
  /** @internal */
  _hookTimeoutMs = 15_000;
  /** @internal */
  readonly _hookTimeouts: Map<string, number> = new Map();
  /** @internal */
  readonly _hookOnError: Map<string, HookErrorPolicy> = new Map();
  /** @internal */
  _hooksUnsent = false;
  /** @internal */
  readonly _templates: Map<string, Template> = new Map();
  /** @internal */
  readonly _simpleTemplates: Map<string, Wire> = new Map();
  /** @internal */
  _maxOverloadRetries = MAX_OVERLOAD_RETRIES;
  /** @internal */
  _disconnected: AbortController | null = null;
  /** @internal */
  _rpcSem: Semaphore | null = null;

  readonly #explicitRole: string | null;
  #poolJoined = false;
  readonly #connectLock = new Mutex();
  readonly #closeLock = new Mutex();
  readonly #stderrTail: string[] = [];
  readonly #activeTools: Map<unknown, CallbackTask> = new Map();
  readonly #activeCallbacks: Map<unknown, CallbackTask> = new Map();
  readonly #running: Set<CallbackTask> = new Set();
  readonly #awaitedStreams: Set<string> = new Set();
  readonly #bypassLimit: AsyncLocalStorage<boolean> = new AsyncLocalStorage();
  readonly #linking: AsyncLocalStorage<boolean> = new AsyncLocalStorage();
  readonly #currentTask: AsyncLocalStorage<CallbackTask | null> = new AsyncLocalStorage();
  #hostContext: <R>(fn: () => R) => R = (fn) => fn();
  #hookRegistration: {
    hooks: string[] | null;
    timeoutMs: number | null;
    hookTimeoutsMs: Record<string, number>;
    onError: Record<string, HookErrorPolicy>;
  } = { hooks: null, timeoutMs: null, hookTimeoutsMs: {}, onError: {} };
  #link: Link | null = null;
  #opening: Promise<ConnectionHandshake> | null = null;
  #connecting = false;
  #restoring: Promise<boolean> | null = null;
  #closeSignal = new AbortController();
  #readerDone: Promise<void> = Promise.resolve();
  #stderrDone: Promise<void> = Promise.resolve();
  #processExit: Promise<void> = Promise.resolve();
  #nextRpcId = 1;
  #background = false;
  #work = 0;
  #held = true;

  /**
   * Creates a client that is not connected yet.
   *
   * @param options Connection settings; every one has a default.
   */
  constructor(options: ConnectionOptions = {}) {
    refuseUnknownOptions("BorrilClient", options, CONNECTION_NAMES);
    const socket = options.socket ?? null;
    const attempts = options.maxReconnectAttempts ?? null;
    this.scope = options.scope ?? null;
    this.trustedDaemonUid = options.trustedDaemonUid ?? null;
    this.label = options.label ?? null;
    this.socketPath = socket === null ? null : pathString(socket);
    this.address = options.address ?? null;
    this.#tcp = this.address === null ? null : _parseTcpAddress(this.address);
    this.#authToken = options.authToken ?? null;
    this.#tlsCaFile =
      options.tlsCaFile === undefined || options.tlsCaFile === null
        ? null
        : pathString(options.tlsCaFile);
    this.#tlsServerName = options.tlsServerName ?? null;
    const pool = options.pool ?? null;
    if (pool !== null) {
      if (pool.trim() === "") throw new BorrilValueError("pool must be a non-empty name");
      if (options.role !== undefined && options.role !== null && options.role !== "host") {
        throw new BorrilValueError(`a pool member is a host, not a "${options.role}"`);
      }
    }
    this.pool = pool;
    this.hostId = pool ?? options.hostId ?? "borril-ts";
    this.#explicitRole = pool !== null ? "host" : (options.role ?? null);
    this.role = this.#explicitRole ?? "observer";
    this.takeover = options.takeover ?? false;
    this.orderedRequests = options.orderedRequests ?? false;
    this.optOutNotifications = [...(options.optOutNotifications ?? [])];
    this.rpcTimeoutMs = options.rpcTimeoutMs ?? 30_000;
    this.streamIdleTimeoutMs =
      options.streamIdleTimeoutMs === undefined ? 120_000 : options.streamIdleTimeoutMs;
    this.streamQueueSize = Math.max(MIN_STREAM_QUEUE_SIZE, options.streamQueueSize ?? 512);
    this.autoReconnect = options.autoReconnect ?? false;
    this.maxReconnectAttempts = attempts === null ? null : Math.max(1, attempts);
    this.reconnectTimeoutMs = options.reconnectTimeoutMs ?? 30_000;
    this.logger = options.logger ?? defaultLogger;
    this._subscribers = new WatchedMap(() => this.#updateHold());
    this._watches = new WatchedMap(() => this.#updateHold());
  }

  /**
   * Subscribes to a session's events on the connected daemon.
   *
   * @param instanceId Instance as `templateId:key`.
   * @param options Which events to receive.
   */
  abstract subscribe(
    instanceId: string,
    options?: {
      afterSeq?: number;
      turnId?: string | null;
      subscribeDeltas?: boolean;
      untilTerminal?: boolean;
      streamId?: string | null;
    },
  ): Promise<{
    readonly subscriptionId: string | null;
    readonly activeTurnId: string | null;
    readonly raw: Wire;
  }>;

  /**
   * Cancels a subscription created by `subscribe`.
   *
   * @param subscriptionId The subscription id returned by `subscribe`.
   */
  abstract unsubscribe(subscriptionId: string): Promise<unknown>;

  /** Closes the connection, as `close()` does, at the end of an `await using` block. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /**
   * Returns a group that registers tools under a shared name prefix.
   *
   * Each tool in the group is named `<prefix>_<name>`.
   *
   * @param prefix The name prefix; trailing `_` and `.` are stripped.
   * @returns A new group bound to this client.
   */
  toolGroup(prefix: string): ToolGroup {
    return new ToolGroup(this, prefix);
  }

  /**
   * Queues a provider to register with the daemon on connect.
   *
   * Replaces any provider already added under the same `spec.id`.
   *
   * @param spec The provider to register.
   */
  addProvider(spec: ProviderSpec): void {
    this._providers.set(spec.id, spec);
  }

  /**
   * Queues model prices to register with the daemon on connect.
   *
   * @param modelPattern A model name, `provider:model` or prefix pattern; matching ignores case
   *   and a trailing `*`.
   * @param pricing Prices per million tokens.
   */
  addPricing(modelPattern: string, pricing: ModelPricing): void {
    this._pricing.set(modelPattern, pricing);
  }

  /**
   * Adds a skill to register with the daemon on connect.
   *
   * @param skill The skill. Templates refer to it by `skill.name`.
   */
  addSkill(skill: Skill): void {
    this._skills.set(skill.name, skill);
  }

  /**
   * Adds a plugin to register with the daemon on connect.
   *
   * Its tools and skills are added to the client as well. Adding the same plugin again sends
   * nothing new, including an equal one loaded separately, such as the same directory passed to
   * two agents. A changed plugin under the same name replaces the one added before, and
   * `registerPlugin` sends it to the daemon as a new version.
   *
   * @param plugin The plugin. Templates enable it by `plugin.name`.
   */
  addPlugin(plugin: Plugin): void {
    this.#cachePlugin(plugin, plugin._content());
  }

  /**
   * Queues an agent template to register with the daemon on connect.
   *
   * Replaces any template added before under the same `template.id`. A port with
   * `hasVerifierGate: true` needs a matching `gate` handler when the client connects.
   *
   * @param template The template to register.
   */
  addTemplate(template: Template): void {
    this._templates.set(template.id, template);
  }

  /**
   * Queues an MCP server to register when the client connects.
   *
   * @param server The server to connect, as `registerMcpServer` does.
   */
  addMcpServer(server: McpServer): void {
    this._mcpServers.set(server.name, server);
  }

  /**
   * Adds a tool to the client so it is registered with the daemon on connect.
   *
   * Replaces any tool already added under the same name.
   *
   * @param source A `Tool`, or a definition as `tool()` takes it.
   * @returns The `Tool` added.
   * @throws {BorrilValueError} A tool option is invalid.
   */
  addTool(source: AnyTool | AnyToolDefinition): AnyTool {
    const added = normalizeTool(source);
    this._tools.set(added.name, added);
    return added;
  }

  /**
   * Copies a tool with the given options and adds it to this client.
   *
   * @param existing The tool. Without options it is added as is.
   * @param options The options to change.
   * @returns The tool added.
   * @throws {BorrilValueError} `permission` is not a known permission.
   */
  tool<Args, Result>(existing: Tool<Args, Result>, options?: ToolOptions): Tool<Args, Result>;
  /**
   * Makes a tool from a raw JSON Schema and adds it to this client.
   *
   * @param definition The tool, as `tool()` takes it. Its arguments are not checked.
   * @returns The tool added.
   * @throws {BorrilValueError} `permission` is not a known permission.
   */
  tool<Result>(definition: RawToolDefinition<Result>): Tool<Record<string, unknown>, Result>;
  /**
   * Makes a tool and adds it to this client.
   *
   * Works like the package's `tool()`, and also adds the tool to the client so it is registered
   * with the daemon on connect.
   *
   * @param definition The tool, as `tool()` takes it.
   * @returns The tool added.
   * @throws {BorrilValueError} `permission` is not a known permission.
   *
   * @example
   * ```ts
   * client.tool({
   *   name: "get_weather",
   *   description: "Gets the current weather for a city.",
   *   params: { city: s.string("City name, such as Paris.") },
   *   run: async ({ city }) => ({ city, degrees: 21 }),
   * });
   * ```
   */
  tool<Result, P extends ToolParams = Record<never, never>>(
    definition: ToolDefinition<P, Result>,
  ): Tool<ToolArgs<P>, Result>;
  tool(source: AnyTool | AnyToolDefinition, options: ToolOptions = {}): AnyTool {
    return this.addTool(tool(normalizeTool(source), options));
  }

  /**
   * Registers a verifier gate handler for a template port.
   *
   * The template's port must set `hasVerifierGate: true`. The handler may be sync or async and
   * returns a `GateResult`, a verdict object with `verdict`, or any other value to accept the draft
   * with that value as its normalized output.
   *
   * @param templateId Template the port belongs to.
   * @param portId Port whose drafts the gate checks.
   * @param handler Receives a `GateContext`, the draft output and an abort signal.
   * @returns The handler, unchanged.
   *
   * @example
   * ```ts
   * client.gate("support", "chat", (_context, draft) =>
   *   String(draft).includes("TODO")
   *     ? GateResult.fail("Finish the reply; it still says TODO.")
   *     : GateResult.pass(),
   * );
   * ```
   */
  gate<Handler extends GateHandler>(templateId: string, portId: string, handler: Handler): Handler {
    this._gates.set(`${templateId}:${portId}`, handler);
    return handler;
  }

  /**
   * Registers a hook handler that the daemon runs during turns.
   *
   * The handler may be sync or async. `before_tool` returns an action such as
   * `{ action: "allow" }`, `{ action: "edit_args", args }`, `{ action: "deny", reason }` or
   * `{ action: "suspend", interaction }`; `before_provider_request` returns request overrides such
   * as `extraBody`, `extraHeaders`, `reasoningEffort` and `maxOutputTokens`, or `null`.
   *
   * The daemon learns of the handler when the client connects or an agent starts on it. For agents
   * that already run on a connected client, call `registerHooks` afterwards.
   *
   * @param name One of `before_provider_request`, `before_tool`, `after_tool`, `on_yield`,
   *   `before_compact` and `after_compact`.
   * @param handler Receives the hook's input and an abort signal.
   * @param options Timeout and failure policy of this hook.
   * @returns The handler, unchanged.
   * @throws {BorrilValueError} `name` is unknown, or `onError` is not `"deny"` or `"allow"`.
   *
   * @example
   * ```ts
   * client.hook("before_tool", ({ toolName }) =>
   *   toolName === "delete_note"
   *     ? { action: "deny", reason: "Notes are read-only today." }
   *     : { action: "allow" },
   * );
   * ```
   */
  hook<Name extends HookName>(
    name: Name,
    handler: NoInfer<HookHandler<Name>>,
    options: HookOptions = {},
  ): HookHandler<Name> {
    refuseUnknownOptions("BorrilClient.hook", options, CONNECTION_METHODS.hook);
    checkHookName(name);
    const timeoutMs = options.timeoutMs ?? null;
    const onError = options.onError ?? null;
    if (onError !== null && onError !== "deny" && onError !== "allow") {
      throw new BorrilValueError(`invalid onError '${onError}'; expected 'deny' or 'allow'`);
    }
    const { hooks, hookTimeoutsMs, onError: policies } = this.#hookRegistration;
    if (timeoutMs !== null) {
      this._hookTimeouts.set(name, timeoutMs);
      delete hookTimeoutsMs[name];
    }
    if (onError !== null) {
      this._hookOnError.set(name, onError);
      delete policies[name];
    }
    if (hooks !== null && !hooks.includes(name)) hooks.push(name);
    this._hooks.set(name, handler as (input: never, callback: CallbackContext) => unknown);
    this._hooksUnsent = true;
    return handler;
  }

  /**
   * Connects to the daemon and registers this client's queued definitions.
   *
   * Closes any existing connection first, starts a private `borrild` when the client was created
   * with `local()`, or connects to the Unix socket. It then performs the protocol handshake and,
   * when the role is `"host"`, registers added providers, pricing, skills, tools, plugins, MCP
   * servers, templates and hooks. Handshake details are stored on `daemonBootId`, `connId`,
   * `reapedOrphans`, `serverCapabilities` and `negotiatedProtocolVersion`.
   *
   * A call made while another `connect()` is still running joins it instead of starting a second
   * connection.
   *
   * An open connection keeps the process running until `close()`.
   *
   * @returns The daemon's handshake reply.
   * @throws {BorrilValueError} A template port has `hasVerifierGate: true` without a matching
   *   `gate` handler.
   * @throws {BorrilPermissionError} The socket belongs to another user, anyone could replace it, or
   *   this user may not open it.
   * @throws {BorrilNotFoundError} The socket or the `borrild` binary does not exist.
   * @throws {BorrilRpcError} The daemon rejected the handshake or a registration, such as when
   *   another host is active without `takeover`.
   * @throws {BorrilError} No default socket path was found, nothing listens on the socket or the
   *   managed daemon did not start. `cause` holds the system's error, if there is one.
   *
   * @example
   * ```ts
   * const client = BorrilClient.local();
   * await client.connect();
   * try {
   *   console.log((await client.daemonStats()).version);
   * } finally {
   *   await client.close();
   * }
   * ```
   */
  async connect(): Promise<ConnectionHandshake> {
    return this.#opening ?? this.#startOpening();
  }

  #startOpening(): Promise<ConnectionHandshake> {
    const opening: Promise<ConnectionHandshake> = this.#connectLock
      .run(async () => {
        const open = this._writer !== null || this._managedProcess !== null;
        if (open || this.#restoring !== null) await this.#shutdown();
        else await this.#closeLock.run(async () => {});
        if (this.#opening !== opening) throw new BorrilError("BorrilClient closed");
        return await this.#open();
      })
      .finally(() => {
        if (this.#opening === opening) this.#opening = null;
      });
    this.#opening = opening;
    return opening;
  }

  async #open(): Promise<ConnectionHandshake> {
    this.role = this.#effectiveRole();
    if (this.role === "host") this.#checkGates();

    this._closing = false;
    this._lost = false;
    this.#closeSignal = new AbortController();
    const snapshot = AsyncLocalStorage.snapshot();
    this.#hostContext = (fn) =>
      snapshot(() =>
        principalStorage.run(undefined, () =>
          this.#bypassLimit.run(false, () =>
            this.#linking.run(false, () => this.#currentTask.run(null, fn)),
          ),
        ),
      );
    this.#connecting = true;
    this.#updateHold();
    try {
      const link = await this.#openLink();
      const hello = await this._handshakeAndSync();
      if (link.ended) throw new BorrilConnectionLost("borrild closed connection");
      return this.#handshakeResult(hello);
    } catch (error) {
      const failure = error instanceof BorrilConnectionLost ? await this.#startupFailure() : null;
      await this.#shutdown();
      if (failure === null) throw error;
      throw new BorrilError(failure, { cause: error });
    } finally {
      this.#connecting = false;
      this.#updateHold();
    }
  }

  /**
   * Closes the connection and stops a managed daemon.
   *
   * Aborts the signal of every running tool, gate and hook handler, waits for handlers and
   * callbacks to finish, fails pending requests and subscribers, and stops a private `borrild`
   * process started by `local()`. On a shared daemon it resolves once the daemon has let go of this
   * host, so the application can connect again at once. Safe to call more than once.
   *
   * A tool, gate, hook or callback may call it too. That handler is not aborted and keeps running,
   * but its turn has lost its connection, so its result is dropped.
   *
   * @param options How long to wait for running handlers and for a shared daemon.
   */
  async close(options: CloseOptions = {}): Promise<void> {
    refuseUnknownOptions("BorrilClient.close", options, CONNECTION_METHODS.close);
    this.#opening = null;
    await this.#shutdown(options.drainTimeoutMs);
  }

  async #shutdown(drainTimeoutMs = 2_000): Promise<void> {
    await this.#holding(() =>
      this.#closeLock.run(async () => {
        this._closing = true;
        this._lost = false;
        this.#closeSignal.abort();

        const current = this.#currentTask.getStore();
        const running = [...this.#running].filter((task) => task !== current);
        for (const task of running) task.cancel();
        if (running.length > 0) {
          await settledWithin(Promise.all(running.map((task) => task.finished)), drainTimeoutMs);
        }
        for (const task of running) this.#running.delete(task);
        this.#activeTools.clear();
        this.#activeCallbacks.clear();

        await this.#finishLink(drainTimeoutMs);
        this._failPendingAndCloseSubscribers(new BorrilError("BorrilClient closed"));
        await this.#restoring;
        await this.#finishLink(drainTimeoutMs);
        this._disconnected = null;
        await this.#stopProcess();
        await this.#readerDone;
      }),
    );
  }

  /**
   * Registers a provider with the connected daemon and keeps it for reconnects.
   *
   * @param spec The provider to register.
   * @returns The daemon's reply.
   * @throws {BorrilRpcError} The daemon rejected the provider, for example an unknown kind, a
   *   missing API key, a disallowed environment variable or invalid scripted replies.
   */
  async registerProvider(spec: ProviderSpec): Promise<ProviderRegistration> {
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("registry.register_provider", spec.toWire()),
      () => this.addProvider(spec),
    );
    return { ok: reply.ok === true, id: text(reply.id), kind: text(reply.kind) };
  }

  /**
   * Registers model prices on the connected daemon and keeps them for reconnects.
   *
   * @param modelPattern A model name, `provider:model` or prefix pattern; matching ignores case
   *   and a trailing `*`.
   * @param pricing Prices per million tokens.
   * @returns The daemon's reply.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async registerPricing(modelPattern: string, pricing: ModelPricing): Promise<PricingRegistration> {
    const params = { model_pattern: modelPattern, pricing: pricing.toWire() };
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("registry.register_pricing", params),
      () => this.addPricing(modelPattern, pricing),
    );
    return { ok: reply.ok === true, modelPattern: text(reply.model_pattern) };
  }

  /**
   * Registers a skill with the connected daemon.
   *
   * Registering the same skill again does nothing. A changed skill under the same name becomes a
   * new version: templates registered afterwards use it, and templates registered before keep the
   * version they were registered with. Sessions already loaded keep theirs until they hibernate.
   *
   * @param skill The skill. Templates refer to it by `skill.name`.
   * @returns The daemon's reply.
   * @throws {BorrilRpcError} The daemon rejected the skill, for example because a resource path is
   *   invalid.
   */
  async registerSkill(skill: Skill): Promise<SkillRegistration> {
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("registry.register_skill", skill.toWire()),
      () => this.addSkill(skill),
    );
    return {
      ok: reply.ok === true,
      id: text(reply.id),
      sha256: text(reply.sha256),
      digest: text(reply.digest),
      changed: reply.changed === true,
    };
  }

  /**
   * Registers a host tool on the connected daemon.
   *
   * Sends the tool's definition so the daemon can invoke it on this connection, then adds the tool
   * to the client as `addTool` does.
   *
   * @param source A `Tool`, or a definition as `tool()` takes it.
   * @returns The daemon's reply.
   * @throws {BorrilValueError} A tool option is invalid.
   * @throws {BorrilRpcError} The daemon rejected the tool or this connection cannot register tools.
   */
  async registerTool(source: AnyTool | AnyToolDefinition): Promise<ToolRegistration> {
    const registered = normalizeTool(source);
    const params = {
      name: registered.name,
      description: registered.description,
      params_schema: registered.paramsSchema,
      concurrency: registered.concurrency,
      trust: registered.trust,
      deferred: registered.deferred,
      timeout_ms: registered.timeoutMs,
      permission: registered.permission,
      recovery: registered.recovery,
    };
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("registry.register_tool", params),
      () => this.addTool(registered),
    );
    return { ok: reply.ok === true, name: text(reply.name) };
  }

  /**
   * Registers a plugin, with its tools and skills, on the connected daemon.
   *
   * A plugin is sent once per connection: registering the same plugin again, for example from a
   * second agent sharing this client, does nothing. A plugin that changed since this client last
   * sent it, such as one loaded again from an edited directory, becomes a new version: templates
   * registered afterwards enable it, and templates and sessions loaded before keep the version
   * they have.
   *
   * @param plugin The plugin. Templates enable it by `plugin.name`.
   * @returns The daemon's reply.
   * @throws {BorrilRpcError} The daemon rejected a tool, a skill or the plugin, for example because
   *   a plugin built into the daemon or loaded from WebAssembly has that name.
   */
  async registerPlugin(plugin: Plugin): Promise<PluginRegistration> {
    const content = plugin._content();
    if (
      this._pluginsSent.has(plugin.name) &&
      isDeepStrictEqual(this._pluginContents.get(plugin.name), content)
    ) {
      this.#cachePlugin(plugin, content);
      return { ok: true, name: plugin.name, changed: false };
    }
    const reply = await this.#keepUnlessRejected(
      async () => {
        for (const item of plugin.tools) await this.registerTool(item);
        for (const skill of [...plugin.skills, ...plugin.pinnedSkills]) {
          await this.registerSkill(skill);
        }
        return this._rpc("registry.register_plugin", plugin.toWire());
      },
      () => this.#cachePlugin(plugin, content),
    );
    this._pluginsSent.add(plugin.name);
    return { ok: reply.ok === true, name: text(reply.name), changed: reply.changed === true };
  }

  /**
   * Loads a WebAssembly plugin into the connected daemon.
   *
   * The daemon compares the module's content and limits with the loaded version of the plugin its
   * manifest names. The same content and limits, from any path, change nothing. Anything else
   * becomes a new version of the plugin, which templates registered afterwards use, such as agents
   * started after this call; agents already started keep the version they were registered with. The
   * plugin is loaded again after a reconnect.
   *
   * @param plugin A `WasmPlugin` or the path to a `.wasm` file.
   * @returns The plugin, with `name` set from its manifest. Templates enable it by that name.
   * @throws {BorrilRpcError} The file cannot be read, is not a valid plugin, a built-in or host
   *   plugin already has its name, or a limit is out of bounds.
   */
  async loadWasmPlugin(plugin: WasmPlugin | string | URL): Promise<WasmPlugin> {
    const wasm = isWasmPlugin(plugin) ? plugin : new WasmPlugin(plugin);
    const reply = await this._rpc("registry.load_wasm_plugin", wasm.toWire());
    wasm.name = text(reply.name);
    this._wasmPlugins.delete(wasm.path);
    this._wasmPlugins.set(wasm.path, wasm);
    return wasm;
  }

  /**
   * Connects the daemon to an MCP server and offers its tools to agents.
   *
   * The server becomes a plugin named `mcp-NAME`, which templates enable like any other plugin. It
   * is registered again after a reconnect; the same settings keep the daemon's running connection.
   *
   * @param server The server to connect.
   * @returns The daemon's reply.
   * @throws {BorrilRpcError} The daemon could not reach the server, the server does not offer a
   *   listed tool, or a setting is invalid.
   */
  async registerMcpServer(server: McpServer): Promise<McpServerRegistration> {
    const reply = await this._rpc("registry.register_mount", server.toWire());
    this.addMcpServer(server);
    return {
      ok: reply.ok === true,
      id: text(reply.id),
      changed: reply.changed === true,
      tools: Array.isArray(reply.tools) ? reply.tools.map(String) : null,
    };
  }

  /**
   * Registers an agent template on the connected daemon.
   *
   * Replaces any template with the same id. A template is an immutable snapshot: new sessions use
   * the new registration, while loaded sessions keep the snapshot they started with until they
   * hibernate. An allowed tool given as a `Tool` or definition is registered first and replaces
   * another tool of its name; a `ToolGroup` or name refers to tools that are registered already.
   *
   * @param template The template to register.
   * @returns The daemon's reply.
   * @throws {BorrilValueError} A port has `hasVerifierGate: true` without a matching `gate` handler,
   *   or an agent on this client has a different tool of the same name.
   * @throws {TypeError} An `allowedTools` entry is unsupported.
   * @throws {BorrilRpcError} The daemon rejected the template, for example because it names an
   *   unregistered tool, skill or mount, or this connection cannot register templates.
   */
  async registerTemplate(template: Template): Promise<TemplateRegistration> {
    this.#checkTemplateGates(template);
    for (const entry of toolsIn(template)) await this.#registerTemplateTool(entry);
    return this.#sendTemplate(template, null);
  }

  async #registerTemplateTool(entry: AnyTool | AnyToolDefinition): Promise<string> {
    const given = normalizeTool(entry);
    const held = this._tools.get(given.name);
    if (held !== undefined) {
      if (held === entry || held._receiver === entry) return given.name;
      if (this._toolOwners.has(given.name) && !runsSameFunction(held, given)) {
        throw new BorrilValueError(
          `an agent on this client already has a different tool named '${given.name}'; agents ` +
            "and templates on one client share tools by name, so give the tools different names",
        );
      }
    }
    await this.registerTool(given);
    return given.name;
  }

  /**
   * Creates or replaces a template from a model and a list of tools.
   *
   * Tools and skills given as objects are registered first if needed, and replace others of the
   * same name.
   *
   * @param options The template; `id` and `model` are required.
   * @returns The daemon's reply.
   * @throws {BorrilValueError} Two handler commands' names differ only in `-`, `_` or `.`, an agent on
   *   this client has a different tool of the same name, `basePrompt` or `environment` is not a
   *   known mode or a `CustomPrompt`, `permissionMode` is not a permission mode, or a limit is out
   *   of range.
   * @throws {TypeError} An entry of `tools` or `plugins` is unsupported, or a limit has the wrong
   *   type.
   * @throws {BorrilRpcError} The daemon rejected the template, for example because it names an
   *   unregistered tool or skill.
   * @throws {BorrilProtocolError} `utilityModel` is set and the daemon speaks a protocol below 0.17.
   *
   * @example
   * ```ts
   * await client.upsertTemplate({
   *   id: "support",
   *   model: "anthropic/claude-sonnet-5-5",
   *   instructions: "Answer in one paragraph.",
   * });
   * ```
   */
  async upsertTemplate(options: UpsertTemplateOptions): Promise<SimpleTemplateRegistration> {
    refuseUnknownOptions("BorrilClient.upsertTemplate", options, UPSERT_TEMPLATE_NAMES);
    const utilityModel = options.utilityModel ?? null;
    if (utilityModel !== null) {
      this._requireProtocol("utilityModel", SESSION_GRANT_AND_UTILITY_PROTOCOL);
    }
    const toolNames: string[] = [];
    for (const entry of options.tools ?? []) {
      if (typeof entry === "string") {
        toolNames.push(entry);
      } else if (isObject(entry)) {
        toolNames.push(await this.#registerTemplateTool(entry));
      } else {
        throw new TypeError(`Unsupported tool entry: ${String(entry)}`);
      }
    }
    const skills = await this.#skillNames(options.skills);
    const pinnedSkills = await this.#skillNames(options.pinnedSkills);
    const params: Wire = {
      id: options.id,
      model: options.model,
      instructions: options.instructions ?? "",
      tools: toolNames,
      port_id: options.portId ?? "chat",
      stream_mode: options.streamMode ?? StreamMode.LIVE_TEXT,
      version: options.version ?? "0.1.0",
      ...(skills.length > 0 && { available_skills: skills }),
      ...(pinnedSkills.length > 0 && { pinned_skills: pinnedSkills }),
      ...promptToWire({
        basePrompt: options.basePrompt,
        purpose: options.purpose,
        projectInstructions: options.projectInstructions,
        environment: options.environment,
        surface: options.surface,
      }),
    };
    const plugins: string[] = [];
    for (const entry of options.plugins ?? []) {
      if (isPlugin(entry)) {
        await this.registerPlugin(entry);
        plugins.push(entry.name);
      } else if (isWasmPlugin(entry)) {
        plugins.push(text((await this.loadWasmPlugin(entry)).name));
      } else if (typeof entry === "string") {
        plugins.push(entry);
      } else {
        throw new TypeError(`Unsupported plugin entry: ${String(entry)}`);
      }
    }
    if (plugins.length > 0) params.plugins = plugins;
    const { notebook } = options;
    const mode = options.permissionMode ?? null;
    const optional: Wire = {
      notebook: isNotebookConfig(notebook) ? notebook.toWire() : notebook,
      fallback_model: options.fallbackModel,
      utility_model: utilityModel,
      reasoning_effort: options.reasoningEffort,
      output_schema: options.outputSchema,
      ...wrapUpToWire({
        warningAt: options.wrapUpWarningAt,
        allowanceUsd: options.wrapUpAllowanceUsd,
        steps: options.wrapUpSteps,
        noticeAmounts: options.wrapUpNoticeAmounts,
      }),
      max_steps_per_turn: limitToWire("maxStepsPerTurn", options.maxStepsPerTurn, { minimum: 1 }),
      max_turn_spend_microdollars: usdToWire("maxTurnSpendUsd", options.maxTurnSpendUsd),
      max_turn_model_calls: limitToWire("maxTurnModelCalls", options.maxTurnModelCalls, {
        minimum: 1,
      }),
      max_subagent_depth: limitToWire("maxSubagentDepth", options.maxSubagentDepth),
      max_context_tokens: options.maxContextTokens,
      idle_evict_ms: options.idleEvictMs,
      time: options.time?.toWire(),
      permission_mode: mode === null ? null : permissionMode(mode),
      judge_model: options.judgeModel,
    };
    for (const [key, value] of Object.entries(optional)) {
      if (value !== undefined && value !== null) params[key] = value;
    }
    if (options.switchableModels?.length) params.switchable_models = [...options.switchableModels];
    if (options.compactAtTokens !== undefined) params.compact_at_tokens = options.compactAtTokens;
    if (options.subagents?.length) params.subagents = [...options.subagents];
    if (options.manageSubagents) params.manage_subagents = true;
    if (options.commands?.length) {
      const handlers = options.commands.flatMap((entry) => entry.handler ?? []);
      if (new Set(handlers.map((handler) => handler.name)).size !== handlers.length) {
        throw new BorrilValueError(
          "two handler commands differ only in '-', '_' or '.'; rename one of them",
        );
      }
      for (const handler of handlers) {
        if (this._tools.get(handler.name) !== handler) await this.registerTool(handler);
      }
      params.commands = options.commands.map((entry) => entry.toWire());
    }
    if (options.disabledCommands?.length) params.disabled_commands = [...options.disabledCommands];
    return this.#sendSimpleTemplate(options.id, params, null);
  }

  /**
   * Registers this client's hook handlers on the connected daemon.
   *
   * A reconnect repeats the last registration, with any handler added by `hook` since.
   *
   * @param hooks Hook names to enable; left out, every hook registered with `hook`.
   * @param options Timeouts and failure policies.
   * @returns The daemon's reply.
   * @throws {BorrilValueError} A hook name is not one of the supported hooks.
   * @throws {BorrilRpcError} The daemon rejected the registration, for example an invalid policy or
   *   a connection that cannot register hooks.
   */
  async registerHooks(
    hooks: readonly string[] | null = null,
    options: RegisterHooksOptions = {},
  ): Promise<HooksRegistration> {
    refuseUnknownOptions("BorrilClient.registerHooks", options, CONNECTION_METHODS.registerHooks);
    const names = hooks === null ? [...this._hooks.keys()].sort() : [...hooks];
    names.forEach(checkHookName);
    const timeouts = { ...Object.fromEntries(this._hookTimeouts), ...options.hookTimeoutsMs };
    const policies = { ...Object.fromEntries(this._hookOnError), ...options.onError };
    const params: Wire = { hooks: names, timeout_ms: options.timeoutMs ?? this._hookTimeoutMs };
    if (Object.keys(timeouts).length > 0) params.hook_timeouts_ms = timeouts;
    if (Object.keys(policies).length > 0) params.on_error = policies;
    this._hooksUnsent = false;
    const known = new Set(this._hooks.keys());
    const reply = await this._rpc("registry.register_hooks", params).catch((error: unknown) => {
      this._hooksUnsent = true;
      throw error;
    });
    for (const name of this._hooks.keys()) {
      if (!known.has(name) && !names.includes(name)) names.push(name);
    }
    this.#hookRegistration = {
      hooks: hooks === null ? null : names,
      timeoutMs: options.timeoutMs ?? null,
      hookTimeoutsMs: { ...options.hookTimeoutsMs },
      onError: { ...options.onError },
    };
    return {
      ok: reply.ok === true,
      hooks: Array.isArray(reply.hooks) ? reply.hooks.map(String) : [],
      timeoutMs: Number(reply.timeout_ms),
    };
  }

  /** @internal */
  _setBackground(background: boolean): void {
    this.#background = background;
    this.#updateHold();
  }

  #updateHold(): void {
    const hold =
      !this.#background ||
      this.#work > 0 ||
      this.#connecting ||
      this.#restoring !== null ||
      this.#running.size > 0 ||
      this._subscribers.size > 0 ||
      this._watches.size > 0;
    if (hold === this.#held) return;
    this.#held = hold;
    this.#applyHold();
  }

  #applyHold(): void {
    const child = this._managedProcess;
    if (this.#held) child?.ref();
    else child?.unref();
    for (const stream of new Set([this.#link?.readable, this.#link?.writable, child?.stderr])) {
      const handle = stream as Partial<Socket> | null | undefined;
      if (!handle || handle.destroyed) continue;
      if (this.#held) handle.ref?.();
      else handle.unref?.();
    }
  }

  async #holding<T>(work: () => Promise<T>): Promise<T> {
    this.#work += 1;
    this.#updateHold();
    try {
      return await work();
    } finally {
      this.#work -= 1;
      this.#updateHold();
    }
  }

  #effectiveRole(): string {
    if (this.#explicitRole !== null) return this.#explicitRole;
    const definitions = [
      this._tools,
      this._gates,
      this._hooks,
      this._templates,
      this._simpleTemplates,
      this._providers,
      this._skills,
      this._plugins,
      this._wasmPlugins,
      this._mcpServers,
      this._pricing,
    ];
    const hosts = this._managed.bin !== null || definitions.some((entries) => entries.size > 0);
    return hosts ? "host" : "observer";
  }

  #checkGates(): void {
    for (const template of this._templates.values()) this.#checkTemplateGates(template);
  }

  #checkTemplateGates(template: Template): void {
    for (const port of template.ports) {
      if (port.hasVerifierGate && !this._gates.has(`${template.id}:${port.id}`)) {
        throw new BorrilValueError(
          `Template '${template.id}' port '${port.id}' has hasVerifierGate: true ` +
            `but no gate('${template.id}', '${port.id}', ...) handler is registered`,
        );
      }
    }
  }

  #resolveTemplateTools(template: Template): string[] {
    if (template.allowedTools === null) {
      return [...this._tools.keys()].filter((name) => !name.startsWith(HANDLER_TOOL_PREFIX));
    }
    const names = new Set<string>();
    for (const entry of template.allowedTools as readonly unknown[]) {
      if (typeof entry === "string") {
        names.add(entry);
      } else if (isObject(entry) && Array.isArray(entry.toolNames)) {
        for (const name of entry.toolNames) names.add(String(name));
      } else if (isObject(entry) && typeof entry.name === "string") {
        names.add(entry.name);
      } else {
        throw new TypeError(`Unsupported allowedTools entry: ${String(entry)}`);
      }
    }
    return [...names];
  }

  async #skillNames(entries: readonly (string | Skill)[] | null | undefined): Promise<string[]> {
    const names: string[] = [];
    for (const entry of entries ?? []) {
      if (typeof entry === "string") {
        names.push(entry);
        continue;
      }
      if (!isDeepStrictEqual(this._skills.get(entry.name), entry)) await this.registerSkill(entry);
      names.push(entry.name);
    }
    return names;
  }

  async #keepUnlessRejected(send: () => Promise<Wire>, keep: () => unknown): Promise<Wire> {
    let rejected = false;
    try {
      return await send();
    } catch (error) {
      rejected = error instanceof BorrilRpcError;
      throw error;
    } finally {
      if (!rejected) keep();
    }
  }

  #cachePlugin(plugin: Plugin, content: unknown): void {
    if (!isDeepStrictEqual(this._pluginContents.get(plugin.name), content)) {
      this._pluginContents.set(plugin.name, content);
      this._pluginsSent.delete(plugin.name);
    }
    this._plugins.set(plugin.name, plugin);
    for (const item of plugin.tools) this.addTool(item);
    for (const skill of [...plugin.skills, ...plugin.pinnedSkills]) this.addSkill(skill);
  }

  async #sendTemplate(
    template: Template,
    protocolVersion: string | null,
  ): Promise<TemplateRegistration> {
    this.#checkTemplateGates(template);
    for (const entry of toolsIn(template)) {
      if (!this._tools.has(entry.name)) await this.registerTool(entry);
    }
    const wire = template.toWire(this.#resolveTemplateTools(template));
    const version = protocolVersion ?? this.negotiatedProtocolVersion;
    const params = { ...wire, budget_policy: fitCompaction(object(wire.budget_policy), version) };
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("registry.register_template", params),
      () => this.addTemplate(template),
    );
    return { ok: reply.ok === true, id: text(reply.id) };
  }

  async #sendSimpleTemplate(
    id: string,
    params: Wire,
    protocolVersion: string | null,
  ): Promise<SimpleTemplateRegistration> {
    if (params.utility_model !== undefined && params.utility_model !== null) {
      this._requireProtocol("utilityModel", SESSION_GRANT_AND_UTILITY_PROTOCOL, {
        negotiated: protocolVersion,
      });
    }
    const fitted = fitCompaction(params, protocolVersion ?? this.negotiatedProtocolVersion);
    const reply = await this.#keepUnlessRejected(
      () => this._rpc("template.upsert", fitted),
      () => this._simpleTemplates.set(id, params),
    );
    return {
      ok: reply.ok === true,
      id: text(reply.id ?? id),
      portId: text(reply.port_id),
      provider: text(reply.provider),
      model: text(reply.model),
    };
  }

  /** @internal */
  async _registerDefinitions(definitions: Definitions): Promise<void> {
    const version = definitions.protocolVersion ?? null;
    for (const spec of definitions.providers ?? []) await this.registerProvider(spec);
    for (const [pattern, pricing] of definitions.pricing ?? []) {
      await this.registerPricing(pattern, pricing);
    }
    for (const skill of definitions.skills ?? []) await this.registerSkill(skill);
    for (const item of definitions.tools ?? []) await this.registerTool(item);
    for (const plugin of definitions.plugins ?? []) await this.registerPlugin(plugin);
    for (const wasm of definitions.wasmPlugins ?? []) await this.loadWasmPlugin(wasm);
    for (const server of definitions.mcpServers ?? []) await this.registerMcpServer(server);
    if (definitions.includeHooks) {
      const { hooks, ...options } = this.#hookRegistration;
      await this.registerHooks(hooks, options);
    }
    for (const template of definitions.templates ?? []) await this.#sendTemplate(template, version);
    for (const [id, params] of definitions.simpleTemplates ?? []) {
      await this.#sendSimpleTemplate(id, params, version);
    }
  }

  /** @internal */
  _requireProtocol(
    feature: string,
    required: string,
    options: { negotiated?: string | null } = {},
  ): void {
    const version = options.negotiated ?? this.negotiatedProtocolVersion;
    if (version !== null && protocolBelow(version, required)) {
      throw new BorrilProtocolError(feature, required, version);
    }
  }

  /** @internal */
  _daemonFlags(): string[] | null {
    return this._managed.bin === null ? null : this.#commonFlags();
  }

  #commonFlags(): string[] {
    const { db, otelFile, args } = this._managed;
    const otel = otelFile === null ? [] : ["--otel-file", otelFile];
    return ["--db", db || ":memory:", ...otel, ...args];
  }

  /** @internal */
  async _overPipes(
    readable: Readable,
    writable: Writable,
    work: () => Promise<void>,
  ): Promise<void> {
    const { _managed: managed, autoReconnect } = this;
    this._pipes = { readable, writable };
    this._managed = { ...managed, bin: null, stdio: false };
    this.autoReconnect = false;
    try {
      await work();
    } finally {
      this._managed = managed;
      this.autoReconnect = autoReconnect;
      this._pipes?.readable.destroy();
      this._pipes?.writable.destroy();
      this._pipes = null;
    }
  }

  /** @internal */
  async _waitDisconnected(): Promise<void> {
    await this.#readerDone;
  }

  /** @internal */
  async _drainStderr(stream: Readable): Promise<void> {
    let parts: Buffer[] = [];
    let size = 0;
    const flush = () => {
      const line = size > MAX_STDERR_LINE_BYTES ? "" : Buffer.concat(parts).toString().trimEnd();
      parts = [];
      size = 0;
      if (line) this.#logDaemonLine(line);
    };
    const add = (piece: Buffer) => {
      size += piece.length;
      if (size > MAX_STDERR_LINE_BYTES) parts = [];
      else parts.push(piece);
    };
    try {
      for await (const data of stream) {
        let rest: Buffer = Buffer.from(data);
        for (let end = rest.indexOf(0x0a); end !== -1; end = rest.indexOf(0x0a)) {
          add(rest.subarray(0, end));
          flush();
          rest = rest.subarray(end + 1);
        }
        add(rest);
      }
      flush();
    } catch {
      return;
    }
  }

  #logDaemonLine(line: string): void {
    const { level, message, fields } = parseDaemonLogLine(line);
    this.#stderrTail.push(message);
    if (this.#stderrTail.length > STDERR_TAIL_LINES) this.#stderrTail.shift();
    this.#log(level, message, this.logger === defaultLogger ? undefined : fields);
  }

  #log(level: keyof Logger, message: string, fields?: Wire): void {
    try {
      if (fields === undefined) this.logger[level](message);
      else this.logger[level](message, fields);
    } catch {
      return;
    }
  }

  /** @internal */
  _recentStderr(): string {
    return this.#stderrTail.join("\n");
  }

  async #spawnDaemon(bin: string, args: string[], stdio: boolean): Promise<ChildProcess> {
    let child: ChildProcess;
    try {
      child = spawn(bin, [...args, "--log-format", "json", ...this.#commonFlags()], {
        detached: stdio,
        stdio: stdio ? ["pipe", "pipe", "pipe"] : ["ignore", "ignore", "pipe"],
      });
    } catch (error) {
      if (!(error instanceof Error)) throw error;
      throw systemError(`cannot start borrild at ${bin}`, error);
    }
    const exited = new Promise<void>((resolve) => {
      child.once("exit", () => resolve());
    });
    const failed = await new Promise<Error | null>((resolve) => {
      child.once("spawn", () => resolve(null));
      child.on("error", resolve);
    });
    if (failed !== null) throw systemError(`cannot start borrild at ${bin}`, failed);
    this._managedProcess = child;
    this.#processExit = exited;
    this.#stderrTail.length = 0;
    if (child.stderr !== null) this.#stderrDone = this._drainStderr(child.stderr);
    return child;
  }

  async #openLink(): Promise<Link> {
    this._disconnected = new AbortController();
    const { readable, writable } = await this.#openTransport();
    const link = new Link(readable, writable);
    if (this._closing) {
      link.destroy();
      throw new BorrilError("BorrilClient closed");
    }
    this.#link = link;
    this._writer = writable;
    this.#applyHold();
    this.#readerDone = this.#hostContext(() => this.#readLink(link));
    return link;
  }

  async #openTransport(): Promise<{ readable: Readable; writable: Writable }> {
    if (this._pipes !== null) {
      const pipes = this._pipes;
      this._pipes = null;
      return pipes;
    }
    const { bin, stdio } = this._managed;
    if (bin !== null && this._managedProcess === null) {
      if (stdio) {
        const parent = ["--stdio", "--parent-pid", String(process.pid)];
        const child = await this.#spawnDaemon(bin, parent, true);
        if (child.stdin === null || child.stdout === null) {
          throw new BorrilError(`borrild at ${bin} started without its pipes`);
        }
        return { readable: child.stdout, writable: child.stdin };
      }
      if (this.socketPath === null) throw new BorrilError("a managed borrild needs a socket path");
      const child = await this.#spawnDaemon(bin, ["--socket", this.socketPath], false);
      if (!(await this.#socketReady(this.socketPath, child))) {
        await sleep(50);
        throw new BorrilError(
          `managed borrild failed to start on ${this.socketPath}: ${this._recentStderr()}`,
        );
      }
    }
    if (this.#tcp !== null) {
      const socket = await connectTcpSocket(
        this.#tcp,
        { ca: this.#tlsCaFile, servername: this.#tlsServerName },
        this.#closeSignal.signal,
        this.rpcTimeoutMs,
      );
      return { readable: socket, writable: socket };
    }
    this.socketPath ??= defaultSocketPath();
    const identity = _verifySocketOwner(this.socketPath, this.trustedDaemonUid);
    const socket = await connectSocket(this.socketPath, this.#closeSignal.signal);
    try {
      _verifySameSocket(this.socketPath, this.trustedDaemonUid, identity);
    } catch (error) {
      socket.destroy();
      throw error;
    }
    return { readable: socket, writable: socket };
  }

  async #socketReady(path: string, child: ChildProcess): Promise<boolean> {
    const started = performance.now();
    for (;;) {
      if (existsSync(path) && (await this.#listens(path))) return true;
      if (child.exitCode !== null || child.signalCode !== null || this._closing) return false;
      const elapsed = performance.now() - started;
      if (elapsed >= this.rpcTimeoutMs) return false;
      await sleep(Math.min(Math.max(elapsed / 10, 1), 25), this.#closeSignal.signal);
    }
  }

  async #listens(path: string): Promise<boolean> {
    try {
      const socket = await connectSocket(path, this.#closeSignal.signal);
      socket.destroy();
      return true;
    } catch (error) {
      const cause = error instanceof Error ? error.cause : null;
      const code = cause instanceof Error && "code" in cause ? cause.code : null;
      return code !== "ECONNREFUSED" && code !== "ENOENT" && !this._closing;
    }
  }

  async #finishLink(drainTimeoutMs: number): Promise<void> {
    const link = this.#link;
    this.#link = null;
    this._writer = null;
    if (link === null) return;
    await link.finish();
    if (this._managedProcess === null && !link.ended) {
      await settledWithin(this.#readerDone, drainTimeoutMs);
    }
    if (this._managedProcess === null || !this._managed.stdio) link.destroy();
  }

  #dropLink(): void {
    this.#link?.destroy();
    this.#link = null;
    this._writer = null;
  }

  async #stopProcess(): Promise<void> {
    const child = this._managedProcess;
    if (child === null) return;
    if (child.exitCode === null && child.signalCode === null) {
      if (!this._managed.stdio) child.kill("SIGTERM");
      if (!(await settledWithin(this.#processExit, EXIT_TIMEOUT_MS))) {
        child.kill("SIGTERM");
        if (!(await settledWithin(this.#processExit, TERMINATE_TIMEOUT_MS))) {
          child.kill("SIGKILL");
          await this.#processExit;
        }
      }
    }
    await settledWithin(this.#stderrDone, LAST_LOG_LINES_TIMEOUT_MS);
    this._managedProcess = null;
    for (const stream of [child.stdin, child.stdout, child.stderr]) stream?.destroy();
  }

  async #startupFailure(): Promise<string | null> {
    const { bin } = this._managed;
    if (this._managedProcess === null) return null;
    if (!(await settledWithin(this.#processExit, STARTUP_FAILURE_TIMEOUT_MS))) return null;
    if (!(await settledWithin(this.#stderrDone, STARTUP_FAILURE_TIMEOUT_MS))) return null;
    const reason = this.#stderrTail.at(-1) ?? "no error output";
    const message = `borrild at ${bin} exited at startup: ${reason}`;
    if (!reason.includes("newer than this build")) return message;
    const fix =
      bin === _bundledBin("borrild")
        ? `upgrade the SDK with \`${_sdkUpgradeCommand()}\``
        : `upgrade borrild with \`${INSTALL_SCRIPT}\``;
    return `${message}; ${fix}`;
  }

  #setMaxInflight(raw: unknown): void {
    const limit = typeof raw === "number" && Number.isInteger(raw) && raw > 0 ? raw : null;
    if (limit === null) this._rpcSem = null;
    else if (this._rpcSem === null || this.maxInflightRequests !== limit) {
      this._rpcSem = new Semaphore(limit);
    }
    this.maxInflightRequests = limit;
  }

  /** @internal */
  _versionMismatch(error: BorrilRpcError): BorrilRpcError {
    const found = /daemon supports '(\d+\.\d+)'\.\.='(\d+\.\d+)'/.exec(error.message);
    const [, oldest, newest] = found ?? [];
    if (
      oldest === undefined ||
      newest === undefined ||
      !error.message.includes("unsupported protocol_version")
    ) {
      return error;
    }
    const { bin } = this._managed;
    const install = `${INSTALL_SCRIPT} -s -- --release v${SDK_VERSION}`;
    const inCli = bin === null ? this.socketPath === null && this.address === null : cliHint(bin);
    const ownCli = isFile(join(dirname(PACKAGE_ROOT), ".bin", "borril"));
    let where = `the borrild serving ${this.address ?? this.socketPath}`;
    if (inCli) where = "the borril command running this agent";
    else if (bin !== null) where = `borrild at ${bin}`;
    const span = `protocol ${oldest}..${newest}`;
    const need = `borril SDK ${SDK_VERSION} (protocol ${MIN_PROTOCOL_VERSION}..${PROTOCOL_VERSION})`;
    const old = protocolBelow(newest, MIN_PROTOCOL_VERSION);
    let fix: string;
    if (inCli && ownCli) {
      fix = "run the project's own with `npx borril`";
    } else if (!old) {
      fix = `upgrade the SDK with \`${_sdkUpgradeCommand()}\``;
    } else if (inCli) {
      fix = "upgrade it with `borril upgrade`";
    } else if (bin === null) {
      fix = `restart it with borrild ${SDK_VERSION}, installed by \`${install}\``;
    } else if (!process.env.BORRILD_BIN) {
      fix = `install the matching daemon with \`${install}\``;
    } else if (_bundledBin("borrild") !== null) {
      fix = "unset BORRILD_BIN to use the daemon bundled with the SDK";
    } else {
      fix = `point BORRILD_BIN at borrild ${SDK_VERSION}, installed by \`${install}\``;
    }
    const message = old
      ? `${where} (${span}) is too old for ${need}; ${fix}`
      : `${where} (${span}) is newer than ${need} supports; ${fix}`;
    return new BorrilRpcError(error.code, message, error.data);
  }

  /** @internal */
  _applyHello(hello: Wire): void {
    this._adoptEventLog(hello.event_log);
    this.daemonBootId = textOrNull(hello.daemon_boot_id);
    this.connId = typeof hello.conn_id === "number" ? hello.conn_id : null;
    this.reapedOrphans = Array.isArray(hello.reaped_orphans)
      ? hello.reaped_orphans.map(String)
      : [];
    this.serverCapabilities = { ...object(hello.capabilities) };
    this.negotiatedProtocolVersion = textOrNull(hello.protocol_version);
    this.#setMaxInflight(hello.max_inflight_requests);
  }

  #handshakeResult(hello: Wire): ConnectionHandshake {
    return {
      protocolVersion: text(hello.protocol_version),
      serverProtocolVersion: text(hello.server_protocol_version),
      minProtocolVersion: text(hello.min_protocol_version),
      hostId: text(hello.host_id),
      role: text(hello.role),
      connId: Number(hello.conn_id),
      daemonBootId: text(hello.daemon_boot_id),
      eventLog: textOrNull(hello.event_log),
      reapedOrphans: this.reapedOrphans,
      maxInflightRequests: this.maxInflightRequests,
      capabilities: this.serverCapabilities,
      raw: hello,
    };
  }

  #scopeToWire(): Wire | null {
    if (this.scope === null) return null;
    const { keys, keyPrefix }: { keys?: unknown; keyPrefix?: unknown } = this.scope;
    const wire: Wire = {};
    if (keys !== undefined) wire.keys = keys;
    if (keyPrefix !== undefined) wire.key_prefix = keyPrefix;
    return wire;
  }

  #whileLinking<T>(work: () => Promise<T>): Promise<T> {
    return this.#linking.run(true, () => this.#bypassLimit.run(true, work));
  }

  /** @internal */
  _handshakeAndSync(options: { publish?: boolean } = {}): Promise<Wire> {
    return this.#whileLinking(() => this.#handshake(options.publish ?? true));
  }

  #resolvedAuthToken(): string {
    const token = this.#authToken ?? (process.env[AUTH_TOKEN_ENV]?.trim() || null);
    if (token === null) {
      throw new BorrilValueError(
        `connecting to ${this.address} needs authToken or ${AUTH_TOKEN_ENV}`,
      );
    }
    return token;
  }

  async #handshake(publish: boolean): Promise<Wire> {
    this.role = this.#effectiveRole();
    if (this.role === "host") this.#checkGates();
    const params: Wire = {
      protocol_version: PROTOCOL_VERSION,
      min_protocol_version: MIN_PROTOCOL_VERSION,
      max_protocol_version: PROTOCOL_VERSION,
      host_id: this.hostId,
      role: this.role,
      takeover: this.takeover && !(this.pool !== null && this.#poolJoined),
      capabilities: {
        ordered_requests: this.orderedRequests,
        opt_out_notifications: this.optOutNotifications,
      },
    };
    if (this.#tcp !== null) params.auth_token = this.#resolvedAuthToken();
    if (this.label !== null) params.label = this.label;
    const scope = this.#scopeToWire();
    if (scope !== null) params.scope = scope;
    if (this.pool !== null) params.pool = this.pool;
    if (this.role === "host" && this._proactiveCursors.size > 0) {
      params.proactive_cursors = Object.fromEntries(this._proactiveCursors);
      params.event_log = this._eventLog;
    }
    let hello: Wire;
    try {
      hello = await this._rpc("host.hello", params);
    } catch (error) {
      if (!(error instanceof BorrilRpcError)) throw error;
      const explained = this._versionMismatch(error);
      if (explained !== error) explained.cause = error;
      throw explained;
    }
    if (scope !== null && !isDeepStrictEqual(hello.scope, scope)) {
      throw new BorrilError(
        `borrild did not confirm the scope ${JSON.stringify(scope)}; refusing to connect ` +
          "without it",
      );
    }
    if (this.pool !== null && hello.pool !== this.pool) {
      throw new BorrilError(
        `borrild did not confirm the host pool ${JSON.stringify(this.pool)}; it predates host ` +
          "pools, so upgrade it to run several hosts",
      );
    }
    if (this.role === "host") {
      this._pluginsSent.clear();
      await this._registerDefinitions({
        providers: [...this._providers.values()],
        pricing: [...this._pricing],
        skills: [...this._skills.values()],
        tools: [...this._tools.values()],
        plugins: [...this._plugins.values()],
        wasmPlugins: [...this._wasmPlugins.values()],
        mcpServers: [...this._mcpServers.values()],
        templates: [...this._templates.values()],
        simpleTemplates: [...this._simpleTemplates],
        includeHooks: true,
        protocolVersion: textOrNull(hello.protocol_version),
      });
    }
    this.#poolJoined = this.pool !== null;
    if (publish) this._applyHello(hello);
    return hello;
  }

  /** @internal */
  _reconnectAndResubscribe(closeError: Error | null = null): Promise<boolean> {
    if (this.#restoring !== null) return this.#restoring;
    if (this._closing || this._managed.stdio || !this.autoReconnect) return Promise.resolve(false);
    const lost = closeError ?? new BorrilConnectionLost("borrild connection lost");
    this.#restoring = Promise.resolve().then(() => this.#hostContext(() => this.#restore(lost)));
    this.#dropLink();
    this._failPending(new BorrilConnectionLost("borrild connection lost"));
    this.#updateHold();
    return this.#restoring;
  }

  async #restore(lost: Error): Promise<boolean> {
    let restored = false;
    try {
      await this._reloadFromDisk();
      restored = await this.#tryToReconnect();
    } catch (error) {
      this.#log("warn", `reconnect failed: ${messageOf(error)}`);
    }
    this.#restoring = null;
    if (!restored && !this._closing) {
      this._lost = true;
      this._failPendingAndCloseSubscribers(lost);
    }
    this.#updateHold();
    return restored;
  }

  async #tryToReconnect(): Promise<boolean> {
    const deadline = performance.now() + this.reconnectTimeoutMs;
    let backoff = 50;
    for (let attempt = 1; !this._closing; attempt += 1) {
      const spent = this.maxReconnectAttempts !== null && attempt > this.maxReconnectAttempts;
      if (spent || (attempt > 1 && performance.now() >= deadline)) return false;
      await sleep(backoff, this.#closeSignal.signal);
      backoff = Math.min(backoff * 2, 1_000);
      if (this._closing) return false;
      try {
        const link = await this.#openLink();
        const hello = await this._handshakeAndSync({ publish: false });
        this._adoptEventLog(hello.event_log);
        await this._resubscribe();
        if (link.ended) throw new BorrilConnectionLost("borrild closed connection");
        if (this._closing) return false;
        this._applyHello(hello);
        this._lost = false;
        return true;
      } catch (error) {
        if (this._closing) return false;
        this.#log("warn", `reconnect attempt ${attempt} failed: ${messageOf(error)}`);
        this.#dropLink();
      }
    }
    return false;
  }

  /** @internal */
  _resubscribe(): Promise<void> {
    return this.#whileLinking(async () => {
      for (const [instanceId, slots] of [...this._subscribers]) {
        for (const slot of [...slots]) await this.#resubscribeSlot(instanceId, slot);
      }
      for (const [instanceId, watches] of [...this._watches]) {
        for (const watch of [...watches]) await this.#watchAgain(instanceId, watch);
      }
    });
  }

  async #resubscribeSlot(instanceId: string, slot: SubscriberSlot): Promise<void> {
    if (this.#awaitedStreams.has(slot.streamId)) return;
    slot.held = [];
    let subscriptionId: string | null;
    try {
      const reply = await this.subscribe(instanceId, {
        afterSeq: slot.afterSeq,
        turnId: slot.turnId,
        subscribeDeltas: slot.subscribeDeltas,
        untilTerminal: slot.untilTerminal,
        streamId: slot.streamId,
      });
      subscriptionId = reply.subscriptionId ?? null;
      const resumed = slot.snapshot
        ? snapshotEvent(instanceId, reply.raw)
        : reconnectGap(instanceId, slot, reply.activeTurnId);
      if (resumed !== null) slot.queue.put(resumed);
    } catch (error) {
      const expired =
        error instanceof BorrilRpcError &&
        (error.code === CURSOR_EXPIRED_CODE || error.code === CURSOR_INVALID_CODE);
      if (!expired) throw error;
      this._unsubscribeSlot(instanceId, slot);
      slot.subscriptionId = null;
      slot.queue.put(new StreamClosed(error));
      return;
    } finally {
      const { held } = slot;
      slot.held = null;
      for (const event of held ?? []) this._enqueueSubscriberEvent(slot, event);
    }
    if (this._subscribers.get(instanceId)?.includes(slot)) slot.subscriptionId = subscriptionId;
    else await this.#unsubscribeQuietly(subscriptionId);
  }

  async #watchAgain(instanceId: string, watch: WatchSlot): Promise<void> {
    if (watch.watchId === null) return;
    const reply = await this._rpc("instance.watch", { instance_id: instanceId });
    const watchId = textOrNull(reply.watch_id);
    if (this._watches.get(instanceId)?.includes(watch)) watch.watchId = watchId;
    else await this.#unsubscribeQuietly(watchId);
  }

  async #unsubscribeQuietly(subscriptionId: string | null): Promise<void> {
    if (subscriptionId === null || this._closing || this._writer === null) return;
    try {
      await this.unsubscribe(subscriptionId);
    } catch {
      return;
    }
  }

  /** @internal */
  async _reloadFromDisk(): Promise<void> {
    for (const [name, skill] of [...this._skills]) {
      try {
        const fresh = await reloadEntry(skill);
        if (fresh.name === name) this.addSkill(fresh);
      } catch (error) {
        this.#log("warn", `keeping skill ${name} as last read: ${messageOf(error)}`);
      }
    }
    for (const [name, plugin] of [...this._plugins]) {
      try {
        const fresh = await reloadEntry(plugin);
        if (fresh.name !== name) continue;
        const taken = this.#nameTakenByEdit(plugin, fresh);
        if (taken !== null) {
          throw new BorrilValueError(
            `it now has a ${taken}, but a different one already has that name`,
          );
        }
        this.addPlugin(fresh);
      } catch (error) {
        this.#log("warn", `keeping plugin ${name} as last loaded: ${messageOf(error)}`);
      }
    }
  }

  #nameTakenByEdit(old: Plugin, fresh: Plugin): string | null {
    const ownTools = new Set(old.tools.map((tool) => tool.name));
    for (const tool of fresh.tools) {
      const held = this._tools.get(tool.name);
      if (!ownTools.has(tool.name) && held !== undefined && !runsSameFunction(held, tool)) {
        return `tool named '${tool.name}'`;
      }
    }
    const ownSkills = new Set([...old.skills, ...old.pinnedSkills].map((skill) => skill.name));
    for (const skill of [...fresh.skills, ...fresh.pinnedSkills]) {
      const held = this._skills.get(skill.name);
      if (
        !ownSkills.has(skill.name) &&
        held !== undefined &&
        !isDeepStrictEqual(held.toWire(), skill.toWire())
      ) {
        return `skill named '${skill.name}'`;
      }
    }
    return null;
  }

  /** @internal */
  _dispatchProactive(method: string, params: Wire): void {
    const templateId = text(params.template_id);
    this._adoptEventLog(params.event_log);
    const { cursor } = params;
    if (typeof cursor === "number" && Number.isInteger(cursor)) {
      if (cursor <= (this._proactiveCursors.get(templateId) ?? 0)) return;
      this._proactiveCursors.set(templateId, cursor);
    }
    if (REPLY_METHODS.has(method)) {
      this.#deliver(Reply.fromWire(method, params), this._replyHandlers, this._unclaimedReplies);
    }
    if (method.startsWith("proactive.")) {
      this.#deliver(
        ProactiveEvent.fromWire(method, params),
        this._proactiveHandlers,
        this._unclaimedProactive,
      );
    }
  }

  #deliver<E extends ProactiveEvent | Reply>(
    event: E,
    handlers: ReadonlyMap<string, readonly ((event: E) => unknown)[]>,
    unclaimed: Map<string, E[]>,
  ): void {
    const callbacks = [...(handlers.get(event.templateId) ?? [])];
    if (callbacks.length === 0) {
      const waiting = unclaimed.get(event.templateId) ?? [];
      waiting.push(event);
      if (waiting.length > MAX_UNCLAIMED_PROACTIVE) waiting.shift();
      unclaimed.set(event.templateId, waiting);
    }
    for (const callback of callbacks) this._startProactiveCallback(callback, event);
  }

  /** @internal */
  _adoptEventLog(eventLog: unknown): void {
    if (typeof eventLog !== "string" || eventLog === this._eventLog) return;
    this._proactiveCursors.clear();
    for (const slot of [...this._subscribers.values()].flat()) slot.afterSeq = 0;
    this._eventLog = eventLog;
  }

  /** @internal */
  _startProactiveCallback<E extends ProactiveEvent | Reply>(
    callback: (event: E) => unknown,
    event: E,
  ): void {
    this.#startTask(async () => {
      try {
        await callback(event);
      } catch (error) {
        const kind = event instanceof Reply ? "reply" : "proactive";
        this.#log("error", `${kind} callback failed for ${event.instanceId}`, { error });
      }
    });
  }

  #startTask(run: (task: CallbackTask) => Promise<void>): CallbackTask {
    const task = new CallbackTask();
    this.#running.add(task);
    this.#updateHold();
    task.finished = this.#currentTask.run(task, async () => {
      try {
        await null;
        await run(task);
      } catch (error) {
        if (!this._closing && this._writer !== null) {
          this.#log("warn", `could not answer the daemon: ${messageOf(error)}`);
        }
      } finally {
        this.#running.delete(task);
        this.#updateHold();
      }
    });
    return task;
  }

  /** @internal */
  _subscribeSlot(instanceId: string, slot: SubscriberSlot): void {
    const slots = this._subscribers.get(instanceId);
    if (slots === undefined) this._subscribers.set(instanceId, [slot]);
    else slots.push(slot);
    this._streams.set(slot.streamId, slot);
  }

  /** @internal */
  _unsubscribeSlot(instanceId: string, slot: SubscriberSlot): void {
    if (this._streams.get(slot.streamId) === slot) this._streams.delete(slot.streamId);
    const slots = this._subscribers.get(instanceId);
    const index = slots?.indexOf(slot) ?? -1;
    if (slots === undefined || index === -1) return;
    slots.splice(index, 1);
    if (slots.length === 0) this._subscribers.delete(instanceId);
  }

  /** @internal */
  async _teardownSlot(instanceId: string, slot: SubscriberSlot): Promise<void> {
    this._unsubscribeSlot(instanceId, slot);
    const { subscriptionId } = slot;
    slot.subscriptionId = null;
    await this.#unsubscribeQuietly(subscriptionId);
  }

  /** @internal */
  _enqueueSubscriberEvent(slot: SubscriberSlot, event: BorrilEvent): void {
    if (slot.held !== null) {
      slot.held.push(event);
      return;
    }
    if (event.type === "stream.gap" && event.data.kind === "events") {
      this._unsubscribeSlot(event.instanceId, slot);
      slot.subscriptionId = null;
      const message = `events after cursor ${slot.afterSeq} are no longer stored; resync from history`;
      const data = { after_seq: slot.afterSeq };
      slot.queue.put(new StreamClosed(rpcError(CURSOR_EXPIRED_CODE, message, data)));
      return;
    }
    const seq = event.eventSeq;
    if (seq !== null && seq > slot.afterSeq) slot.afterSeq = seq;
    const full = slot.limit > 0 && slot.queue.size >= slot.limit;
    if (full && EPHEMERAL_EVENT_TYPES.has(event.type)) {
      slot.droppedEphemeral += 1;
      return;
    }
    if (slot.droppedEphemeral > 0) {
      const { instanceId, turnId } = event;
      const data = {
        instance_id: instanceId,
        turn_id: turnId,
        kind: "client_queue_full",
        skipped: slot.droppedEphemeral,
        durable: false,
      };
      slot.queue.put(new BorrilEvent({ type: "stream.gap", instanceId, turnId, data }));
      slot.droppedEphemeral = 0;
    }
    slot.queue.put(event);
  }

  /** @internal */
  _failPending(error: Error): void {
    this._disconnected?.abort();
    const pending = [...this._pending.values()];
    this._pending.clear();
    for (const request of pending) request.reject(error);
  }

  /** @internal */
  _failPendingAndCloseSubscribers(error: Error): void {
    this._failPending(error);
    const closed = new StreamClosed(error);
    const slots = [...this._subscribers.values()].flat();
    const watches = [...this._watches.values()].flat();
    this._subscribers.clear();
    this._streams.clear();
    this._watches.clear();
    for (const slot of slots) slot.queue.put(closed);
    for (const watch of watches) watch.queue.put(closed);
  }

  /** @internal */
  _rpc(method: string, params: Wire, options: { timeoutMs?: number | null } = {}): Promise<Wire> {
    const timeoutMs = options.timeoutMs === undefined ? this.rpcTimeoutMs : options.timeoutMs;
    const streamId =
      typeof params.stream_id === "string" && !this.#linking.getStore() ? params.stream_id : null;
    return this.#holding(async () => {
      if (streamId !== null) this.#awaitedStreams.add(streamId);
      try {
        return await this.#request(method, params, timeoutMs);
      } finally {
        if (streamId !== null) this.#awaitedStreams.delete(streamId);
      }
    });
  }

  async #request(method: string, params: Wire, timeoutMs: number | null): Promise<Wire> {
    const deadline = timeoutMs === null ? null : performance.now() + timeoutMs;
    for (let attempt = 0; ; attempt += 1) {
      if (!this.#linking.getStore() && (this._lost || this.#restoring !== null)) {
        await this._restoreConnection(method, timeoutMs, deadline);
      }
      try {
        return await this.#requestOnce(method, params, timeoutMs, deadline);
      } catch (error) {
        if (!(error instanceof BorrilRpcError) || error.code !== OVERLOADED_CODE) throw error;
        if (attempt >= this._maxOverloadRetries || this._closing) throw error;
        const delay = _overloadRetryDelayMs(error, attempt);
        if (deadline !== null && performance.now() + delay >= deadline) throw error;
        await this._waitOverloadBackoff(delay);
        if (this._closing) throw new BorrilError("BorrilClient closed", { cause: error });
      }
    }
  }

  async #requestOnce(
    method: string,
    params: Wire,
    timeoutMs: number | null,
    deadline: number | null,
  ): Promise<Wire> {
    try {
      return await this.#requestWithLimit(method, params, timeoutMs, deadline);
    } catch (error) {
      if (!(error instanceof Unsent)) throw error;
      if (this.#linking.getStore()) throw error.lost;
    }
    await this._restoreConnection(method, timeoutMs, deadline);
    try {
      return await this.#requestWithLimit(method, params, timeoutMs, deadline);
    } catch (error) {
      throw error instanceof Unsent ? error.lost : error;
    }
  }

  async #requestWithLimit(
    method: string,
    params: Wire,
    timeoutMs: number | null,
    deadline: number | null,
  ): Promise<Wire> {
    const remaining = () => {
      const left = deadline === null ? null : deadline - performance.now();
      if (left !== null && left <= 0) throw this.#noReply(method, timeoutMs);
      return left;
    };
    const limit = this.#bypassLimit.getStore() ? null : this._rpcSem;
    if (limit === null) return this._sendRequest(method, params, remaining(), timeoutMs);
    if (!(await limit.acquire(remaining()))) throw this.#noReply(method, timeoutMs);
    try {
      return await this._sendRequest(method, params, remaining(), timeoutMs);
    } finally {
      limit.release();
    }
  }

  #noReply(method: string, timeoutMs: number | null): BorrilTimeoutError {
    return new BorrilTimeoutError(`${method} got no reply within ${seconds(timeoutMs ?? 0)}`);
  }

  /** @internal */
  async _waitOverloadBackoff(delayMs: number): Promise<void> {
    await sleep(delayMs, this._disconnected?.signal);
  }

  /** @internal */
  async _restoreConnection(
    method: string,
    timeoutMs: number | null,
    deadline: number | null,
  ): Promise<void> {
    if (this.autoReconnect && !this._managed.stdio && !this._closing) {
      if (this.#restoring === null && !this._lost) return;
      const restoring = this._reconnectAndResubscribe();
      if (deadline !== null && !(await settledWithin(restoring, deadline - performance.now()))) {
        throw new BorrilConnectionLost(
          `${method} was not sent: borrild did not come back within ${seconds(timeoutMs ?? 0)}`,
        );
      }
      if (await restoring) return;
    }
    throw new BorrilConnectionLost("borrild connection lost");
  }

  /** @internal */
  async _sendRequest(
    method: string,
    params: Wire,
    remainingMs: number | null,
    timeoutMs: number | null,
  ): Promise<Wire> {
    const writer = this._writer;
    if (writer === null) {
      if (this._lost || this.#restoring !== null) {
        throw new Unsent(new BorrilConnectionLost("borrild connection lost"));
      }
      throw new BorrilError(
        "not connected to borrild; call `await agent.start()`, or `await client.connect()` " +
          "for a BorrilClient",
      );
    }
    const id = this.#nextRpcId;
    this.#nextRpcId += 1;
    const frame: Wire = { jsonrpc: "2.0", id, method, params };
    const principal = principalStorage.getStore();
    if (principal !== undefined) frame.principal = principal;
    let timer: NodeJS.Timeout | undefined;
    try {
      return await new Promise<Wire>((resolve, reject) => {
        if (remainingMs !== null) {
          timer = startTimer(remainingMs, () => reject(this.#noReply(method, timeoutMs)));
        }
        this._pending.set(id, { resolve: (result) => resolve(object(result)), reject });
        this._writeFrame(writer, frame).catch((error: unknown) => {
          if (error instanceof WireError) {
            reject(error);
            return;
          }
          if (this._writer === writer) this._lost = true;
          const message = `borrild connection lost: ${messageOf(error)}`;
          reject(new Unsent(new BorrilConnectionLost(message, { cause: error })));
        });
      });
    } finally {
      clearTimeout(timer);
      this._pending.delete(id);
    }
  }

  /** @internal */
  async _writeFrame(writer: Writable, payload: Wire): Promise<void> {
    const encoded = encodeFrame(payload);
    await writeTurns(writer).run(
      () =>
        new Promise<void>((resolve, reject) => {
          writer.write(encoded, (error) => (error ? reject(error) : resolve()));
        }),
    );
  }

  async #send(payload: Wire): Promise<void> {
    const writer = this._writer;
    if (writer === null || this._closing) return;
    await this.#holding(() => this._writeFrame(writer, payload));
  }

  /** @internal */
  async _notify(method: string, params: Wire): Promise<void> {
    await this.#send({ jsonrpc: "2.0", method, params });
  }

  /** @internal */
  async _replyOk(rpcId: unknown, result: unknown): Promise<void> {
    await this.#send({ jsonrpc: "2.0", id: rpcId, result });
  }

  /** @internal */
  async _replyError(rpcId: unknown, code: number, message: string): Promise<void> {
    await this.#send({ jsonrpc: "2.0", id: rpcId, error: { code, message } });
  }

  async #sendHeartbeat(callId: string, progressText: string | null): Promise<void> {
    const params: Wire = { call_id: callId };
    if (progressText !== null) params.progress_text = progressText;
    try {
      await this._notify("host.tool_heartbeat", params);
    } catch (error) {
      if (error instanceof WireError) throw error;
    }
  }

  async #sendReceipt(callId: string, content: unknown): Promise<void> {
    this._requireProtocol("ToolContext.receipt", TOOL_RECEIPT_PROTOCOL);
    await this._rpc("tool.receipt", { call_id: callId, content });
  }

  /** @internal */
  _cacheToolArgs(callId: string, modelCallId: string | null, args: unknown): void {
    if (!isObject(args)) return;
    for (const oldest of this._toolArgsCache.keys()) {
      if (this._toolArgsCache.size <= MAX_TOOL_ARGS_CACHED) break;
      this._toolArgsCache.delete(oldest);
    }
    const copy = { ...args };
    for (const id of modelCallId ? [callId, modelCallId] : [callId]) {
      this._toolArgsCache.set(id, copy);
      this._toolArgsWaiters.get(id)?.abort();
      this._toolArgsWaiters.delete(id);
    }
  }

  /** @internal */
  async _waitForToolArgs(callId: string, toolName: string): Promise<void> {
    if (!callId || this._toolArgsCache.has(callId) || !this._tools.has(toolName)) return;
    const waiter = this._toolArgsWaiters.get(callId) ?? new AbortController();
    this._toolArgsWaiters.set(callId, waiter);
    await sleep(TOOL_ARGS_WAIT_MS, waiter.signal);
    if (this._toolArgsWaiters.get(callId) === waiter) this._toolArgsWaiters.delete(callId);
  }

  async #readLink(link: Link): Promise<void> {
    let closeError: Error = new BorrilConnectionLost("borrild closed connection");
    try {
      for (let handled = 0; ; handled += 1) {
        if (handled === FRAMES_PER_TURN) {
          await new Promise((resolve) => setImmediate(resolve));
          handled = 0;
        }
        let message = readBufferedFrame(link.readable);
        if (message === null) {
          message = await readFrame(link.readable);
          handled = 0;
        }
        if (message === null) break;
        if (!link.closed) this._receive(message);
      }
    } catch (error) {
      closeError =
        error instanceof BorrilError
          ? error
          : new BorrilConnectionLost(`borrild connection lost: ${messageOf(error)}`, {
              cause: error,
            });
    }
    link.ended = true;
    if (link.closed || this.#link !== link || this._closing) return;
    if (this.#connecting || this.#restoring !== null) this._failPending(closeError);
    else await this._connectionEnded(closeError);
  }

  /** @internal */
  async _connectionEnded(closeError: Error): Promise<void> {
    const wanted =
      this._subscribers.size > 0 ||
      this._watches.size > 0 ||
      this._proactiveHandlers.size > 0 ||
      this._replyHandlers.size > 0 ||
      this.role === "host";
    if (wanted && this.autoReconnect && !this._managed.stdio) {
      await this._reconnectAndResubscribe(closeError);
      return;
    }
    this._lost = true;
    this.#dropLink();
    this._failPendingAndCloseSubscribers(closeError);
  }

  /** @internal */
  _receive(message: Wire): void {
    const id = message.id ?? null;
    const method = message.method ?? null;
    const params = object(message.params);
    if (method === null) {
      if (id !== null) this.#receiveReply(id, message);
    } else if (id === null) {
      this.#receiveNotification(String(method), params);
    } else if (!this._closing) {
      this.#receiveRequest(id, String(method), params);
    }
  }

  #receiveReply(id: unknown, message: Wire): void {
    const request = this._pending.get(id);
    if (request === undefined) return;
    this._pending.delete(id);
    if (message.error === undefined || message.error === null) {
      request.resolve(message.result);
      return;
    }
    const error = object(message.error);
    const code = typeof error.code === "number" ? error.code : RPC_INTERNAL_ERROR;
    request.reject(rpcError(code, text(error.message ?? "unknown error"), error.data ?? null));
  }

  #receiveRequest(id: unknown, method: string, params: Wire): void {
    const isTool = method === "host.invoke_tool";
    const callId = text(params.call_id);
    if (isTool) this._cacheToolArgs(callId, textOrNull(params.model_call_id), params.args);
    const task = this.#startTask(async ({ signal }) => {
      try {
        if (isTool) await this._handleInvokeTool(id, params, signal);
        else if (method === "host.invoke_gate") await this._handleInvokeGate(id, params, signal);
        else if (method === "host.invoke_hook") await this._handleInvokeHook(id, params, signal);
        else {
          const message = `unknown host callback '${method}'`;
          await this._replyError(id, RPC_METHOD_NOT_FOUND, message);
        }
      } finally {
        if (this.#activeCallbacks.get(id) === task) this.#activeCallbacks.delete(id);
        if (isTool && this.#activeTools.get(callId) === task) this.#activeTools.delete(callId);
      }
    });
    this.#activeCallbacks.set(id, task);
    if (isTool) this.#activeTools.set(callId, task);
  }

  #cancelCallback(tasks: Map<unknown, CallbackTask>, key: unknown): void {
    tasks.get(key)?.cancel();
    tasks.delete(key);
  }

  #receiveNotification(method: string, params: Wire): void {
    if (method === "host.cancel_tool" || method === "host.cancel") {
      if (method === "host.cancel_tool") {
        this.#cancelCallback(this.#activeTools, text(params.call_id));
      }
      this.#cancelCallback(this.#activeCallbacks, params.rpc_id);
      return;
    }
    if (method.startsWith("proactive.") || REPLY_METHODS.has(method)) {
      this._dispatchProactive(method, params);
      return;
    }
    const instanceId = text(params.instance_id);
    if (method === "agent.event") {
      const event = object(params.event);
      for (const watch of this._watches.get(instanceId) ?? []) watch.queue.put(event);
      return;
    }
    if (method === "turn.suspended") {
      const payload = object(object(params.interaction).payload);
      if (payload.call_id) this._cacheToolArgs(text(payload.call_id), null, payload.args);
    }
    const turnId = text(params.turn_id);
    const event = new BorrilEvent({ type: method, instanceId, turnId, data: params });
    const streamId = textOrNull(params.stream_id);
    if (streamId === null) {
      for (const slot of this._subscribers.get(instanceId) ?? []) {
        this._enqueueSubscriberEvent(slot, event);
      }
      return;
    }
    const slot = this._streams.get(streamId);
    if (slot !== undefined) this._enqueueSubscriberEvent(slot, event);
  }

  async #settleOnce(callback: {
    signal: AbortSignal;
    run: () => Promise<Wire>;
    failed: (message: string) => Wire;
    unsent?: (message: string) => Wire;
    cancelled: Wire | null;
    reply: (result: Wire) => Promise<void>;
  }): Promise<void> {
    const { signal, run, failed, unsent = failed, cancelled, reply } = callback;
    let settled = false;
    const settle = async (result: Wire): Promise<void> => {
      if (settled) return;
      settled = true;
      try {
        await reply(result);
      } catch (error) {
        if (error instanceof WireError) await reply(unsent(error.message));
        else throw error;
      }
    };
    const onAbort = () => {
      if (cancelled === null || this._closing) settled = true;
      else settle(cancelled).catch(() => {});
    };
    if (signal.aborted) {
      onAbort();
      return;
    }
    signal.addEventListener("abort", onAbort);
    try {
      let result: Wire;
      try {
        result = await this.#bypassLimit.run(true, run);
      } catch (error) {
        result = failed(messageOf(error));
      }
      await settle(result);
    } finally {
      signal.removeEventListener("abort", onAbort);
    }
  }

  /** @internal */
  async _handleInvokeTool(
    rpcId: unknown,
    params: Wire,
    signal: AbortSignal = new AbortController().signal,
  ): Promise<void> {
    const callId = text(params.call_id);
    const name = text(params.tool_name);
    const instanceId = text(params.instance_id);
    const registered = this._tools.get(name);
    if (registered === undefined) {
      const message = `host tool '${name}' is not registered`;
      await this._replyOk(rpcId, { kind: "error", message });
      return;
    }
    await this.#settleOnce({
      signal,
      run: async () => {
        const args = await registered.validateAndCoerce(params.args);
        signal.throwIfAborted();
        const context = new ToolContext({
          callId,
          instanceId,
          sessionId: text(params.session_id) || instanceId,
          turnId: text(params.turn_id),
          rootTurnId: text(params.root_turn_id),
          depth: Number(params.depth ?? 0),
          approved: Boolean(params.approved),
          timeoutMs: Number(params.timeout_ms ?? 60_000),
          signal,
          heartbeat: (id, progressText) => this.#sendHeartbeat(id, progressText),
          receipt: (id, content) => this.#sendReceipt(id, content),
        });
        return toolResultToWire(await registered.invoke(context, args));
      },
      failed: (message) => ({ kind: "error", message }),
      unsent: (message) => ({
        kind: "error",
        message: `tool '${name}' ran, but its result could not be returned: ${message}`,
      }),
      cancelled: { kind: "error", message: "Cancelled by host" },
      reply: (result) => this._replyOk(rpcId, result),
    });
  }

  /** @internal */
  async _handleInvokeGate(
    rpcId: unknown,
    params: Wire,
    signal: AbortSignal = new AbortController().signal,
  ): Promise<void> {
    const instanceId = text(params.instance_id);
    const templateId = instanceId.includes(":") ? instanceId.slice(0, instanceId.indexOf(":")) : "";
    const portId = text(params.port_id);
    const handler = this._gates.get(`${templateId}:${portId}`);
    const failed = (diagnostics: string) => ({ verdict: "fail", diagnostics, retryable: false });
    if (handler === undefined) {
      const missing = `no verifier gate registered for '${templateId}:${portId}'`;
      await this._replyOk(rpcId, failed(missing));
      return;
    }
    const context = new GateContext({
      gateId: text(params.gate_id),
      instanceId,
      turnId: text(params.turn_id),
      portId,
      attempt: Number(params.attempt ?? 1),
    });
    await this.#settleOnce({
      signal,
      run: async () =>
        gateResultToWire(await handler(context, params.draft_output ?? null, { signal })),
      failed,
      cancelled: null,
      reply: (result) => this._replyOk(rpcId, result),
    });
  }

  /** @internal */
  async _handleInvokeHook(
    rpcId: unknown,
    params: Wire,
    signal: AbortSignal = new AbortController().signal,
  ): Promise<void> {
    const name = text(params.hook);
    const handler = this._hooks.get(name);
    if (handler === undefined) {
      await this._replyError(rpcId, RPC_SERVER_ERROR, `hook '${name}' is not registered on host`);
      return;
    }
    const input = hookInput(name, params.input) as never;
    await this.#settleOnce({
      signal,
      run: async () => ({ result: hookResultToWire(await handler(input, { signal })) }),
      failed: (message) => ({ failure: `hook '${name}' failed: ${message}` }),
      cancelled: null,
      reply: (outcome) =>
        "failure" in outcome
          ? this._replyError(rpcId, RPC_SERVER_ERROR, text(outcome.failure))
          : this._replyOk(rpcId, outcome.result),
    });
  }
}
