import { inspect, isDeepStrictEqual } from "node:util";
import {
  type AgentDeletion,
  type Artifact,
  BorrilClient,
  type Checkpoint,
  type CheckpointTarget,
  type DeletionReport,
  type InstanceExport,
  type ModelStatus,
  type ModelSwitch,
  type ProactiveCallback,
  type ProactiveCheck,
  type ReplyCallback,
  type RestorePlan,
  type SteerResult,
  type UndoReport,
  until,
} from "./client.ts";
import type { ClientToken, ClientTokenInfo, ClientTokenOptions } from "./client_tokens.ts";
import { type Command, type CommandInfo, type CommandResult, isCommand } from "./commands.ts";
import { SubscriberSlot } from "./connection.ts";
import { ASK_USER_TOOL, type Confirmation, type DialogAnswer } from "./dialogs.ts";
import {
  type AgentEvent,
  parseWireEvent,
  Suspended,
  TurnCompleted,
  TurnFailed,
  TurnReply,
} from "./events.ts";
import type { Limit, MoneyLimit, Profile } from "./limits.ts";
import { type MethodOptionNames, type OptionNames, refuseUnknownOptions } from "./options.ts";
import {
  isMcpServer,
  isPlugin,
  isWasmPlugin,
  type McpServer,
  type Plugin,
  type PluginSource,
  pluginName,
  type ResolvedPlugin,
  reloadEntries,
  resolvePlugins,
  toolDefinition,
  WasmPlugin,
} from "./plugins.ts";
import { type PromptChoice, promptToWire } from "./prompts.ts";
import type { Sandbox } from "./sandbox.ts";
import type { Schedule } from "./schedules.ts";
import {
  isSchema,
  isStandardSchema,
  type Shape,
  type ShapeOf,
  type StandardSchema,
  s,
  shown,
  standardJsonSchema,
} from "./schema.ts";
import { resolveSkills, type Skill, type SkillSource } from "./skills.ts";
import type { Subagent, SubagentResult } from "./subagents.ts";
import { TerminalPrinter } from "./terminal.ts";
import type { Duration, TimeSettings } from "./timekeeping.ts";
import { type AnyTool, normalizeTool, runsSameFunction, type ToolSource } from "./tools.ts";
import {
  type BorrilEvent,
  BorrilRpcError,
  BorrilSuspendedError,
  BorrilTurnError,
  type CancelResult,
  type CompactionReport,
  type ContentPart,
  type DailySpend,
  type HistoryPage,
  type InstanceInspection,
  type NotebookConfig,
  type NotebookDoc,
  type NotebookEntry,
  type NotebookUsage,
  type PermissionMode,
  PROPOSE_PLAN_TOOL,
  type ProviderSpec,
  type ReasoningEffort,
  ResumeDecision,
  RuleScope,
  type ScopedRule,
  StreamMode,
} from "./types.ts";
import { BorrilError, BorrilValueError, isObject, type Logger } from "./wire.ts";

/**
 * Turns any text into a valid agent name.
 *
 * @internal
 */
export function slugify(value: string): string {
  const slug = value
    .trim()
    .replace(/[^a-zA-Z0-9_-]+/g, "_")
    .replace(/^_+|_+$/g, "");
  return slug || "agent";
}

/** The final reply of a turn, with `output` typed by the agent's `outputSchema`. */
export type AgentReply<Output = unknown> = TurnReply & { readonly output: Output };

/**
 * Thrown when a finished turn's output does not match the agent's `outputSchema`.
 *
 * Only agents whose `outputSchema` is an `s` schema or a Standard Schema check
 * their output. The turn is finished and stored; `reply` holds what it answered.
 */
export class BorrilOutputError extends BorrilValueError {
  override name = "BorrilOutputError";
  /** The turn's reply, with the output as the model wrote it. */
  readonly reply: TurnReply;

  /**
   * Creates the error for a reply whose output was refused.
   *
   * @param message What the schema refused.
   * @param reply The turn's reply.
   */
  constructor(message: string, reply: TurnReply) {
    super(message);
    this.reply = reply;
  }
}

/** Options of every call that waits for a turn to end. */
export interface TurnWaitOptions {
  /**
   * Milliseconds the turn's stream may stay silent before checking with the daemon
   * that the turn is still running or queued. Defaults to the client's
   * `streamIdleTimeoutMs`.
   */
  timeoutMs?: number | null;
  /** Cancels the turn when aborted; the call then rejects with `signal.reason`. */
  signal?: AbortSignal | null;
}

/** Options of `Session.run`. */
export interface RunOptions extends TurnWaitOptions {
  /** Images, PDFs or text files attached to the message. */
  attachments?: readonly ContentPart[] | null;
  /** Facts from the host that the model should treat as true. */
  hostTruth?: Record<string, unknown> | null;
  /** Deduplicates retrying the same turn. */
  idempotencyKey?: string | null;
}

/** Options of `Session.stream`. */
export interface StreamOptions extends RunOptions {
  /** Whether to include text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
}

/** What `Session.print` shows in the terminal. */
export interface DisplayOptions {
  /** Show the model's reasoning. Defaults to `true`. */
  reasoning?: boolean;
  /** Show tool calls and their results. Defaults to `true`. */
  tools?: boolean;
  /** Print tokens and cost after the turn. Defaults to `false`. */
  usage?: boolean;
  /** Stream to write to. Defaults to stdout. */
  out?: NodeJS.WritableStream | null;
}

/** Options of `Session.print`. */
export interface PrintOptions extends RunOptions, DisplayOptions {}

/** Options of `Session.resumeStream`. */
export interface ResumeStreamOptions extends TurnWaitOptions {
  /** Whether to include text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
}

/** Options of `Session.submit`. */
export interface SubmitOptions extends TurnWaitOptions {
  /** Deduplicates retries of the same line. */
  idempotencyKey?: string | null;
}

/** Options of `Session.submitStream`. */
export interface SubmitStreamOptions extends SubmitOptions {
  /** Whether to include text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
}

/** Options of `Session.edit`. */
export interface EditOptions extends TurnWaitOptions {
  /** Files or images sent with the message. */
  attachments?: readonly ContentPart[] | null;
  /** The host's current state for the model. */
  hostTruth?: Record<string, unknown> | null;
}

/** Options of `Session.editStream`. */
export interface EditStreamOptions extends EditOptions {
  /** Whether to include text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
}

/** Selects the conversation of an `Agent` shortcut such as `Agent.run`. */
export interface SessionChoice {
  /** Conversation key. Defaults to `"default"`. */
  session?: string;
}

/** Options of `Agent.ask`. */
export interface AskOptions extends TurnWaitOptions, SessionChoice {
  /** Print the reply and details to the terminal while it runs, as `print` does. */
  stream?: boolean;
  /** Images, PDFs or text files attached to the message. */
  attachments?: readonly ContentPart[] | null;
}

/** Options of `Agent.repl`. */
export interface AgentReplOptions {
  /** Session key; a fresh one by default. */
  session?: string | null;
  /** Show the model's reasoning. Defaults to `true`. */
  reasoning?: boolean;
  /** Show tool calls. Defaults to `true`. */
  tools?: boolean;
  /**
   * Show tokens and cost after each turn in the plain chat. The native chat always
   * shows its status line. Defaults to `true`.
   */
  usage?: boolean;
}

const WAIT_NAMES: OptionNames<TurnWaitOptions> = { timeoutMs: true, signal: true };
const RUN_NAMES: OptionNames<RunOptions> = {
  ...WAIT_NAMES,
  attachments: true,
  hostTruth: true,
  idempotencyKey: true,
};
const STREAM_NAMES: OptionNames<StreamOptions> = { ...RUN_NAMES, subscribeDeltas: true };
const PRINT_NAMES: OptionNames<PrintOptions> = {
  ...RUN_NAMES,
  reasoning: true,
  tools: true,
  usage: true,
  out: true,
};

const STREAM_METHODS: MethodOptionNames<TurnStream> = { cancel: { scope: true } };

const SESSION_METHODS: MethodOptionNames<Session> = {
  addPermissionRule: { scope: true },
  removePermissionRule: { scope: true },
  approveAlways: { ...WAIT_NAMES, scope: true },
  approveForSession: WAIT_NAMES,
  answer: WAIT_NAMES,
  approvePlan: { ...WAIT_NAMES, mode: true },
  switchModel: { confirm: true },
  resetModel: { confirm: true },
  stream: STREAM_NAMES,
  run: RUN_NAMES,
  print: PRINT_NAMES,
  resumeStream: { ...WAIT_NAMES, subscribeDeltas: true },
  resume: WAIT_NAMES,
  submit: { ...WAIT_NAMES, idempotencyKey: true },
  submitStream: { ...WAIT_NAMES, idempotencyKey: true, subscribeDeltas: true },
  restoreFiles: { to: true, dryRun: true, force: true },
  editStream: { ...WAIT_NAMES, attachments: true, hostTruth: true, subscribeDeltas: true },
  edit: { ...WAIT_NAMES, attachments: true, hostTruth: true },
  cancel: { scope: true },
  history: { afterSeq: true, limit: true },
  schedule: { at: true, delay: true, every: true },
  clientToken: { allow: true, show: true, ttl: true, principal: true, hostTruth: true },
  checkProactive: { force: true },
  resumeSubagent: { timeoutMs: true },
  answerSubagent: { timeoutMs: true },
  notebookPut: { pinned: true, expectedRev: true },
  getArtifact: { byteOffset: true, maxBytes: true },
};

const AGENT_METHODS: MethodOptionNames<Agent> = {
  session: { timezone: true },
  stream: { ...STREAM_NAMES, session: true },
  run: { ...RUN_NAMES, session: true },
  print: { ...PRINT_NAMES, session: true },
  ask: { ...WAIT_NAMES, session: true, stream: true, attachments: true },
  repl: { session: true, reasoning: true, tools: true, usage: true },
};

function checkSessionOptions(method: keyof typeof SESSION_METHODS, options: unknown): void {
  refuseUnknownOptions(`Session.${method}`, options, SESSION_METHODS[method]);
}

function checkAgentOptions(method: keyof typeof AGENT_METHODS, options: unknown): void {
  refuseUnknownOptions(`Agent.${method}`, options, AGENT_METHODS[method]);
}

interface TurnRequest {
  portId: string;
  payload?: unknown;
  attachments?: readonly ContentPart[] | null;
  hostTruth?: Record<string, unknown> | null;
  idempotencyKey?: string | null;
  subscribeDeltas?: boolean;
  timeoutMs?: number | null;
  signal?: AbortSignal | null;
  resume?: { interactionId: string; decision: ResumeDecision };
  prepare?: () => Promise<void>;
  parseCommands?: boolean;
  editTurnId?: string;
}

function ignore(): void {}

/**
 * The live events of one turn, read with `for await`.
 *
 * Returned by `Session.stream`, `Agent.stream`, `submitStream`, `resumeStream` and
 * `editStream`. The turn starts when iteration starts, or with `start()`. The stream
 * ends after a terminal event (`TurnCompleted`, `TurnFailed` or `Suspended`). Leaving
 * the loop early closes the stream and cancels the turn. While the turn runs, use
 * `steer` to add a message, `cancel` to stop it, or `close` to stop reading and
 * cancel it.
 *
 * @example
 * ```ts
 * for await (const event of session.stream("Weather in Paris?")) {
 *   if (event.type === "text_delta") process.stdout.write(event.text);
 * }
 * ```
 */
export class TurnStream implements AsyncIterableIterator<AgentEvent, undefined>, AsyncDisposable {
  /** The turn's id, or `null` until the turn has started. */
  turnId: string | null = null;
  /** The result when a submitted line ran a command instead of a turn, else `null`. */
  command: CommandResult | null = null;
  /** For `editStream`, the report of the turns it replaced, else `null`. */
  undone: UndoReport | null = null;

  private readonly _client: BorrilClient;
  private readonly _instanceId: string;
  private readonly _request: TurnRequest;
  private readonly _signal: AbortSignal | null;
  private readonly _onAbort = () => this._abort();
  private readonly _halt = new AbortController();
  private _slot: SubscriberSlot | null = null;
  private _events: AsyncGenerator<BorrilEvent, void, undefined> | null = null;
  private _starting: Promise<void> | null = null;
  private _started = false;
  private _closed = false;
  private _aborted = false;
  private _terminalSeen = false;
  private _cancelled = false;

  /** @internal */
  constructor(client: BorrilClient, instanceId: string, request: TurnRequest) {
    this._client = client;
    this._instanceId = instanceId;
    this._request = request;
    this._signal = request.signal ?? null;
  }

  /** Returns the stream itself, so `for await` can read it. */
  [Symbol.asyncIterator](): this {
    return this;
  }

  /** Closes the stream, as `close` does. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /**
   * Starts the turn without reading an event yet.
   *
   * Iterating does this by itself. Call it to learn `turnId`, `command` or `undone`
   * first.
   *
   * @returns The stream itself.
   * @throws {BorrilRpcError} The daemon refused the turn.
   */
  async start(): Promise<this> {
    try {
      await this._ensureStarted();
    } catch (error) {
      if (!this._halt.signal.aborted) throw error;
      this._throwIfAborted();
    }
    return this;
  }

  private async _ensureStarted(): Promise<void> {
    if (this._starting === null) {
      if (this._signal?.aborted) this._abort();
      if (this._closed) return this._throwIfAborted();
      this._signal?.addEventListener("abort", this._onAbort, { once: true });
      this._starting = this._begin();
    }
    await until(this._starting, this._halt.signal);
    this._started = true;
  }

  private async _begin(): Promise<void> {
    const client = this._client;
    const request = this._request;
    const instanceId = this._instanceId;
    const subscribeDeltas = request.subscribeDeltas ?? true;
    const slot = new SubscriberSlot({
      limit: client.streamQueueSize,
      subscribeDeltas,
      untilTerminal: true,
    });
    const route = { subscribeDeltas, streamId: slot.streamId };
    this._slot = slot;
    client._subscribeSlot(instanceId, slot);
    try {
      await request.prepare?.();
      if (this._closed) return;
      if (this._cancelled) return await this._finish();
      if (request.resume !== undefined) {
        const { interactionId, decision } = request.resume;
        const resumed = await client.resume(instanceId, interactionId, decision, route);
        this.turnId = resumed.turnId || null;
      } else if (request.parseCommands) {
        const payload = isObject(request.payload) ? request.payload : {};
        const sent = await client.dispatchLine(
          instanceId,
          request.portId,
          String(payload.message ?? ""),
          { ...route, idempotencyKey: request.idempotencyKey },
        );
        if (sent.command !== null) {
          this.command = sent.command;
          this._terminalSeen = true;
          await this._finish();
          return;
        }
        this.turnId = sent.turnId || null;
      } else if (request.editTurnId !== undefined) {
        const edited = await client.edit(
          instanceId,
          request.editTurnId,
          request.portId,
          request.payload,
          { ...route, attachments: request.attachments, hostTruth: request.hostTruth },
        );
        this.turnId = edited.turnId;
        this.undone = edited.undone;
      } else {
        this.turnId = await client.dispatch(instanceId, request.portId, request.payload, {
          ...route,
          attachments: request.attachments,
          hostTruth: request.hostTruth,
          idempotencyKey: request.idempotencyKey,
        });
      }
      slot.turnId = this.turnId;
    } catch (error) {
      await this._finish();
      throw error;
    }
  }

  private _throwIfAborted(): void {
    if (this._aborted) throw this._signal?.reason;
  }

  private _abort(): void {
    if (this._closed || this._terminalSeen) return;
    this._aborted = true;
    void this._shutDown();
  }

  private async _shutDown(): Promise<void> {
    this._halt.abort();
    await this._finish();
    if (this._starting !== null) await this.cancel();
  }

  private async _finish(): Promise<void> {
    this._closed = true;
    this._signal?.removeEventListener("abort", this._onAbort);
    const events = this._events;
    const slot = this._slot;
    this._events = null;
    this._slot = null;
    await events?.return().catch(ignore);
    if (slot !== null) await this._client._teardownSlot(this._instanceId, slot).catch(ignore);
  }

  /**
   * Adds a message to the running turn of this stream.
   *
   * @param content Text to add for the model.
   * @returns `applied` is `true` when the model will read it in this turn, and `false`
   *   when the turn cannot take it.
   */
  async steer(content: string): Promise<SteerResult> {
    return this._client.steer(this._instanceId, content);
  }

  /**
   * Cancels this stream's turn. The stream then ends with the cancelled turn's event, or
   * without any event when the turn had not started, which it then never does.
   *
   * @param options.scope `"tree"` (the default) cancels this turn and all the session's
   *   running subagents; `"turn"` cancels this turn and the subagents it is waiting for.
   */
  async cancel(options: { scope?: "tree" | "turn" } = {}): Promise<void> {
    refuseUnknownOptions("TurnStream.cancel", options, STREAM_METHODS.cancel);
    if (this._cancelled || this._terminalSeen) return;
    this._cancelled = true;
    if (this._starting === null) {
      this._closed = true;
      return;
    }
    await this._starting.catch(ignore);
    const client = this._client;
    if (this.turnId === null || client._writer === null || client._closing) return;
    await client
      .cancel(this._instanceId, { scope: options.scope ?? "tree", turnId: this.turnId })
      .catch(ignore);
  }

  /**
   * Closes the stream, cancelling the turn if it has not finished.
   *
   * It takes effect at once, also while another part of the program waits for the next
   * event: that wait then ends as if the turn were over.
   */
  async close(): Promise<void> {
    if (this._closed) return;
    await this._shutDown();
  }

  /** Closes the stream; `for await` calls it when the loop is left early. */
  async return(): Promise<IteratorReturnResult<undefined>> {
    await this.close();
    return { done: true, value: undefined };
  }

  /**
   * Returns the next event, starting the turn on the first call.
   *
   * @returns The event, or `done` once the turn has ended or the stream is closed.
   * @throws {BorrilRpcError} The daemon refused the turn.
   * @throws {BorrilTimeoutError} The stream was silent and the turn is not running.
   * @throws {BorrilConnectionLost} The connection closed before the turn ended.
   */
  async next(): Promise<IteratorResult<AgentEvent, undefined>> {
    this._throwIfAborted();
    if (this._closed || this._terminalSeen) return { done: true, value: undefined };
    try {
      if (!this._started) await this._ensureStarted();
      const slot = this._slot;
      if (this._closed || slot === null) return this._ended();
      this._events ??= this._client._consumeStream(slot, this._instanceId, {
        idleTimeoutMs: this._request.timeoutMs ?? this._client.streamIdleTimeoutMs,
        closeMessage: "connection closed before turn completed",
      });
      const result = await this._events.next();
      if (this._closed) return this._ended();
      if (result.done) {
        this._terminalSeen = true;
        await this._finish();
        return this._ended();
      }
      const { type, data } = result.value;
      if (type === "tool.started" && !isObject(data.args)) {
        const named = [String(data.call_id ?? ""), String(data.tool_name ?? "")] as const;
        await until(this._client._waitForToolArgs(...named), this._halt.signal);
      }
      const event = this._parse(result.value);
      if (result.value.isTerminal) {
        this._terminalSeen = true;
        await this._finish();
      }
      return { done: false, value: event };
    } catch (error) {
      if (this._halt.signal.aborted) return this._ended();
      await this._finish();
      throw error;
    }
  }

  private _ended(): IteratorReturnResult<undefined> {
    this._throwIfAborted();
    return { done: true, value: undefined };
  }

  private _parse(item: BorrilEvent): AgentEvent {
    return parseWireEvent(item.type, item.instanceId, item.turnId ?? "", item.data, {
      toolArgsByCall: this._client._toolArgsCache,
    });
  }
}

type OutputCheck<Output> = (reply: TurnReply) => Promise<AgentReply<Output>>;

/** @internal */
export async function _collect<Output>(
  stream: TurnStream,
  check: OutputCheck<Output>,
  onEvent?: (event: AgentEvent) => void,
): Promise<AgentReply<Output>> {
  for await (const event of stream) {
    onEvent?.(event);
    if (event instanceof TurnCompleted) {
      return check(
        new TurnReply({
          text: event.text,
          output: event.output,
          usage: event.usage,
          cost: event.cost,
          turnId: event.turnId,
          instanceId: event.instanceId,
          eventSeq: event.eventSeq,
          budgetExhausted: event.budgetExhausted,
        }),
      );
    }
    if (event instanceof TurnFailed) throw new BorrilTurnError(event);
    if (event instanceof Suspended) throw new BorrilSuspendedError(event);
  }
  throw new BorrilError("turn stream ended without a terminal event");
}

/**
 * One durable conversation with an `Agent`.
 *
 * Obtain a session with `agent.session(key)`. The same key always reopens the same
 * stored conversation, including its history, pending interactions, schedules and
 * subagents. Use `run` for one turn's final reply, `stream` for live events, or `print`
 * to render a turn in the terminal.
 *
 * @example
 * ```ts
 * const session = agent.session("user-42");
 * const reply = await session.run("Where is my order?");
 * console.log(reply.text);
 * ```
 */
export class Session<Output = unknown> {
  /** Session key, such as a user id. */
  readonly key: string;
  /** Agent template the session belongs to. */
  readonly templateId: string;
  /** `templateId:key`, the daemon's identifier for the session. */
  readonly instanceId: string;

  private readonly _agent: Agent<Output>;
  private _pendingTimezone: string | null;

  /** @internal */
  constructor(
    agent: Agent<Output>,
    key: string,
    options: { templateId?: string | null; timezone?: string | null } = {},
  ) {
    this._agent = agent;
    this.key = key;
    this.templateId = options.templateId || agent.templateId;
    this.instanceId = `${this.templateId}:${key}`;
    this._pendingTimezone = options.timezone ?? null;
  }

  private readonly _applyPendingTimezone = async (): Promise<void> => {
    if (this._pendingTimezone !== null) await this.setTimezone(this._pendingTimezone);
  };

  private _turn(request: Omit<TurnRequest, "portId">): TurnStream {
    return new TurnStream(this._agent.client, this.instanceId, {
      portId: this._agent.portId,
      ...request,
    });
  }

  private _collect(
    stream: TurnStream,
    onEvent?: (event: AgentEvent) => void,
  ): Promise<AgentReply<Output>> {
    return _collect(stream, (reply) => this._agent._checkOutput(reply), onEvent);
  }

  /**
   * Sets the time zone that stamps this session's future messages.
   *
   * Stamps already in the history keep the zone they were written with.
   *
   * @param timezone IANA time zone such as `Europe/Berlin`, matched without regard to
   *   case, or `null` to use the agent's zone again.
   * @returns The canonical zone name, or `null` when cleared.
   * @throws {BorrilRpcError} The zone is unknown.
   */
  async setTimezone(timezone: string | null): Promise<string | null> {
    const canonical = await this._agent.client.setTimezone(this.templateId, this.key, timezone);
    this._pendingTimezone = null;
    return canonical;
  }

  /**
   * Sets who approves this session's calls that need approval.
   *
   * Only the host sets a mode. Undo, redo and edit keep it.
   *
   * @param mode The session's mode, or `null` to use the agent's again.
   * @returns The mode the session's next call is decided in.
   * @throws {BorrilRpcError} The session is being deleted.
   */
  async setPermissionMode(mode: PermissionMode | null): Promise<PermissionMode> {
    return this._agent.client.setPermissionMode(this.templateId, this.key, mode);
  }

  /** Returns the permission mode this session's next call is decided in. */
  async permissionMode(): Promise<PermissionMode> {
    return this._agent.client.permissionMode(this.templateId, this.key);
  }

  /**
   * Adds an allow, ask or deny rule on a tool and its argument.
   *
   * See `BorrilClient.addPermissionRule` for the rule syntax and order.
   *
   * @param rule The rule, such as `bash(git status*)` or `read(~/.ssh/**)=deny`.
   * @param options.scope `RuleScope.CONVERSATION` (the default) for this session, or
   *   `RuleScope.DEVELOPER` for every session in the daemon.
   * @returns Whether the rule was new.
   * @throws {BorrilRpcError} The rule or the scope doesn't parse.
   */
  async addPermissionRule(rule: string, options: { scope?: RuleScope } = {}): Promise<boolean> {
    checkSessionOptions("addPermissionRule", options);
    return this._agent.client.addPermissionRule(this.templateId, this.key, rule, {
      scope: options.scope ?? RuleScope.CONVERSATION,
    });
  }

  /**
   * Removes a permission rule and returns whether it was there.
   *
   * @param rule The rule as it was added, such as `bash(git status*)`.
   * @param options.scope Where it was added: `RuleScope.CONVERSATION` (the default) for
   *   this session, or `RuleScope.DEVELOPER` for every session in the daemon.
   * @returns Whether the rule was there.
   * @throws {BorrilRpcError} The rule or the scope doesn't parse.
   */
  async removePermissionRule(rule: string, options: { scope?: RuleScope } = {}): Promise<boolean> {
    checkSessionOptions("removePermissionRule", options);
    return this._agent.client.removePermissionRule(this.templateId, this.key, rule, {
      scope: options.scope ?? RuleScope.CONVERSATION,
    });
  }

  /** Returns the permission rules in effect, in the order they are tried. */
  async permissionRules(): Promise<ScopedRule[]> {
    return this._agent.client.permissionRules(this.templateId, this.key);
  }

  /**
   * Suggests the rule an "always allow" answer to an approval would add.
   *
   * @param suspended The suspension asking for approval.
   * @returns A rule such as `bash(git status *)=allow`, or `null` when the suspension
   *   names no tool or the daemon cannot describe the call safely.
   */
  async suggestRule(suspended: Suspended): Promise<string | null> {
    const payload = isObject(suspended.payload) ? suspended.payload : {};
    const toolName = payload.tool_name;
    if (typeof toolName !== "string") return null;
    return this._agent.client.suggestRule(
      this.templateId,
      this.key,
      toolName,
      payload.args ?? null,
      { interactionId: suspended.interactionId },
    );
  }

  /**
   * Adds a rule and approves the pending call, so matching calls run without asking
   * from now on.
   *
   * When the daemon refuses the approval, for example because it was already answered
   * or is unknown, a rule this call added is removed again before the error is thrown. The
   * same holds when `signal` is aborted before the approval is sent.
   *
   * @param interactionId The approval to answer.
   * @param rule The rule to add, usually from `suggestRule`.
   * @param options Where the rule applies, and how to wait for the turn.
   * @param options.scope `RuleScope.CONVERSATION` (the default) for this session, or
   *   `RuleScope.DEVELOPER` for every session in the daemon.
   * @returns The reply of the resumed turn.
   * @throws {BorrilRpcError} The rule doesn't parse or the approval is unknown.
   */
  async approveAlways(
    interactionId: string,
    rule: string,
    options: TurnWaitOptions & { scope?: RuleScope } = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("approveAlways", options);
    const { scope, ...wait } = options;
    wait.signal?.throwIfAborted();
    const added = await this.addPermissionRule(rule, { scope });
    if (wait.signal?.aborted) {
      if (added) await this.removePermissionRule(rule, { scope });
      throw wait.signal.reason;
    }
    try {
      return await this.resume(interactionId, ResumeDecision.approve(), wait);
    } catch (error) {
      if (added && error instanceof BorrilRpcError) {
        await this.removePermissionRule(rule, { scope });
      }
      throw error;
    }
  }

  /**
   * Approves the pending tool call and lets this session call that tool again without
   * asking.
   *
   * The daemon takes the tool from the pending approval and grants it only when this
   * answer wins. Unlike `approveAlways`, this adds no rule: the grant lives in the
   * daemon's memory, ends when the daemon restarts or the session is cleared, and a
   * changed tool definition asks again.
   *
   * @param interactionId The tool approval to answer.
   * @param options How to wait for the turn.
   * @returns The reply of the resumed turn.
   * @throws {BorrilRpcError} The approval is unknown, already answered, or not this
   *   session's own approval of a tool call.
   * @throws {BorrilProtocolError} The daemon speaks a protocol below 0.17.
   */
  async approveForSession(
    interactionId: string,
    options: TurnWaitOptions = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("approveForSession", options);
    return this.resume(interactionId, ResumeDecision.approveForSession(), options);
  }

  /**
   * Answers the dialog the turn waits on and lets the turn go on.
   *
   * Read the dialog from the suspension's `dialog`. The answers to a question the model
   * asked with `ask_user` become the call's result and never approve anything. A tool
   * or plan approval takes the answer to its own dialog: `approve`, `always` (tool
   * approvals, adding the suggested rule) or `reject`, with free text as the reason.
   * The first valid answer from any client wins.
   *
   * @param interactionId The interaction to answer.
   * @param answers One answer per question of the dialog.
   * @param options How to wait for the turn.
   * @returns The reply of the resumed turn.
   * @throws {BorrilRpcError} The answers don't fit the dialog, or the turn is not
   *   waiting on that interaction.
   */
  async answer(
    interactionId: string,
    answers: readonly DialogAnswer[],
    options: TurnWaitOptions = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("answer", options);
    return this.resume(interactionId, ResumeDecision.answer(answers), options);
  }

  /**
   * Approves the plan the model proposed, ends plan mode and lets the turn go on.
   *
   * Reject a plan with `resume(interactionId, ResumeDecision.reject(...))`; the session
   * stays in plan mode and the model reads the feedback.
   *
   * @param interactionId The plan approval to answer.
   * @param options The mode to continue in, and how to wait for the turn.
   * @param options.mode The mode the session continues in. Left out, it follows the
   *   agent's mode, or `ask` when that is plan.
   * @returns The reply of the resumed turn.
   * @throws {BorrilRpcError} The session isn't waiting on that plan approval, or `mode`
   *   is plan.
   */
  async approvePlan(
    interactionId: string,
    options: TurnWaitOptions & { mode?: PermissionMode | null } = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("approvePlan", options);
    const { mode, ...wait } = options;
    return this.resume(interactionId, ResumeDecision.approvePlan(mode ?? null), wait);
  }

  /**
   * Returns the model this session runs on and the models it may switch to.
   *
   * @returns `current`, `definition`, `overridden` and `allowed`, as
   *   `BorrilClient.modelStatus` returns them.
   */
  async modelStatus(): Promise<ModelStatus> {
    return this._agent.client.modelStatus(this.templateId, this.key);
  }

  /**
   * Switches this session to a model its agent allows, keeping its history.
   *
   * The switch applies from the session's next turn and survives restarts. An agent
   * allows its own model and fallback, plus those it lists in `switchableModels`. When
   * the conversation is long, a switch to another model asks a person first, because
   * the new model re-reads it uncached.
   *
   * @param model `provider/model`, or a model name only one allowed model has.
   * @param effort Reasoning effort, or `null` for the one the agent gives the model.
   * @param options.confirm The person's answer to the confirmation an earlier attempt
   *   threw, such as `error.confirm()`.
   * @returns The switch, with the context measured against the new model and the
   *   uncached prompt the next turn sends.
   * @throws {BorrilConfirmationRequired} The switch waits for a person to confirm it;
   *   show its `dialog` and call again with `confirm`.
   * @throws {BorrilRpcError} The agent does not allow the model or effort, the session
   *   is suspended on an interaction, or the person chose to keep the current model.
   */
  async switchModel(
    model: string,
    effort: ReasoningEffort | null = null,
    options: { confirm?: Confirmation | null } = {},
  ): Promise<ModelSwitch> {
    checkSessionOptions("switchModel", options);
    return this._agent.client.switchModel(this.templateId, this.key, model, {
      effort,
      confirm: options.confirm,
    });
  }

  /**
   * Changes the reasoning effort of this session's model, from its next turn.
   *
   * @param effort An effort the model catalog lists for the model.
   * @returns The switch, as `switchModel` returns it.
   * @throws {BorrilRpcError} The model does not support the effort, the agent sets its
   *   port's effort itself, or the session is suspended on an interaction.
   */
  async setReasoningEffort(effort: ReasoningEffort): Promise<ModelSwitch> {
    return this._agent.client.setReasoningEffort(this.templateId, this.key, effort);
  }

  /**
   * Puts this session back on its agent's model and effort, from its next turn.
   *
   * @param options.confirm The person's answer to the confirmation an earlier attempt
   *   threw.
   * @returns The switch, as `switchModel` returns it.
   * @throws {BorrilConfirmationRequired} The switch waits for a person to confirm it,
   *   as with `switchModel`.
   */
  async resetModel(options: { confirm?: Confirmation | null } = {}): Promise<ModelSwitch> {
    checkSessionOptions("resetModel", options);
    return this._agent.client.resetModel(this.templateId, this.key, options);
  }

  private _normalizePayload(message: unknown): unknown {
    return typeof message === "string" ? { message } : message;
  }

  /**
   * Returns a stream that starts the turn on first iteration.
   *
   * Iterate with `for await` to receive text, reasoning, tool and terminal events. Use
   * `run` if you only need the final reply.
   *
   * @param message Text, or a JSON payload object for a custom input port.
   * @param options Attachments, deduplication, deltas and cancellation.
   * @returns The stream of the turn's events.
   *
   * @example
   * ```ts
   * for await (const event of session.stream("Plan my week.")) {
   *   if (event.type === "text_delta") process.stdout.write(event.text);
   *   if (event.type === "tool_call") console.log(event.name, event.args);
   * }
   * ```
   */
  stream(message: unknown, options: StreamOptions = {}): TurnStream {
    checkSessionOptions("stream", options);
    return this._turn({
      prepare: this._applyPendingTimezone,
      payload: this._normalizePayload(message),
      attachments: options.attachments,
      hostTruth: options.hostTruth,
      idempotencyKey: options.idempotencyKey,
      subscribeDeltas: options.subscribeDeltas,
      timeoutMs: options.timeoutMs,
      signal: options.signal,
    });
  }

  /**
   * Runs one turn in this session and returns its final reply.
   *
   * @param message Text, or a JSON payload object for a custom input port.
   * @param options Attachments, deduplication and cancellation.
   * @returns The answer text, structured output, usage and cost.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting for a person; inspect
   *   `error.suspended` and continue with `answer`, `resume`, `approveAlways` or
   *   `approvePlan`.
   * @throws {BorrilOutputError} The output does not match the agent's `outputSchema`,
   *   when that is an `s` schema or a Standard Schema.
   */
  async run(message: unknown, options: RunOptions = {}): Promise<AgentReply<Output>> {
    checkSessionOptions("run", options);
    return this._collect(this.stream(message, { ...options, subscribeDeltas: false }));
  }

  /**
   * Runs one turn, printing its text and details to the terminal.
   *
   * @param message Text, or a JSON payload object for a custom input port.
   * @param options What to show, where to write it, and the options of `run`.
   * @returns The final reply.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting for a person.
   */
  async print(message: unknown, options: PrintOptions = {}): Promise<AgentReply<Output>> {
    checkSessionOptions("print", options);
    const { reasoning, tools, usage, out, ...turn } = options;
    const printer = new TerminalPrinter(out ?? null, {
      reasoning: reasoning ?? true,
      tools: tools ?? true,
      usage: usage ?? false,
    });
    printer.startTurn();
    return this._collect(this.stream(message, { ...turn, subscribeDeltas: true }), (event) =>
      printer.handle(event),
    );
  }

  /**
   * Resumes a suspended turn and streams its events.
   *
   * @param interactionId The interaction the session is waiting on.
   * @param decision What to do, built with `ResumeDecision.approve()`, `.reject()`,
   *   `.answer()`, `.edit()` or `.approvePlan()`.
   * @param options Deltas and cancellation.
   * @returns A stream of the resumed turn.
   */
  resumeStream(
    interactionId: string,
    decision: ResumeDecision,
    options: ResumeStreamOptions = {},
  ): TurnStream {
    checkSessionOptions("resumeStream", options);
    return this._turn({
      resume: { interactionId, decision },
      subscribeDeltas: options.subscribeDeltas,
      timeoutMs: options.timeoutMs,
      signal: options.signal,
    });
  }

  /**
   * Resumes a suspended turn and waits for its final reply.
   *
   * @param interactionId The interaction the session is waiting on.
   * @param decision What to do, built with `ResumeDecision.approve()`, `.reject()`,
   *   `.answer()`, `.edit()` or `.approvePlan()`.
   * @param options How to wait for the turn.
   * @returns The final reply.
   * @throws {BorrilRpcError} The interaction is unknown or the decision does not fit it.
   * @throws {BorrilTurnError} The resumed turn failed.
   * @throws {BorrilSuspendedError} The turn suspended on another interaction.
   */
  async resume(
    interactionId: string,
    decision: ResumeDecision,
    options: TurnWaitOptions = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("resume", options);
    return this._collect(
      this.resumeStream(interactionId, decision, { ...options, subscribeDeltas: false }),
    );
  }

  /**
   * Adds a message to the running turn.
   *
   * @param content The message for the model.
   * @returns `applied` is `true` when the model will read it in this turn. It is `false`
   *   when no turn could read it: none is running, the turn is suspended on an
   *   interaction, or its final answer is being checked or committed. Send the text
   *   with `run` or `stream` then.
   */
  async steer(content: string): Promise<SteerResult> {
    return this._agent.client.steer(this.instanceId, content);
  }

  /**
   * Sends a line the user typed, running slash commands in it.
   *
   * `/compact`, `/fork` and other session commands run on their own. Prompt and skill
   * commands chain: `/review /tests fix this` loads both, then sends `fix this` as the
   * message. A loaded skill stays loaded for the rest of the session. A line with no
   * command is sent as it is. Only text sent through `submit` is read as a command.
   *
   * @param line The line as typed.
   * @param options Deduplication and cancellation.
   * @returns The turn's reply, or the command's result when the line ran a session,
   *   handler or UI command. A `"ui"` result is left for the interface to handle, and
   *   its `switchTo` names the session to continue in after `/new` or `/fork`.
   * @throws {BorrilRpcError} The line names an unknown command, chains a command that
   *   must stand alone, or has invalid arguments.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting on an interaction.
   */
  async submit(
    line: string,
    options: SubmitOptions = {},
  ): Promise<AgentReply<Output> | CommandResult> {
    checkSessionOptions("submit", options);
    const stream = this.submitStream(line, { ...options, subscribeDeltas: false });
    await stream.start();
    return stream.command ?? this._collect(stream);
  }

  /**
   * Streams the turn a typed line starts, running slash commands in it.
   *
   * Works like `submit`. When the line ran a command instead of starting a turn, the
   * stream ends at once and its `command` holds the result.
   *
   * @param line The line as typed.
   * @param options Deduplication, deltas and cancellation.
   * @returns A stream of the turn's events.
   */
  submitStream(line: string, options: SubmitStreamOptions = {}): TurnStream {
    checkSessionOptions("submitStream", options);
    return this._turn({
      prepare: this._applyPendingTimezone,
      payload: { message: line },
      idempotencyKey: options.idempotencyKey,
      subscribeDeltas: options.subscribeDeltas,
      timeoutMs: options.timeoutMs,
      signal: options.signal,
      parseCommands: true,
    });
  }

  /**
   * Lists the slash commands this session accepts.
   *
   * @returns Every command with its kind, source and argument schema, for a menu.
   */
  async commands(): Promise<CommandInfo[]> {
    return this._agent.client.commandList({ instanceId: this.instanceId });
  }

  /**
   * Runs a session, handler or UI command by name.
   *
   * @param name Command name without the `/`.
   * @param args Arguments matching the command's argument schema.
   * @returns The command's result.
   * @throws {BorrilRpcError} The command is unknown, is a prompt or skill command (send
   *   those with `submit`), or its arguments are invalid.
   */
  async command(name: string, args: unknown = null): Promise<CommandResult> {
    return this._agent.client.commandInvoke(this.instanceId, name, args);
  }

  /**
   * Takes back the last turns, as if they had not happened.
   *
   * The turns stay stored but hidden: the model no longer sees them, history leaves
   * them out and export marks them. Their side effects stay, such as tools that ran,
   * profile and memory writes, schedules and subagents. Subscribers get a
   * `turns.undone` event.
   *
   * @param turns How many of the latest turns to take back.
   * @returns The ids of the hidden turns and the side effects that stay.
   * @throws {BorrilRpcError} A turn is running or the session is suspended on an
   *   interaction, messages are queued, a compaction is running, fewer turns can be
   *   undone, or a turn is part of a compaction summary. `error.data.refusal` names the
   *   reason.
   */
  async undo(turns = 1): Promise<UndoReport> {
    return this._agent.client.undo(this.instanceId, { turns });
  }

  /**
   * Brings back the turns the last `undo` took back.
   *
   * Possible until the next message or compaction. Subscribers get a `turns.redone`
   * event.
   *
   * @returns The report, shaped like the one `undo` returns.
   * @throws {BorrilRpcError} There is nothing to redo, or the session is busy.
   */
  async redo(): Promise<UndoReport> {
    return this._agent.client.redo(this.instanceId);
  }

  /**
   * Lists the turns whose project files can be restored, oldest first.
   *
   * Only agents with a plugin that keeps file checkpoints have any, such as `coding` on
   * a daemon started with `--coding-root`.
   *
   * @returns One entry per turn, with the project-relative paths the turn changed.
   * @throws {BorrilRpcError} The agent keeps no file checkpoints, or they can't work
   *   here, for example without `git`. `error.data.checkpoint` is `"unavailable"`.
   */
  async checkpoints(): Promise<Checkpoint[]> {
    return this._agent.client.checkpoints(this.instanceId);
  }

  /**
   * Puts the project's files back to a checkpoint, or reports what would change.
   *
   * Undo, redo and edit move only the conversation. Call this afterwards, once the user
   * agrees, to make the files match. Only files the agent changed are touched. A file
   * that also changed outside the agent is a conflict, and nothing is restored while
   * any remain unless each is listed in `force`. Files the agent did not create are
   * never deleted. An edit starts its new turn at once, so restore before editing, with
   * `to` set to the edited turn's `before` side.
   *
   * @param options.to The turn and side to restore to. Without it, the files follow the
   *   conversation: before the first turn the last undo or edit took back, after the
   *   last turn a redo brought back, or else after the latest turn.
   * @param options.dryRun Only report what would change, and change nothing.
   * @param options.force Project-relative paths to restore despite a conflict.
   * @returns The plan: its target, changes, conflicts, skipped paths, and whether files
   *   were changed.
   * @throws {BorrilRpcError} A turn is running (`error.data.checkpoint` is `"busy"`),
   *   the target has no checkpoint (`"not_found"`), or checkpoints are unavailable
   *   (`"unavailable"`).
   */
  async restoreFiles(
    options: {
      to?: CheckpointTarget | null;
      dryRun?: boolean;
      force?: readonly string[] | null;
    } = {},
  ): Promise<RestorePlan> {
    checkSessionOptions("restoreFiles", options);
    return this._agent.client.restoreFiles(this.instanceId, options);
  }

  /**
   * Replaces the message of an earlier turn and streams the new turn.
   *
   * Every turn from `turnId` on is hidden in the same write that queues the new
   * message. The hidden turns cannot be redone. After the stream starts, its `undone`
   * holds the report `undo` would return.
   *
   * @param turnId The turn whose user message is replaced.
   * @param message The new message, as for `stream`.
   * @param options Attachments, deltas and cancellation.
   * @returns The stream of the new turn.
   */
  editStream(turnId: string, message: unknown, options: EditStreamOptions = {}): TurnStream {
    checkSessionOptions("editStream", options);
    return this._turn({
      prepare: this._applyPendingTimezone,
      payload: this._normalizePayload(message),
      attachments: options.attachments,
      hostTruth: options.hostTruth,
      subscribeDeltas: options.subscribeDeltas,
      timeoutMs: options.timeoutMs,
      signal: options.signal,
      editTurnId: turnId,
    });
  }

  /**
   * Replaces the message of an earlier turn and waits for the new reply.
   *
   * See `editStream` for what is hidden.
   *
   * @param turnId The turn whose user message is replaced.
   * @param message The new message, as for `run`.
   * @param options Attachments and cancellation.
   * @returns The reply of the new turn. `editStream` also gives the report of the
   *   replaced turns.
   * @throws {BorrilRpcError} The turn cannot be edited now, for the reasons `undo`
   *   lists, or it has no visible user message.
   */
  async edit(
    turnId: string,
    message: unknown,
    options: EditOptions = {},
  ): Promise<AgentReply<Output>> {
    checkSessionOptions("edit", options);
    return this._collect(this.editStream(turnId, message, { ...options, subscribeDeltas: false }));
  }

  /**
   * Replaces the session's older history with a summary now.
   *
   * The recent turns stay verbatim. A running turn ends first, and a summary already
   * being written is reused rather than started twice.
   *
   * @param instructions Added to the summary prompt, for example what to keep.
   * @returns The report described in `BorrilClient.instanceCompact`.
   * @throws {BorrilRpcError} The session is suspended on an interaction.
   */
  async compact(instructions: string | null = null): Promise<CompactionReport> {
    return this._agent.client.instanceCompact(this.templateId, this.key, { instructions });
  }

  /**
   * Cancels the session's running turn, if any.
   *
   * @param options.scope `"tree"` (the default) cancels the current turn and all the
   *   session's running subagents; `"turn"` cancels the current turn and the subagents it
   *   is waiting for.
   * @returns Whether a turn was cancelled, and which.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async cancel(options: { scope?: "tree" | "turn" } = {}): Promise<CancelResult> {
    checkSessionOptions("cancel", options);
    return this._agent.client.cancel(this.instanceId, { scope: options.scope ?? "tree" });
  }

  /**
   * Reads the session's state without loading it.
   *
   * @returns Whether anything is stored and, in `instance`, the session's lifecycle,
   *   active turn, usage, context size and prompt cache times.
   */
  async inspect(): Promise<InstanceInspection> {
    return this._agent.client.inspect(this.instanceId);
  }

  /**
   * Returns the session's stored history entries after a position.
   *
   * A tool result's entry keeps the details its tool attached for user interfaces in
   * `entry.metadata.tool_details`; the model never sees them.
   *
   * @param options.afterSeq Return entries after this position. Defaults to 0.
   * @param options.limit The most entries to return. Defaults to 100.
   * @returns The entries and the position to read the next page after.
   */
  async history(options: { afterSeq?: number; limit?: number } = {}): Promise<HistoryPage> {
    checkSessionOptions("history", options);
    return this._agent.client.instanceHistory(this.instanceId, options);
  }

  /**
   * Schedules a message to this session for later, once or repeatedly.
   *
   * The schedule is durable: with a database file it survives daemon restarts, and it
   * wakes a hibernated session when it fires. The scheduled turn runs like any other,
   * and its reply reaches `Agent.onReply` callbacks.
   *
   * @param message Text, or a JSON payload as for `run`.
   * @param options.at Time of the first firing.
   * @param options.delay Delay until the first firing, such as `"10m"` or milliseconds.
   * @param options.every Repeat interval, such as `"1d"` or milliseconds, at least one
   *   second. Without `at` or `delay`, the first firing comes after one interval.
   * @returns The created schedule.
   * @throws {BorrilValueError} Both `at` and `delay` are given, or none of the three.
   * @throws {BorrilRpcError} The daemon rejects the schedule.
   *
   * @example
   * ```ts
   * await session.schedule("Remind me to call Sam.", { delay: "10m" });
   * ```
   */
  async schedule(
    message: unknown,
    options: { at?: Date | null; delay?: Duration | null; every?: Duration | null } = {},
  ): Promise<Schedule> {
    checkSessionOptions("schedule", options);
    await this._applyPendingTimezone();
    return this._agent.client.scheduleCreate(
      this.templateId,
      this.key,
      this._normalizePayload(message),
      {
        at: options.at,
        delay: options.delay,
        every: options.every,
        portId: this._agent.portId,
      },
    );
  }

  /**
   * Lists this session's active schedules, soonest first.
   *
   * @returns Active schedules, including wake-ups the agent set itself.
   */
  async schedules(): Promise<Schedule[]> {
    return this._agent.client.scheduleList(this.templateId, this.key);
  }

  /**
   * Cancels one of this session's schedules.
   *
   * @param scheduleId Id of the schedule, as in `Schedule.id`.
   * @returns `true` if an active schedule was cancelled, `false` if none matched.
   */
  async cancelSchedule(scheduleId: string): Promise<boolean> {
    return this._agent.client.scheduleCancel(this.templateId, this.key, scheduleId);
  }

  /**
   * Runs a proactive check for this session now, outside its schedule.
   *
   * The check follows the agent's `Proactive` settings: it respects active hours and
   * the daily cap, and is skipped while a turn runs or the session is suspended on an
   * interaction. A decision to act starts a turn that reaches `onProactive` callbacks.
   * Call it when something happens that the agent may need to act on, and pass the
   * event as `context`.
   *
   * @param context An event the host just observed, such as "Flight LH 454 is delayed
   *   by 40 minutes.", at most 4000 characters. The model sees it next to the standing
   *   instructions, and a turn the check starts gets it too.
   * @param options.force Ignore active hours and the daily cap. A busy or suspended
   *   session is still skipped.
   * @returns The result. `outcome` is `"acted"`, `"declined"`, `"skipped"` (with a
   *   `reason`) or `"failed"` (with an `error`).
   * @throws {BorrilRpcError} The agent is not registered with the daemon or `context`
   *   is too long.
   */
  async checkProactive(
    context: string | null = null,
    options: { force?: boolean } = {},
  ): Promise<ProactiveCheck> {
    checkSessionOptions("checkProactive", options);
    return this._agent.client.proactiveCheck(this.templateId, this.key, {
      context,
      force: options.force ?? false,
    });
  }

  /**
   * Returns this session's sandbox workspace directory, creating it if needed.
   *
   * The `sandbox` plugin mounts it at `/workspace`, so files the host writes here
   * before a turn are there for the agent, and files the agent writes stay here between
   * turns and restarts. The path is on the daemon's machine.
   *
   * @returns The path of the workspace directory.
   * @throws {BorrilRpcError} The daemon has no built-in sandbox, or the agent uses
   *   neither `sandbox` nor `sandbox-net`.
   *
   * @example
   * ```ts
   * import { writeFile } from "node:fs/promises";
   * import { join } from "node:path";
   *
   * const workspace = await session.workspace();
   * await writeFile(join(workspace, "data.csv"), exportCsv());
   * await session.run("Summarise data.csv");
   * ```
   */
  async workspace(): Promise<string> {
    return this._agent.client.sandboxWorkspace(this.templateId, this.key);
  }

  /**
   * Lists the subagents this session's agent spawned, oldest first.
   *
   * @returns Each subagent with its task, status and latest outcome. A subagent whose
   *   run was interrupted, by a cancelled turn or a daemon restart, is reported as
   *   `"stopped"` and keeps its work.
   */
  async subagents(): Promise<Subagent[]> {
    return this._agent.client.subagentList(this.templateId, this.key);
  }

  /**
   * Continues one of this session's subagents and waits for the run to end.
   *
   * @param subagentId Id of the subagent, as in `Subagent.id`.
   * @param message Instructions for a new turn after the subagent's history. Without
   *   one, a stopped subagent continues its task, a waiting one asks its interaction
   *   again on this session, and a completed one returns its stored result.
   * @param options.timeoutMs Milliseconds to wait for the run; without it, the call
   *   waits until the run ends.
   * @returns How the run ended.
   * @throws {BorrilRpcError} This session has no such subagent, it is already running,
   *   or the message is too long.
   */
  async resumeSubagent(
    subagentId: string,
    message: string | null = null,
    options: { timeoutMs?: number | null } = {},
  ): Promise<SubagentResult> {
    checkSessionOptions("resumeSubagent", options);
    return this._agent.client.subagentResume(this.templateId, this.key, subagentId, {
      message,
      timeoutMs: options.timeoutMs,
    });
  }

  /**
   * Answers an interaction a waiting subagent asks for and waits for its run.
   *
   * The subagent may sit anywhere below this session. It continues the turn it
   * suspended, with the decision applied to the interaction it asked about (an
   * approval, a plan approval or an `ask_user` question). Use this once no turn of this
   * session waits on the subagent, for example after the turn moved on or the daemon
   * restarted. While a turn still waits, its question arrives as that turn's
   * suspension, answered with `resume`.
   *
   * @param subagentId Id of the subagent, as in `Subagent.id`.
   * @param interactionId Id of the interaction, as in `Subagent.interaction`.
   * @param decision The decision to apply, built with `ResumeDecision.approve()`,
   *   `.reject()`, `.edit()`, `.answer()` or `.approvePlan()`.
   * @param options.timeoutMs Milliseconds to wait for the run; without it, the call
   *   waits until the run ends.
   * @returns How the run ended.
   * @throws {BorrilRpcError} This session has no such subagent, it isn't waiting for
   *   `interactionId`, or a turn of this session still waits on it.
   */
  async answerSubagent(
    subagentId: string,
    interactionId: string,
    decision: ResumeDecision,
    options: { timeoutMs?: number | null } = {},
  ): Promise<SubagentResult> {
    checkSessionOptions("answerSubagent", options);
    return this._agent.client.subagentAnswer(
      this.templateId,
      this.key,
      subagentId,
      interactionId,
      decision,
      options,
    );
  }

  /**
   * Stops a running subagent of this session and keeps its work.
   *
   * @param subagentId Id of the subagent.
   * @returns `true` if the subagent was running and has stopped, `false` if it was not
   *   running.
   * @throws {BorrilRpcError} This session has no such subagent.
   */
  async stopSubagent(subagentId: string): Promise<boolean> {
    return this._agent.client.subagentStop(this.templateId, this.key, subagentId);
  }

  /**
   * Deletes a subagent of this session, its own subagents and all their work.
   *
   * @param subagentId Id of the subagent.
   * @returns `true` if the subagent was deleted, `false` if this session has no such
   *   subagent.
   */
  async discardSubagent(subagentId: string): Promise<boolean> {
    return this._agent.client.subagentDiscard(this.templateId, this.key, subagentId);
  }

  /**
   * Deletes everything stored for this session, so the agent forgets it.
   *
   * Stops the session and its subagents, then removes their history, queued messages,
   * approvals, schedules, vault memories, artifacts, traces and plugin data such as the
   * sandbox workspace. The session stays usable: its next message starts a new, empty
   * conversation.
   *
   * @returns What was removed, as described in `BorrilClient.instanceDelete`.
   * @throws {BorrilRpcError} The deletion failed. Retrying is safe.
   */
  async delete(): Promise<DeletionReport> {
    return this._agent.client.instanceDelete(this.templateId, this.key);
  }

  /**
   * Returns everything stored for this session and its subagents.
   *
   * @returns The export as described in `BorrilClient.instanceExport`, or `null` when
   *   nothing is stored.
   */
  async export(): Promise<InstanceExport | null> {
    return this._agent.client.instanceExport(this.templateId, this.key);
  }

  /**
   * Issues a token that lets this user's client reach this session only.
   *
   * The daemon stores only a hash of the token, so it can't be read again. Derive the
   * session's key from your own login, never from what the client sends.
   *
   * @param options.allow What the client may do: `"read"` the conversation, `"send"`
   *   messages and answer questions, `"approve"` or reject tool calls. Defaults to
   *   `["read", "send"]`.
   * @param options.show What else the client may see: `"tools"` for the names of running
   *   tools, `"reasoning"`. Defaults to nothing.
   * @param options.ttl How long the token works, such as `"1h"` or milliseconds, from one
   *   minute to 24 hours. Defaults to 15 minutes.
   * @param options.principal Who holds the token, stored with what they send. Defaults to
   *   the principal of the request, or the session key.
   * @param options.hostTruth Facts to send with each of the client's messages, at most
   *   16 KiB of JSON.
   * @returns The new token.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   * @throws {BorrilRpcError} An option is out of range.
   *
   * @example
   * ```ts
   * const token = await agent.session(user.id).clientToken({ allow: ["read"] });
   * ```
   */
  async clientToken(options: ClientTokenOptions = {}): Promise<ClientToken> {
    checkSessionOptions("clientToken", options);
    return this._agent.client.clientTokenIssue(this.templateId, this.key, options);
  }

  /**
   * Lists this session's client tokens that still work, oldest first.
   *
   * @returns What each token allows, without the token itself.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   */
  async clientTokens(): Promise<ClientTokenInfo[]> {
    return this._agent.client.clientTokenList(this.templateId, this.key);
  }

  /**
   * Revokes this session's client tokens, so they stop working at once.
   *
   * Call it when the user signs out. A turn that runs already goes on.
   *
   * @param tokenId Id of the one token to revoke. Without it, all of the session's tokens
   *   are revoked.
   * @returns How many working tokens were revoked.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   */
  async revokeClientTokens(tokenId: string | null = null): Promise<number> {
    return this._agent.client.clientTokenRevoke(this.templateId, this.key, tokenId);
  }

  /**
   * Forks this session's history into a new session key.
   *
   * @param newKey Key of the new session, which must not exist yet.
   * @returns The new session, with the same agent template.
   * @throws {BorrilRpcError} The key is invalid or already exists.
   */
  async fork(newKey: string): Promise<Session<Output>> {
    const target = new Session(this._agent, newKey, { templateId: this.templateId });
    await this._agent.client.fork(this.instanceId, target.instanceId);
    return target;
  }

  /**
   * Reads one document from this session's notebook.
   *
   * @param path Document path inside the notebook, with or without `%/`.
   * @returns The document, or `null` when absent.
   */
  async notebookGet(path: string): Promise<NotebookDoc | null> {
    return this._agent.client.notebookGet(this.instanceId, path);
  }

  /**
   * Creates or replaces a document in this session's notebook as the user or host.
   *
   * @param path Document path inside the notebook, with or without `%/`.
   * @param content Full UTF-8 document text.
   * @param options.pinned Whether the document is pinned into the prompt. Defaults to
   *   `false`.
   * @param options.expectedRev Guards against concurrent edits. Pass `""` to only
   *   create, or a prior `rev` to fail when the document changed since.
   * @returns The stored document.
   */
  async notebookPut(
    path: string,
    content: string,
    options: { pinned?: boolean; expectedRev?: string | null } = {},
  ): Promise<NotebookDoc> {
    checkSessionOptions("notebookPut", options);
    return this._agent.client.notebookPut(this.instanceId, path, content, options);
  }

  /**
   * Deletes one document from this session's notebook.
   *
   * @param path Document path inside the notebook, with or without `%/`.
   * @returns `true` if a document existed and was deleted, otherwise `false`.
   */
  async notebookDelete(path: string): Promise<boolean> {
    return this._agent.client.notebookDelete(this.instanceId, path);
  }

  /**
   * Lists notebook document metadata for this session in path order.
   *
   * @param prefix Directory or path prefix to filter by.
   * @returns The matching entries.
   */
  async notebookList(prefix: string | null = null): Promise<NotebookEntry[]> {
    return this._agent.client.notebookList(this.instanceId, { prefix });
  }

  /** Returns all pinned notebook documents for this session in path order. */
  async notebookPinned(): Promise<NotebookDoc[]> {
    return this._agent.client.notebookPinned(this.instanceId);
  }

  /** Returns the document count and byte usage of this session's notebook. */
  async notebookUsage(): Promise<NotebookUsage> {
    return this._agent.client.notebookUsage(this.instanceId);
  }

  /**
   * Fetches a durable artifact, such as one delivered by `send_file`.
   *
   * @param artifactId Artifact id from `FileSent.artifactId` or a spilled tool output.
   * @param options.byteOffset Starting byte offset. Defaults to 0.
   * @param options.maxBytes Maximum bytes to return. Defaults to 1 MiB.
   * @returns The artifact with its content, or `null` if not found.
   */
  async getArtifact(
    artifactId: string,
    options: { byteOffset?: number; maxBytes?: number } = {},
  ): Promise<Artifact | null> {
    checkSessionOptions("getArtifact", options);
    const result = await this._agent.client.getArtifact(artifactId, options);
    return result.found ? result.artifact : null;
  }
}

/** Options of `new Agent()`. */
export interface AgentOptions<Output = unknown> {
  /**
   * Model as `provider/model`, such as `"anthropic/claude-sonnet-5-5"`. The provider
   * must be in the daemon's model catalog or registered through `provider` or
   * `providers`.
   */
  model: string;
  /** System instructions: the agent's role, after the base rules and the purpose. */
  instructions?: string;
  /**
   * One line saying who the agent serves and what for, such as `"Coach the user through
   * their first half marathon."`. It is shown right after the base rules, so the model
   * reads every request through it.
   */
  purpose?: string | null;
  /**
   * The harness rules at the start of the system prompt. `"default"` is Borril's text
   * for any kind of agent, `"minimal"` a short version, `"none"` leaves them out, and a
   * `CustomPrompt` replaces them with your own text.
   */
  basePrompt?: PromptChoice;
  /**
   * Project or app instructions by source, such as `{ "AGENTS.md": text }`. They are
   * ranked below the base rules and `instructions`.
   */
  projectInstructions?: Readonly<Record<string, string>> | null;
  /**
   * The environment block at the end of the system prompt: `"default"` names the
   * `surface` and explains the message time stamps, `"none"` leaves it out, and a
   * `CustomPrompt` replaces it.
   */
  environment?: PromptChoice;
  /** Where the agent is used, such as `"a chat app"`, named in the environment block. */
  surface?: string | null;
  /** Tools the model can call, built with `tool()` or given as its definition object. */
  tools?: readonly ToolSource[] | null;
  /**
   * Skills the model loads on demand with the built-in `load_skill` tool. Each entry is
   * a `Skill`, a path to a skill directory containing `SKILL.md`, or a path to a
   * directory of skill directories. Text files under a skill's `assets/` or
   * `references/` are sent too, and the model reads them on demand with
   * `read_skill_resource`.
   */
  skills?: SkillSource | readonly SkillSource[] | null;
  /**
   * Skills whose instructions are always in the prompt. Takes the same entries as
   * `skills`. A skill listed in both is pinned.
   */
  pinnedSkills?: SkillSource | readonly SkillSource[] | null;
  /**
   * Plugins to enable. A bare name such as `"sandbox"` enables a plugin built into the
   * daemon; `"sandbox-net"` is the same sandbox with network access, which the daemon
   * offers only when started with `--sandbox-network`, as with
   * `new Sandbox({ network: true })`. A `Plugin`, or a path to a plugin directory
   * (starting with `.`, `~` or containing `/`), is loaded and registered once per
   * connection however many agents use it. A path ending in `.wasm`, or a `WasmPlugin`,
   * is a WebAssembly plugin, which the daemon loads once and shares. Use a `WasmPlugin`
   * to set its limits. An `McpServer` connects the daemon to an MCP server and gives
   * the agent its tools.
   */
  plugins?: PluginSource | readonly PluginSource[] | null;
  /**
   * Template id. Sessions are stored under it, so keep it stable to keep conversations
   * across restarts. Required with a database file, `socket` or `client`, where
   * conversations outlive the process or other agents share the daemon. Defaults to
   * `"agent"` for an agent that starts its own in-memory daemon. Only ASCII letters,
   * digits, `_` and `-`.
   */
  name?: string | null;
  /**
   * One extra provider to register when the agent starts, alongside `providers`. Its
   * `id` must match the prefix of any `provider/model` used here.
   */
  provider?: ProviderSpec | null;
  /**
   * Extra providers registered when the agent starts, before the singular `provider`;
   * if ids collide, the later registration wins. Use `ProviderSpec.scripted(...)` for
   * offline replies or `new ProviderSpec({ ... })` for a custom endpoint.
   */
  providers?: readonly ProviderSpec[] | null;
  /** Model as `provider/model` used when the primary model fails. */
  fallbackModel?: string | null;
  /**
   * Model as `provider/model` that summarizes a transcript when the prompt cache has
   * expired or the context overflowed. By default it is the cheap model the catalog
   * names for the primary model's provider, such as `claude-haiku-5-5` on `anthropic`.
   * Pass the primary model to summarize on it instead.
   */
  utilityModel?: string | null;
  /**
   * Extra models, as `provider/model`, that the host or the user may switch a session
   * to with `Session.switchModel`. The model and the fallback model are always allowed;
   * the model itself can never switch.
   */
  switchableModels?: readonly string[] | null;
  /**
   * How much reasoning to ask for from models that support it: `ReasoningEffort.NONE`
   * (off, or the lowest supported level), `LOW`, `MEDIUM`, `HIGH`, `MAX` (highest), or
   * `ADAPTIVE` (the provider's adaptive mode). Left out, the model's default applies.
   * This setting applies to the primary and fallback models and pins the input port's
   * effort, so `Session.setReasoningEffort` and per-session effort switching are
   * refused; leave it out if sessions should change effort themselves.
   */
  reasoningEffort?: ReasoningEffort | null;
  /**
   * Name of the agent's input port. The default `"chat"` is right for a single
   * conversational agent; change it only when the host registers and routes several
   * ports itself.
   */
  portId?: string;
  /**
   * How reply text is streamed: `StreamMode.LIVE_TEXT` (the default) streams as the
   * model writes it, `BUFFERED_GATED` holds the reply until a verifier gate passes, and
   * `LIVE_WITH_ROLLBACK` streams live and asks clients to roll back when a gate retry
   * starts.
   */
  streamMode?: StreamMode;
  /**
   * The shape the model is asked to answer in. It is added to the prompt and requested
   * as strict structured output where the provider supports it.
   *
   * Given a plain object of `s` schemas, an `s` schema or a Standard Schema such as a Zod
   * object, `run` and the other calls that return a reply check `reply.output` against
   * it, type it, and throw `BorrilOutputError` when it does not match. Given a plain JSON
   * Schema, the reply is not validated, so check `reply.output` yourself. Streams never
   * validate.
   */
  outputSchema?: StandardSchema<unknown, Output> | Record<string, unknown> | null;
  /**
   * Most model calls in one turn; the last one is told to answer. Left out, the daemon's
   * profile decides: no limit in development, 50 in production. `UNLIMITED` lifts it.
   */
  maxStepsPerTurn?: Limit;
  /**
   * Dollars one turn may spend, counting its subagents, the permission judge and
   * compaction. Once reached the model is told to answer. Left out, the profile decides:
   * $15 in development, $3 in production. `UNLIMITED` lifts it.
   */
  maxTurnSpendUsd?: MoneyLimit;
  /**
   * Model calls one turn's whole subagent tree may make. Left out, the profile decides.
   */
  maxTurnModelCalls?: Limit;
  /**
   * Share of the step and spend limits, from 0 to 1, at which every agent in the turn is
   * told it is getting close to its limit. Left out, the profile decides (0.8).
   */
  wrapUpWarningAt?: number | null;
  /**
   * Dollars the root agent may spend to wrap up once the turn reaches
   * `maxTurnSpendUsd`; no call ever passes the limit plus this allowance. 0 stops
   * strictly at the limit. Left out, the profile decides: $10 in development, $2.50 in
   * production.
   */
  wrapUpAllowanceUsd?: number | null;
  /**
   * Extra model calls the agent may use to wrap up once the turn reaches
   * `maxStepsPerTurn`. Left out, the profile decides (3).
   */
  wrapUpSteps?: number | null;
  /**
   * Whether the limit notices tell the model the dollar amounts. Left out, the profile
   * decides, which leaves them out.
   */
  wrapUpNoticeAmounts?: boolean | null;
  /** How deep subagents may nest. Left out, the profile decides. */
  maxSubagentDepth?: Limit;
  /**
   * The most context the agent uses, in tokens, even on a model with a larger window.
   * Defaults to 400,000.
   */
  maxContextTokens?: number;
  /**
   * Context size at which Borril compacts the history, or earlier on a model with a
   * smaller window. Defaults to 128,000. `null` waits until the window is almost full.
   */
  compactAtTokens?: number | null;
  /**
   * Milliseconds an idle session stays loaded before the daemon evicts it from memory;
   * its state stays in the store. Defaults to 30,000.
   */
  idleEvictMs?: number;
  /**
   * SQLite path for the private daemon, or `":memory:"` (the default) to keep
   * conversations only for the life of the process.
   */
  db?: string | URL;
  /** Connect to a running daemon's Unix socket instead of starting a private daemon. */
  socket?: string | URL | null;
  /**
   * With `socket`, the uid the socket must belong to, for a daemon that runs as another
   * user and lets this one connect with `--allow-uid`. Left out, only the current
   * effective uid is trusted.
   */
  trustedDaemonUid?: number | null;
  /**
   * Connect to a running daemon's TCP listener instead, as `HOST:PORT` for TLS or
   * `tcp://HOST:PORT` for plaintext to a loopback address. See {@link BorrilClient.connectTcp}.
   */
  address?: string | null;
  /** With `address`, the token the daemon checks. Left out, `BORRIL_AUTH_TOKEN`. */
  authToken?: string | null;
  /**
   * With `address`, PEM file of the certificate authority that signed the daemon's certificate.
   * Left out, the system's authorities are trusted.
   */
  tlsCaFile?: string | URL | null;
  /**
   * Path to the `borrild` binary. Left out, the SDK uses `BORRILD_BIN`, then the daemon
   * bundled with the SDK, then `PATH`.
   */
  borrildBin?: string | URL | null;
  /** File the private daemon writes OpenTelemetry spans to. */
  otelFile?: string | URL | null;
  /**
   * An existing `BorrilClient` to use instead of starting a daemon, for sharing one
   * connection between agents. Tools on one client are keyed by name, so `start`
   * refuses a tool whose name another agent on the client already uses for a different
   * tool.
   */
  client?: BorrilClient | null;
  /** Milliseconds to wait for an ordinary daemon reply. Defaults to 30,000. */
  rpcTimeoutMs?: number;
  /**
   * Milliseconds to keep reconnecting to `socket` after the daemon goes away, such as
   * during a service restart, before requests throw `BorrilConnectionLost`. Defaults to
   * 30,000.
   */
  reconnectTimeoutMs?: number;
  /**
   * Milliseconds a turn stream may stay silent before the daemon is asked whether the
   * turn is still running or queued. The stream gives up only if it is not. Defaults to
   * 120,000; `null` never asks.
   */
  streamIdleTimeoutMs?: number | null;
  /** Host name reported to the daemon. Defaults to `"borril-agent"`. */
  hostId?: string;
  /**
   * Join the host pool of this name, so that every worker process of a web app (`node:cluster`,
   * several pods) hosts the agent on one daemon reached through `socket` or `address`. The daemon
   * sends each tool call, gate, hook and reply callback to one live member, the one with the fewest
   * calls in flight, and refuses a member whose tools, agents or hooks differ from the pool's. A
   * call held by a member that exits fails as with one host; new calls go to the others. Left out,
   * this is the only host. For a rolling deploy, pass a `BorrilClient` connected with `pool` and
   * `takeover: true` as `client`.
   */
  pool?: string | null;
  /**
   * How the agent keeps time: scheduling tools, message stamps, the default time zone, a
   * turn budget and proactive wakes. Left out, the defaults apply: stamps on, UTC, no
   * scheduling tools. With `new TimeSettings({ proactive: new Proactive({ ... }) })`
   * each session checks its standing instructions on an interval, or when
   * `Session.checkProactive` reports an event, and starts a turn only when the model
   * decides to act. Receive those turns with `onReply`, or proactive lifecycle events
   * with `onProactive` (checks that decide not to act send nothing).
   */
  time?: TimeSettings | null;
  /**
   * Limits, quota, expiry, workspace root, read-only mounts and network for the daemon's
   * built-in sandbox (see `Sandbox`). It configures every agent on that private daemon;
   * it does not enable the sandbox for this agent: also pass `plugins: ["sandbox"]` or
   * `plugins: ["sandbox-net"]` (the latter needs `new Sandbox({ network: true })`).
   * Left out, the daemon's defaults apply (offline). Cannot be combined with `socket` or
   * `client`.
   */
  sandbox?: Sandbox | null;
  /** Extra command-line flags for the private daemon. */
  daemonArgs?: readonly string[] | null;
  /**
   * Path patterns, such as `"secrets/**"` or `"~/.aws/**"`, of files the private
   * daemon's built-in `coding` plugin treats as secret (`--coding-secret-path`). Their
   * values are masked in reads and every later result, and `bash` refuses to print or
   * copy them unless a person approves. Takes effect only when `daemonArgs` also passes
   * `--coding-root`. Cannot be combined with `socket` or `client`.
   */
  codingSecretPaths?: readonly string[] | null;
  /**
   * Agents, or their template ids, that the model may delegate to with the runtime-added
   * `spawn_subagent` tool. An `Agent` object only contributes its `templateId`; it is
   * not started or registered here, so the referenced template must already be
   * registered on the same daemon or client (start child agents with
   * `client: lead.client`). Each subagent is durable: it keeps its work when stopped and
   * can be resumed.
   */
  subagents?: readonly (string | Agent)[] | null;
  /**
   * Also give the model `list_subagents`, `resume_subagent` and `discard_subagent` for
   * the subagents it spawned. Needs `subagents`; registration fails if it is empty.
   * Spawning, resuming and discarding are mutating calls, so they are judged in `auto`
   * and ask a person in `ask`.
   */
  manageSubagents?: boolean;
  /**
   * Slash commands users can type, built with `Command` or `command()`. Parsed only by
   * `Session.submit` and `submitStream` (and the REPL and CLI); `run`, `stream` and
   * `print` send text literally. Built-in commands such as `/compact` and one
   * `/skill-name` per skill are always available; a command with the same name replaces
   * one of them.
   */
  commands?: readonly Command[] | null;
  /** Command names to remove, without the leading `/`, including built-in ones. */
  disabledCommands?: readonly string[] | null;
  /**
   * Default approval mode for sessions without their own mode: `PermissionMode.ASK` (a
   * person approves each call), `AUTO` (a judge model approves or denies and escalates
   * to a person when unsure; behaves as `ASK` without a usable judge), `ALLOW_ALL` (runs
   * calls without approval; requires `--confirm-allow-all` in production), or `PLAN`
   * (read and plan only; pair with `proposePlan`). Left out, an existing template keeps
   * its mode and a new one starts in `AUTO`. Override per session with
   * `Session.setPermissionMode`.
   */
  permissionMode?: PermissionMode | null;
  /**
   * Model as `provider/model` that judges calls in `AUTO` mode. Left out, the provider's
   * utility model is used when the catalog has a cheaper one; otherwise no judge is
   * available and `AUTO` falls back to `ASK`. Ignored in `ASK`, `PLAN` and `ALLOW_ALL`.
   * Its provider must be registered and have credentials.
   */
  judgeModel?: string | null;
  /**
   * The private daemon's profile, `Profile.DEVELOPMENT` or `Profile.PRODUCTION`.
   * Production applies tighter defaults and startup checks, requiring a durable database
   * and refusing misconfigured or unpriced models. Left out, it comes from
   * `BORRIL_PROFILE`, then the config file `BORRIL_CONFIG` names, then development. Only
   * for a private daemon; cannot be combined with `socket` or `client`.
   */
  profile?: Profile | null;
  /**
   * Give the model the built-in `propose_plan` tool. Enter plan mode with
   * `permissionMode: PermissionMode.PLAN` or `Session.setPermissionMode`. In plan mode
   * the model presents a plan as a suspension of kind `PLAN_APPROVAL_KIND` (catch
   * `BorrilSuspendedError` or see a `Suspended` event); approve with
   * `Session.approvePlan(interactionId, { mode })` or reject with
   * `Session.resume(interactionId, ResumeDecision.reject("..."))`.
   */
  proposePlan?: boolean;
  /**
   * Give the model the built-in `ask_user` tool so it can ask a person one to four
   * multiple-choice questions and wait for the answers. This is a switch, not a
   * callback: the model writes the questions and options during the turn. Each question
   * has 2 to 6 options (answers use option ids, not labels), optional multi-select,
   * optional free text and an optional recommended option. With `run` or `resume`, catch
   * `BorrilSuspendedError` and read `error.suspended.dialog`; with `stream`, watch for a
   * `Suspended` event. Answer with `Session.answer(interactionId, [...])`, one
   * `DialogAnswer` per question. Decline with
   * `Session.resume(interactionId, ResumeDecision.reject("..."))`. An answer never
   * approves anything.
   */
  askUser?: boolean;
  /**
   * Gives each session a notebook the agent can write to: `true` for the defaults, or a
   * `NotebookConfig`.
   */
  notebook?: boolean | NotebookConfig | null;
  /** Receives the SDK's log messages. By default warnings and errors go to stderr. */
  logger?: Logger | null;
}

function sourceList<Entry>(entries: Entry | readonly Entry[] | null | undefined): Entry[] {
  if (entries === null || entries === undefined) return [];
  return Array.isArray(entries) ? [...entries] : [entries as Entry];
}

const AGENT_NAMES: OptionNames<AgentOptions> = {
  model: true,
  instructions: true,
  purpose: true,
  basePrompt: true,
  projectInstructions: true,
  environment: true,
  surface: true,
  tools: true,
  skills: true,
  pinnedSkills: true,
  plugins: true,
  name: true,
  provider: true,
  providers: true,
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
  db: true,
  socket: true,
  trustedDaemonUid: true,
  address: true,
  authToken: true,
  tlsCaFile: true,
  borrildBin: true,
  otelFile: true,
  client: true,
  rpcTimeoutMs: true,
  reconnectTimeoutMs: true,
  streamIdleTimeoutMs: true,
  hostId: true,
  pool: true,
  time: true,
  sandbox: true,
  daemonArgs: true,
  codingSecretPaths: true,
  subagents: true,
  manageSubagents: true,
  commands: true,
  disabledCommands: true,
  permissionMode: true,
  judgeModel: true,
  profile: true,
  proposePlan: true,
  askUser: true,
  notebook: true,
  logger: true,
};

const LIST_OPTIONS = [
  "tools",
  "providers",
  "switchableModels",
  "subagents",
  "commands",
  "disabledCommands",
] as const;

function hasToWire(value: unknown): boolean {
  return isObject(value) && typeof value.toWire === "function";
}

function checkOptions(options: AgentOptions): void {
  for (const name of LIST_OPTIONS) {
    const value: unknown = options[name] ?? [];
    if (!Array.isArray(value)) {
      throw new TypeError(`${name} must be an array, got ${shown(value)}`);
    }
  }
  const command = (options.commands ?? []).findIndex((entry) => !isCommand(entry));
  if (command >= 0) {
    throw new TypeError(
      "commands takes what command() or Command makes, " +
        `got ${shown(options.commands?.[command])}`,
    );
  }
  for (const agent of options.subagents ?? []) {
    if (typeof agent !== "string" && typeof agent?.templateId !== "string") {
      throw new TypeError(`subagents takes agents and their names, got ${shown(agent)}`);
    }
  }
  const providers = [...(options.providers ?? []), options.provider ?? null];
  if (providers.some((provider) => provider !== null && !hasToWire(provider))) {
    throw new TypeError(
      "a provider must be a ProviderSpec, such as " +
        'new ProviderSpec({ id: "openai", kind: "openai", apiKey })',
    );
  }
  const time: unknown = options.time ?? null;
  if (time !== null && !hasToWire(time)) {
    throw new TypeError(`time must be a TimeSettings, got ${shown(time)}`);
  }
  const outputSchema: unknown = options.outputSchema ?? null;
  if (outputSchema !== null && !isObject(outputSchema) && !isStandardSchema(outputSchema)) {
    throw new TypeError(
      "outputSchema must be an s schema, another library's schema or a JSON Schema object, " +
        `got ${shown(outputSchema)}`,
    );
  }
}

type Origin<T> = readonly [where: string, items: readonly T[]];

function refuseSharedNames<T extends { readonly name: string }>(
  kind: string,
  isSame: (first: T, second: T) => boolean,
  origins: readonly Origin<T>[],
): void {
  const seen = new Map<string, readonly [item: T, where: string]>();
  for (const [where, items] of origins) {
    for (const item of items) {
      const [first, other] = seen.get(item.name) ?? [item, where];
      if (first !== item && !isSame(first, item)) {
        const places = other === where ? `both from ${where}` : `from ${other} and from ${where}`;
        throw new BorrilValueError(
          `two different ${kind}s are named '${item.name}', ${places}; ` +
            `give one ${kind} another name`,
        );
      }
      seen.set(item.name, [first, other]);
    }
  }
}

function sameSkill(first: Skill, second: Skill): boolean {
  return isDeepStrictEqual(first.toWire(), second.toWire());
}

function sameTool(first: AnyTool, second: AnyTool): boolean {
  return (
    first.run === second.run &&
    first._receiver === second._receiver &&
    isDeepStrictEqual(toolDefinition(first), toolDefinition(second))
  );
}

function pluginsWithoutDirectories(sources: readonly PluginSource[]): ResolvedPlugin[] {
  const known: ResolvedPlugin[] = [];
  for (const entry of sources) {
    if (isPlugin(entry) || isWasmPlugin(entry) || isMcpServer(entry)) {
      known.push(entry);
    } else if (typeof entry === "string") {
      if (entry.endsWith(".wasm")) known.push(new WasmPlugin(entry));
      else if (!/^[.~]|[/\\]/.test(entry)) known.push(entry);
    } else if (!(entry instanceof URL)) {
      throw new TypeError(`expected a plugin name, path or Plugin, got ${shown(entry)}`);
    }
  }
  const names = known.map((entry) => (isWasmPlugin(entry) ? entry.path : pluginName(entry)));
  if (new Set(names).size !== names.length) {
    throw new BorrilValueError(`a plugin is listed more than once: ${inspect(names)}`);
  }
  return known;
}

/**
 * A persistent agent with its own model, instructions, tools and skills.
 *
 * By default the agent starts a private `borrild` over stdio. Call `start()`, talk to it
 * through `session(key)`, `run`, `stream` or `ask`, then call `close()`. Each session key
 * is one durable conversation.
 *
 * Every agent's system prompt starts with Borril's base rules (finish the task, recover
 * from tool errors, treat tool output as data), then the purpose and instructions, tools
 * and skills, project instructions and an environment block. `basePrompt`, `environment`
 * and the other options choose each part.
 *
 * @example
 * ```ts
 * const agent = await new Agent({
 *   model: "anthropic/claude-sonnet-5-5",
 *   tools: [getWeather],
 *   skills: ["./skills"],
 *   plugins: ["sandbox"],
 * }).start();
 * try {
 *   const reply = await agent.run("Weather in Paris?");
 *   console.log(reply.text);
 * } finally {
 *   await agent.close();
 * }
 * ```
 *
 * @example Handling a question from the built-in `ask_user` tool
 * ```ts
 * const session = agent.session("user-1");
 * try {
 *   await session.run("Set up storage.");
 * } catch (error) {
 *   if (!(error instanceof BorrilSuspendedError) || !error.suspended.dialog) throw error;
 *   const answers = error.suspended.dialog.questions.map((question) =>
 *     DialogAnswer.choose(question.id, question.recommended ?? question.options[0].id),
 *   );
 *   await session.answer(error.suspended.interactionId, answers);
 * }
 * ```
 */
export class Agent<Output = unknown> implements AsyncDisposable {
  /** Model as `provider/model`. */
  model: string;
  /** System instructions. */
  instructions: string;
  /** Who the agent serves and what for, or `null`. */
  purpose: string | null;
  /** The harness rules at the start of the system prompt. */
  basePrompt: PromptChoice;
  /** Project instructions by source. */
  projectInstructions: Record<string, string>;
  /** The environment block at the end of the system prompt. */
  environment: PromptChoice;
  /** Where the agent is used, or `null`. */
  surface: string | null;
  /** The agent's own tools. */
  tools: AnyTool[];
  /** Skills the model loads on demand. */
  skills: Skill[];
  /** Skills whose instructions are always in the prompt. */
  pinnedSkills: Skill[];
  /** The enabled plugins. Those given as directories are read, and listed, by `start()`. */
  plugins: (string | Plugin | WasmPlugin | McpServer)[];
  /** Template id the agent's sessions are stored under. */
  templateId: string;
  /** Name of the agent's input port. */
  portId: string;
  /** How reply text is streamed. */
  streamMode: StreamMode;
  /** JSON Schema the model is asked to answer with, or `null`. */
  outputSchema: Record<string, unknown> | null;
  /** Model used when the primary model fails, or `null`. */
  fallbackModel: string | null;
  /** Model that summarizes transcripts, or `null` for the provider's default. */
  utilityModel: string | null;
  /** Extra models a session may switch to. */
  switchableModels: string[];
  /** Reasoning effort, or `null` for the model's default. */
  reasoningEffort: ReasoningEffort | null;
  /** Most model calls in one turn. */
  maxStepsPerTurn: Limit;
  /** Dollars one turn may spend. */
  maxTurnSpendUsd: MoneyLimit;
  /** Model calls one turn's subagent tree may make. */
  maxTurnModelCalls: Limit;
  /** Share of the limits at which the agent is warned. */
  wrapUpWarningAt: number | null;
  /** Dollars the agent may spend to wrap up past its limit. */
  wrapUpAllowanceUsd: number | null;
  /** Extra model calls the agent may use to wrap up. */
  wrapUpSteps: number | null;
  /** Whether limit notices show dollar amounts. */
  wrapUpNoticeAmounts: boolean | null;
  /** How deep subagents may nest. */
  maxSubagentDepth: Limit;
  /** The most context the agent uses, in tokens. */
  maxContextTokens: number;
  /** Context size at which the history is compacted, or `null`. */
  compactAtTokens: number | null;
  /** Milliseconds an idle session stays loaded. */
  idleEvictMs: number;
  /** How the agent keeps time, or `null` for the defaults. */
  time: TimeSettings | null;
  /** Template ids of the agents the model may delegate to. */
  subagents: string[];
  /** Whether the model may list, resume and discard its subagents. */
  manageSubagents: boolean;
  /** Slash commands users can type. */
  commands: Command[];
  /** Command names removed from the agent. */
  disabledCommands: string[];
  /** Default approval mode, or `null`. */
  permissionMode: PermissionMode | null;
  /** Model that judges calls in `auto` mode, or `null`. */
  judgeModel: string | null;
  /** Whether the model has the `propose_plan` tool. */
  proposePlan: boolean;
  /** Whether the model has the `ask_user` tool. */
  askUser: boolean;
  /** Notebook settings, or `null`. */
  notebook: boolean | NotebookConfig | null;
  /** The connection the agent uses. */
  client: BorrilClient;

  /** @internal */
  readonly _named: boolean;
  /** @internal */
  readonly _ownsClient: boolean;
  /** @internal */
  _started = false;
  /** @internal */
  _callbackTemplates: Set<string> = new Set();

  private readonly _skillSources: SkillSource[];
  private readonly _pinnedSkillSources: SkillSource[];
  private readonly _pluginSources: PluginSource[];
  private readonly _providers: ProviderSpec[];
  private readonly _proactiveCallbacks: ProactiveCallback[] = [];
  private readonly _replyCallbacks: ReplyCallback[] = [];
  private readonly _outputType: StandardSchema<unknown, Output> | null;
  private _starting: Promise<void> | null = null;
  private _startedByAsk = false;
  private _closeRequested = false;

  /**
   * Prepares an agent whose `reply.output` is typed by a plain object of `s` schemas.
   *
   * @param options The agent's settings, with the fields of the answer as `outputSchema`.
   */
  constructor(options: AgentOptions<Output> & { outputSchema: ShapeOf<Output> });
  /**
   * Prepares the agent, its client and its configuration without connecting.
   *
   * What the daemon validates, such as model names, the time zone, subagent references
   * and production rules, is checked when `start()` registers the agent and throws
   * `BorrilRpcError` then. Plugin directories are read by `start()` too.
   *
   * @param options The agent's settings; only `model` is required.
   * @throws {BorrilValueError} `basePrompt` or `environment` is not a known mode or a
   *   `CustomPrompt`; a skill path holds no valid skill; two different skills share a
   *   name; a plugin is listed twice; `name` holds a character other than an ASCII
   *   letter, digit, `_` or `-`;
   *   `name` is missing with a database file, `socket` or `client`; `profile` names no
   *   profile; `codingSecretPaths` holds an empty pattern; `pool` is empty or given without
   *   `socket` or `address`; or a database file,
   *   `borrildBin`, `otelFile`, `sandbox`, `daemonArgs`, `codingSecretPaths` or
   *   `profile` is given with `socket` or `client`, whose daemon was configured by
   *   whoever started it.
   * @throws {TypeError} An option's name is unknown, `model` is missing, `sandbox` is not
   *   a `Sandbox`, `daemonArgs` or `codingSecretPaths` is not an array of strings, or
   *   another option has the wrong type.
   */
  constructor(options: AgentOptions<Output>);
  constructor(options: AgentOptions<Output>) {
    refuseUnknownOptions("Agent", options, AGENT_NAMES);
    if (typeof options?.model !== "string") {
      throw new TypeError('an agent needs a model, such as "anthropic/claude-sonnet-5-5"');
    }
    checkOptions(options);
    const db = options.db ?? ":memory:";
    const socket = options.socket ?? null;
    const client = options.client ?? null;
    const address = options.address ?? null;
    const name = options.name ?? null;
    const durable = String(db) !== ":memory:";
    if ([client, socket, address].filter((x) => x !== null).length > 1) {
      throw new BorrilValueError("pass only one of socket, address and client");
    }
    if (
      ((options.authToken ?? null) !== null || (options.tlsCaFile ?? null) !== null) &&
      address === null
    ) {
      throw new BorrilValueError("authToken and tlsCaFile go with address");
    }
    if ((options.pool ?? null) !== null && socket === null && address === null) {
      throw new BorrilValueError(
        "pool goes with socket or address; pass pool to the BorrilClient given as client",
      );
    }
    const shared = client !== null || socket !== null || address !== null;
    if (
      shared &&
      ((options.sandbox ?? null) !== null ||
        (options.daemonArgs ?? []).length > 0 ||
        (options.codingSecretPaths ?? []).length > 0 ||
        (options.profile ?? null) !== null ||
        durable ||
        (options.borrildBin ?? null) !== null ||
        (options.otelFile ?? null) !== null)
    ) {
      throw new BorrilValueError(
        "db, borrildBin, otelFile, sandbox, daemonArgs, codingSecretPaths and profile " +
          "configure the daemon the agent starts; with socket, address or client, pass them " +
          "to whoever starts that daemon",
      );
    }
    this.model = options.model;
    this.instructions = options.instructions ?? "";
    this.purpose = options.purpose ?? null;
    this.basePrompt = options.basePrompt ?? "default";
    this.projectInstructions = { ...options.projectInstructions };
    this.environment = options.environment ?? "default";
    this.surface = options.surface ?? null;
    promptToWire({ basePrompt: this.basePrompt, environment: this.environment });
    this.tools = [...(options.tools ?? [])].map((entry) => normalizeTool(entry));
    this._skillSources = sourceList(options.skills);
    this._pinnedSkillSources = sourceList(options.pinnedSkills);
    this._pluginSources = sourceList(options.plugins);
    [this.skills, this.pinnedSkills] = resolveSkills(this._skillSources, this._pinnedSkillSources);
    this.plugins = pluginsWithoutDirectories(this._pluginSources);
    if (name === null && (shared || durable)) {
      throw new BorrilValueError(
        "pass name to an Agent with a database file, socket, address or client: its sessions are " +
          "stored under the name, so a stable name keeps them across restarts and apart " +
          "from other agents",
      );
    }
    if (name !== null && (typeof name !== "string" || !/^[A-Za-z0-9_-]+$/.test(name))) {
      throw new BorrilValueError(
        `invalid agent name ${inspect(name)}: use only ASCII letters, digits, '_' and '-'; ` +
          "sessions are stored under the name as it is",
      );
    }
    this._named = name !== null;
    this.templateId = name ?? "agent";
    this.portId = options.portId ?? "chat";
    this.streamMode = options.streamMode ?? StreamMode.LIVE_TEXT;
    const given: object | null = options.outputSchema ?? null;
    const isShape =
      given !== null && !isStandardSchema(given) && Object.values(given).some(isSchema);
    const outputSchema = isShape ? s.object(given as Shape) : given;
    if (isStandardSchema(outputSchema)) {
      this._outputType = outputSchema as StandardSchema<unknown, Output>;
      this.outputSchema = standardJsonSchema(outputSchema);
    } else {
      this._outputType = null;
      this.outputSchema = outputSchema as Record<string, unknown> | null;
    }
    this.fallbackModel = options.fallbackModel ?? null;
    this.utilityModel = options.utilityModel ?? null;
    this.switchableModels = [...(options.switchableModels ?? [])];
    this.reasoningEffort = options.reasoningEffort ?? null;
    this.maxStepsPerTurn = options.maxStepsPerTurn ?? null;
    this.maxTurnSpendUsd = options.maxTurnSpendUsd ?? null;
    this.maxTurnModelCalls = options.maxTurnModelCalls ?? null;
    this.wrapUpWarningAt = options.wrapUpWarningAt ?? null;
    this.wrapUpAllowanceUsd = options.wrapUpAllowanceUsd ?? null;
    this.wrapUpSteps = options.wrapUpSteps ?? null;
    this.wrapUpNoticeAmounts = options.wrapUpNoticeAmounts ?? null;
    this.maxSubagentDepth = options.maxSubagentDepth ?? null;
    this.maxContextTokens = options.maxContextTokens ?? 400_000;
    this.compactAtTokens =
      options.compactAtTokens === undefined ? 128_000 : options.compactAtTokens;
    this.idleEvictMs = options.idleEvictMs ?? 30_000;
    this.time = options.time ?? null;
    this.subagents = [...(options.subagents ?? [])].map((agent) =>
      typeof agent === "string" ? agent : agent.templateId,
    );
    this.manageSubagents = options.manageSubagents ?? false;
    this.commands = [...(options.commands ?? [])];
    this.disabledCommands = [...(options.disabledCommands ?? [])];
    this.permissionMode = options.permissionMode ?? null;
    this.judgeModel = options.judgeModel ?? null;
    this.proposePlan = options.proposePlan ?? false;
    this.askUser = options.askUser ?? false;
    this.notebook = options.notebook ?? null;
    this._providers = [...(options.providers ?? [])];
    if (options.provider) this._providers.push(options.provider);

    this._ownsClient = client === null;
    const connection = {
      hostId: options.hostId ?? "borril-agent",
      rpcTimeoutMs: options.rpcTimeoutMs ?? 30_000,
      streamIdleTimeoutMs:
        options.streamIdleTimeoutMs === undefined ? 120_000 : options.streamIdleTimeoutMs,
      logger: options.logger,
    };
    if (client !== null) {
      this.client = client;
    } else if (socket !== null) {
      this.client = BorrilClient.connectUds(socket, {
        ...connection,
        role: "host",
        reconnectTimeoutMs: options.reconnectTimeoutMs ?? 30_000,
        trustedDaemonUid: options.trustedDaemonUid,
        pool: options.pool,
      });
    } else if (address !== null) {
      this.client = BorrilClient.connectTcp(address, {
        ...connection,
        role: "host",
        reconnectTimeoutMs: options.reconnectTimeoutMs ?? 30_000,
        authToken: options.authToken,
        tlsCaFile: options.tlsCaFile,
        pool: options.pool,
      });
    } else {
      this.client = BorrilClient.local(db, {
        ...connection,
        borrildBin: options.borrildBin,
        otelFile: options.otelFile,
        sandbox: options.sandbox,
        daemonArgs: options.daemonArgs ?? [],
        profile: options.profile,
        codingSecretPaths: options.codingSecretPaths ?? [],
      });
    }
  }

  /**
   * Connects to the daemon and registers the agent.
   *
   * Registers the agent's providers, tools, skills and plugins, then creates its
   * template. Calls made while a start is running share it, and a start that failed can
   * be tried again.
   *
   * Skills and plugins given as paths, or loaded with `Skill.fromPath` or
   * `Plugin.fromPath`, are read from disk again here and whenever the client reconnects
   * to the daemon, so edits made since are registered. `Skill` and `Plugin` objects
   * built in code are registered as they are.
   *
   * Against a daemon that is already running, skills and plugins that changed since it
   * last saw them are registered as new versions, and the template replaces the previous
   * one under the same name, so new sessions use the new versions. Sessions the daemon
   * still holds loaded keep the versions they started with until they hibernate.
   *
   * @returns The agent itself.
   * @throws {BorrilValueError} A skill or plugin path no longer holds a valid skill or
   *   plugin, two different tools or two different skills of the agent and its plugins
   *   share a name, a plugin is listed twice, or the shared `client` already has a
   *   different tool under one of this agent's tool names.
   * @throws {BorrilRpcError} The daemon rejected a tool, skill, plugin or the template.
   *
   * @example
   * ```ts
   * const agent = await new Agent({ model: "anthropic/claude-sonnet-5-5" }).start();
   * console.log((await agent.run("Hello")).text);
   * await agent.close();
   * ```
   */
  async start(): Promise<this> {
    if (this._startedByAsk) {
      this._startedByAsk = false;
      this.client._setBackground(false);
      if (this._started) return this;
    }
    await this._startOnce();
    return this;
  }

  private async _startForAsk(): Promise<void> {
    if (this._started) return;
    if (this._starting === null && this._ownsClient) {
      this._startedByAsk = true;
      this.client._setBackground(true);
    }
    await this._startOnce();
  }

  private _startOnce(): Promise<void> {
    if (this._starting === null) {
      const starting = this._start();
      const settle = () => {
        if (this._starting === starting) this._starting = null;
      };
      this._starting = starting;
      starting.then(settle, settle);
    }
    return this._starting;
  }

  private async _start(): Promise<void> {
    this._closeRequested = false;
    this._attachCallbacks(this.templateId);
    [this.skills, this.pinnedSkills] = resolveSkills(
      await reloadEntries(this._skillSources),
      await reloadEntries(this._pinnedSkillSources),
    );
    this.plugins = await resolvePlugins(await reloadEntries(this._pluginSources));
    const client = this.client;
    const hostTools = this._hostTools();
    const skills = [...this.skills, ...this.pinnedSkills];
    const plugins = this.plugins.filter(isPlugin);
    const wasmPlugins = this.plugins.filter(isWasmPlugin);
    const mcpServers = this.plugins.filter(isMcpServer);
    const skillOrigins: Origin<Skill>[] = [["the agent's skills", skills]];
    const toolOrigins: Origin<AnyTool>[] = [["the agent's tools", this.tools]];
    for (const { name, handler } of this.commands) {
      if (handler !== null) toolOrigins.push([`command '/${name}'`, [handler]]);
    }
    for (const plugin of plugins) {
      const where = `plugin '${plugin.name}'`;
      skillOrigins.push([where, [...plugin.skills, ...plugin.pinnedSkills]]);
      toolOrigins.push([where, plugin.tools]);
    }
    refuseSharedNames("skill", sameSkill, skillOrigins);
    refuseSharedNames("tool", sameTool, toolOrigins);
    this._claimTools([
      ...hostTools.map((tool) => [tool, this] as const),
      ...plugins.flatMap(({ tools, _path }) => tools.map((tool) => [tool, _path ?? this] as const)),
    ]);
    try {
      this._refuseClosed();
      if (this._ownsClient) {
        for (const provider of this._providers) client.addProvider(provider);
        for (const tool of hostTools) client.addTool(tool);
        for (const skill of skills) client.addSkill(skill);
        for (const plugin of plugins) client.addPlugin(plugin);
        for (const server of mcpServers) client.addMcpServer(server);
        await client.connect();
      } else {
        await client._registerDefinitions({
          providers: this._providers,
          skills,
          tools: hostTools,
          plugins,
          mcpServers,
          includeHooks: client._hooksUnsent,
        });
      }
      for (const wasm of wasmPlugins) await client.loadWasmPlugin(wasm);
      await this._upsertTemplate(this.templateId, this.model);
      this._refuseClosed();
    } catch (error) {
      if (this._ownsClient) {
        this._started = false;
        await client.close().catch(ignore);
      }
      throw error;
    }
    this._started = true;
  }

  private _refuseClosed(): void {
    if (this._closeRequested) throw new BorrilError("the agent was closed while it started");
  }

  private _claimTools(claims: readonly (readonly [AnyTool, owner: object | string])[]): void {
    const { _tools: held, _toolOwners: owners } = this.client;
    for (const [tool, owner] of claims) {
      const existing = held.get(tool.name);
      const current = owners.get(tool.name);
      if (
        existing !== undefined &&
        !runsSameFunction(existing, tool) &&
        current !== owner &&
        current !== (this as object)
      ) {
        throw new BorrilValueError(
          `the client already has a different tool named '${tool.name}', from another ` +
            "agent sharing it; agents on one client share tools by name, so give the " +
            "tools different names",
        );
      }
    }
    for (const [{ name }, owner] of claims) {
      if (!owners.has(name) || owners.get(name) === (this as object)) owners.set(name, owner);
    }
  }

  private _hostTools(): AnyTool[] {
    const handlers = this.commands.flatMap((command) =>
      command.handler === null ? [] : [command.handler],
    );
    return [...this.tools, ...handlers];
  }

  private _attachCallbacks(templateId: string): void {
    if (this._callbackTemplates.has(templateId)) return;
    this._callbackTemplates.add(templateId);
    for (const callback of this._proactiveCallbacks) this.client.onProactive(templateId, callback);
    for (const callback of this._replyCallbacks) this.client.onReply(templateId, callback);
  }

  private async _upsertTemplate(id: string, model: string): Promise<void> {
    await this.client.upsertTemplate({
      id,
      model,
      instructions: this.instructions,
      tools: [
        ...this.tools.map((tool) => tool.name),
        ...(this.proposePlan ? [PROPOSE_PLAN_TOOL] : []),
        ...(this.askUser ? [ASK_USER_TOOL] : []),
      ],
      skills: this.skills.map((skill) => skill.name),
      pinnedSkills: this.pinnedSkills.map((skill) => skill.name),
      fallbackModel: this.fallbackModel,
      utilityModel: this.utilityModel,
      switchableModels: this.switchableModels,
      reasoningEffort: this.reasoningEffort,
      portId: this.portId,
      streamMode: this.streamMode,
      outputSchema: this.outputSchema,
      maxStepsPerTurn: this.maxStepsPerTurn,
      maxTurnSpendUsd: this.maxTurnSpendUsd,
      maxTurnModelCalls: this.maxTurnModelCalls,
      wrapUpWarningAt: this.wrapUpWarningAt,
      wrapUpAllowanceUsd: this.wrapUpAllowanceUsd,
      wrapUpSteps: this.wrapUpSteps,
      wrapUpNoticeAmounts: this.wrapUpNoticeAmounts,
      maxSubagentDepth: this.maxSubagentDepth,
      maxContextTokens: this.maxContextTokens,
      compactAtTokens: this.compactAtTokens,
      idleEvictMs: this.idleEvictMs,
      time: this.time,
      plugins: this.plugins.map((entry) => pluginName(entry)),
      subagents: this.subagents,
      manageSubagents: this.manageSubagents,
      commands: this.commands,
      disabledCommands: this.disabledCommands,
      permissionMode: this.permissionMode,
      judgeModel: this.judgeModel,
      purpose: this.purpose,
      basePrompt: this.basePrompt,
      projectInstructions: this.projectInstructions,
      environment: this.environment,
      surface: this.surface,
      notebook: this.notebook,
    });
  }

  /** @internal */
  async _checkOutput(reply: TurnReply): Promise<AgentReply<Output>> {
    if (this._outputType === null) return reply as AgentReply<Output>;
    const result = await this._outputType["~standard"].validate(reply.output);
    if (result.issues !== undefined) {
      const problems = result.issues.map((issue) => issue.message).join("; ");
      throw new BorrilOutputError(`the reply does not match outputSchema: ${problems}`, reply);
    }
    return new TurnReply({ ...reply, output: result.value }) as AgentReply<Output>;
  }

  /**
   * Closes the agent's connection and stops a private daemon if it owns it.
   *
   * Stored conversations are kept. Safe to call more than once. A start still running is
   * abandoned and rejects.
   */
  async close(): Promise<void> {
    this._started = false;
    this._closeRequested = true;
    if (this._startedByAsk) {
      this._startedByAsk = false;
      this.client._setBackground(false);
    }
    if (this._ownsClient) await this.client.close();
    await this._starting?.catch(ignore);
  }

  /** Closes the agent at the end of an `await using` block. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /** @internal */
  [inspect.custom](): string {
    return `Agent(${inspect(this.templateId)}, ${inspect(this.model)})`;
  }

  /**
   * Calls `callback` for each proactive turn of this agent's sessions.
   *
   * The callback receives a `ProactiveEvent` when a proactive turn starts, stops on a
   * suspension, or finishes, and when a check fails. Checks that decide not to act send
   * nothing. The callback may be async and runs on its own, so it never holds up the
   * connection. Borril never contacts users itself: the callback decides whether a
   * proactive reply becomes a notification. Events other than `"turn_started"` are
   * stored, so those from while the host was away or from recovery after a restart
   * arrive once the agent starts, and a reconnect delivers each of them once.
   *
   * @param callback Function taking a `ProactiveEvent`.
   * @returns The callback, unchanged.
   *
   * @example
   * ```ts
   * const agent = new Agent({
   *   model: "anthropic/claude-sonnet-5-5",
   *   time: new TimeSettings({
   *     timezone: "Europe/Berlin",
   *     proactive: new Proactive({
   *       every: "2h",
   *       instructions: "Remind the user of deadlines due today.",
   *       activeHours: ["08:00", "21:00"],
   *     }),
   *   }),
   * });
   *
   * agent.onProactive(async (event) => {
   *   if (event.kind === "turn_finished" && event.text) await pushToUser(event.key, event.text);
   * });
   * ```
   */
  onProactive<Callback extends ProactiveCallback>(callback: Callback): Callback {
    this._proactiveCallbacks.push(callback);
    for (const templateId of this._callbackTemplates) this.client.onProactive(templateId, callback);
    return callback;
  }

  /**
   * Calls `callback` with the reply of every turn the host did not start.
   *
   * Those are turns started by a schedule, including reminders the agent set with
   * `schedule_wakeup`, and turns started by proactive checks. The callback receives a
   * `Reply` when such a turn ends or stops on a suspension; turns the host started
   * through `run`, `stream` or `print` never reach it. Replies come from the daemon's
   * store, starting when the daemon started, so none is lost while the host is busy or
   * reconnecting, and each arrives once. Borril never contacts users itself: the
   * callback decides how a reply reaches them. It may be async and runs on its own.
   *
   * @param callback Function taking a `Reply`.
   * @returns The callback, unchanged.
   *
   * @example
   * ```ts
   * const agent = new Agent({
   *   name: "assistant",
   *   model: "anthropic/claude-sonnet-5-5",
   *   time: new TimeSettings({ scheduling: true }),
   * });
   *
   * agent.onReply(async (reply) => {
   *   if (reply.text) await pushToUser(reply.key, reply.text);
   * });
   * ```
   */
  onReply<Callback extends ReplyCallback>(callback: Callback): Callback {
    this._replyCallbacks.push(callback);
    for (const templateId of this._callbackTemplates) this.client.onReply(templateId, callback);
    return callback;
  }

  /**
   * Returns the durable conversation with the given key.
   *
   * @param key Session key, such as a user id. The same key always names the same
   *   conversation. Defaults to `"default"`.
   * @param options.timezone IANA time zone such as `Europe/Berlin` for this session's
   *   message stamps. It is sent to the daemon before the session's next message or
   *   schedule, and overrides the agent's `TimeSettings.timezone`.
   * @returns The session.
   */
  session(key = "default", options: { timezone?: string | null } = {}): Session<Output> {
    checkAgentOptions("session", options);
    return new Session(this, key, { timezone: options.timezone });
  }

  /**
   * Deletes everything the daemon stores under a session key, in every agent.
   *
   * Use it when a user asks for their data to be erased. It deletes the session with
   * this key in each agent of the daemon, not only this one, with their subagents, as
   * `Session.delete` does.
   *
   * @param key Session key, such as a user id.
   * @returns One deletion report for each session that had data stored.
   * @throws {BorrilRpcError} A deletion failed. Retrying is safe.
   */
  async deleteUser(key: string): Promise<DeletionReport[]> {
    return this.client.instanceDeleteKey(key);
  }

  /**
   * Deletes everything stored for this agent, for every user.
   *
   * This is destructive and cannot be undone. It deletes every session of this agent,
   * whatever its key, with their subagents, history, queued messages, approvals,
   * schedules, vault memories, artifacts, traces and plugin data, as `Session.delete`
   * does for one session. Other agents' sessions are kept. The agent's definition is
   * your code and is not touched: the agent stays registered and usable, and a later
   * message starts a new, empty conversation.
   *
   * @returns The agent's name and one deletion report for each session that had data
   *   stored, ordered by instance id.
   * @throws {BorrilRpcError} A deletion failed. Retrying is safe.
   */
  async delete(): Promise<AgentDeletion> {
    return this.client.deleteAgent(this.templateId);
  }

  /**
   * Returns what a user spent in the last 24 hours and their daily cap.
   *
   * The spend counts every agent of the daemon and their subagents, including scheduled
   * and proactive turns.
   *
   * @param key Session key, such as a user id.
   * @returns The spend, the cap that applies and when it resets.
   * @throws {BorrilRpcError} The daemon could not read the spend.
   */
  async dailySpend(key: string): Promise<DailySpend> {
    return this.client.userDailySpend(key);
  }

  /**
   * Overrides a user's daily spend cap, such as for a paid tier.
   *
   * When a user reaches the cap, new turns throw `BorrilDailyLimitError` until enough of
   * the last 24 hours' spend leaves the window. A turn already running finishes.
   *
   * @param key Session key, such as a user id.
   * @param capUsd The cap in dollars, `UNLIMITED` to lift it, or `null` to remove the
   *   override so the daemon's limit applies again.
   * @returns The user's spend under the new cap.
   * @throws {BorrilRpcError} The key was empty or the cap could not be stored.
   */
  async setDailySpendCap(key: string, capUsd: MoneyLimit): Promise<DailySpend> {
    return this.client.userSetDailySpendCap(key, capUsd);
  }

  /**
   * Returns a stream that starts a turn in the selected session on iteration.
   *
   * See `Session.stream`. The agent must have been started.
   *
   * @param message Text, or a payload for a custom input port.
   * @param options The `session` key and the options of `Session.stream`.
   * @returns The stream of the turn's events.
   */
  stream(message: unknown, options: StreamOptions & SessionChoice = {}): TurnStream {
    checkAgentOptions("stream", options);
    const { session, ...turn } = options;
    return this.session(session).stream(message, turn);
  }

  /**
   * Runs one turn in a session and returns its final reply.
   *
   * See `Session.run`. The agent must have been started; `ask` starts it for you.
   *
   * @param message Text, or a payload for a custom input port.
   * @param options The `session` key and the options of `Session.run`.
   * @returns The final reply.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting for a person; inspect
   *   `error.suspended` and answer or resume it.
   */
  async run(
    message: unknown,
    options: RunOptions & SessionChoice = {},
  ): Promise<AgentReply<Output>> {
    checkAgentOptions("run", options);
    const { session, ...turn } = options;
    return this.session(session).run(message, turn);
  }

  /**
   * Runs one turn in a session, printing its text and details to the terminal.
   *
   * @param message Text, or a payload for a custom input port.
   * @param options The `session` key and the options of `Session.print`.
   * @returns The final reply.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting for a person.
   */
  async print(
    message: unknown,
    options: PrintOptions & SessionChoice = {},
  ): Promise<AgentReply<Output>> {
    checkAgentOptions("print", options);
    const { session, ...turn } = options;
    return this.session(session).print(message, turn);
  }

  /**
   * Sends one message and returns the reply text, starting the agent if needed.
   *
   * This is the short form for scripts. An agent started this way stays started, so
   * later calls continue the conversation, and it does not keep the process alive: a
   * script that is done exits, and the private daemon with it. Call `close()` to end it
   * sooner, or `start()` first to keep the process running.
   *
   * @param message Text, or a JSON payload object for a custom input port.
   * @param options The `session` key, whether to `stream` the reply to the terminal,
   *   attachments and cancellation.
   * @returns The reply text.
   * @throws {BorrilTurnError} The turn failed.
   * @throws {BorrilSuspendedError} The turn is waiting for a person.
   *
   * @example
   * ```ts
   * const agent = new Agent({ model: "anthropic/claude-sonnet-5-5" });
   * console.log(await agent.ask("Paris or Tokyo for a picnic?"));
   * await agent.ask("What should I wear there?", { stream: true });
   * ```
   */
  async ask(message: unknown, options: AskOptions = {}): Promise<string> {
    checkAgentOptions("ask", options);
    const { stream, ...turn } = options;
    await this._startForAsk();
    const reply = stream ? await this.print(message, turn) : await this.run(message, turn);
    return reply.text;
  }

  /**
   * Chats with the agent in the terminal until the user exits.
   *
   * When stdin and stdout are terminals, the agent has not started, and the native
   * `borril` binary is installed, the chat runs in that binary: it shows a `/` command
   * menu, a status line and live streaming, and runs the runtime itself while this
   * process serves the agent's tools. Otherwise a plain line chat runs here. The agent
   * is started if needed, and closed again if this call started it.
   *
   * @param options The session key and what to show.
   */
  async repl(options: AgentReplOptions = {}): Promise<void> {
    checkAgentOptions("repl", options);
    const session = options.session ?? null;
    const reasoning = options.reasoning ?? true;
    const tools = options.tools ?? true;
    const usage = options.usage ?? true;
    const { canAttach, runAttached } = await import("./clihost.ts");
    const cli = canAttach(this);
    if (cli !== null) {
      await runAttached(this, cli, { session, reasoning, tools, label: this.templateId });
      return;
    }
    const { Repl } = await import("./repl.ts");
    const ownsStart = !this._started;
    if (ownsStart) await this.start();
    try {
      await new Repl(this, { session, reasoning, tools, usage }).run();
    } finally {
      if (ownsStart) await this.close();
    }
  }
}
