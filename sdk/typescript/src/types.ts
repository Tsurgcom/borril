import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { basename } from "node:path";
import { fileURLToPath } from "node:url";
import { inspect } from "node:util";
import { Confirmation, Dialog, type DialogAnswer } from "./dialogs.ts";
import type { Suspended, TurnFailed } from "./events.ts";
import {
  type Limit,
  limitToWire,
  type MoneyLimit,
  UNLIMITED,
  usdToWire,
  wrapUpToWire,
} from "./limits.ts";
import { type ConstructorOptions, type OptionNames, refuseUnknownOptions } from "./options.ts";
import { type PromptChoice, promptToWire } from "./prompts.ts";
import { brand, hasBrand, jsonSchemaOf, shown } from "./schema.ts";
import type { TimeSettings } from "./timekeeping.ts";
import {
  BorrilError,
  BorrilNotFoundError,
  BorrilValueError,
  CONFIRMATION_REQUIRED_CODE,
  DAILY_SPEND_LIMIT_CODE,
  isObject,
} from "./wire.ts";

export { PLAN_APPROVAL_KIND } from "./dialogs.ts";
export { ToolResult } from "./events.ts";
export { Skill } from "./skills.ts";

type Wire = Record<string, unknown>;

/**
 * The options object a class is built from: `Required` fields must be given, and each `Optional`
 * one may be left out or `null`.
 */
export type Init<T, Required extends keyof T, Optional extends keyof T = never> = Pick<
  T,
  Required
> & {
  [K in keyof Pick<T, Optional>]?: T[K] | null;
};

const PART_NAMES: OptionNames<ConstructorOptions<typeof ContentPart>> = {
  type: true,
  text: true,
  mediaType: true,
  dataOrUrl: true,
  filename: true,
};
const MEDIA_NAMES: OptionNames<MediaOptions> = { mediaType: true };
const DOCUMENT_NAMES: OptionNames<DocumentOptions> = { mediaType: true, filename: true };
const MODEL_NAMES: OptionNames<ConstructorOptions<typeof ModelRef>> = {
  provider: true,
  model: true,
  reasoningEffort: true,
};
const POLICY_NAMES: OptionNames<ConstructorOptions<typeof ModelPolicy>> = {
  primary: true,
  utility: true,
  fallback: true,
};
const PRICING_NAMES: OptionNames<ConstructorOptions<typeof ModelPricing>> = {
  inputPerMtokUsd: true,
  cachedReadPerMtokUsd: true,
  cacheWritePerMtokUsd: true,
  outputPerMtokUsd: true,
  reasoningPerMtokUsd: true,
  cacheWrite1hPerMtokUsd: true,
  longPrompt: true,
};
const LONG_PROMPT_NAMES: OptionNames<ConstructorOptions<typeof LongPromptPricing>> = {
  aboveInputTokens: true,
  inputPerMtokUsd: true,
  outputPerMtokUsd: true,
  cachedReadPerMtokUsd: true,
  cacheWritePerMtokUsd: true,
  cacheWrite1hPerMtokUsd: true,
};
const PROVIDER_NAMES: OptionNames<ConstructorOptions<typeof ProviderSpec>> = {
  id: true,
  kind: true,
  baseUrl: true,
  apiKey: true,
  apiKeyEnv: true,
  maxTokens: true,
  extraHeaders: true,
  extraBody: true,
  pricing: true,
  replies: true,
};
const PORT_NAMES: OptionNames<ConstructorOptions<typeof Port>> = {
  id: true,
  streamMode: true,
  outputSchema: true,
  hasVerifierGate: true,
  maxGateRetries: true,
  reasoningEffort: true,
};
const BUDGET_NAMES: OptionNames<ConstructorOptions<typeof BudgetPolicy>> = {
  maxStepsPerTurn: true,
  maxTurnSpendUsd: true,
  maxTurnModelCalls: true,
  wrapUpWarningAt: true,
  wrapUpAllowanceUsd: true,
  wrapUpSteps: true,
  wrapUpNoticeAmounts: true,
  maxModelRetries: true,
  maxContextTokens: true,
  compactAtTokens: true,
  idleEvictMs: true,
  compactReserveTokens: true,
  compactKeepRecentTokens: true,
  compactionEnabled: true,
  compactAheadPercent: true,
  idleCompactionMinTokens: true,
};
const SLOT_NAMES: OptionNames<ConstructorOptions<typeof CoreProfileSlot>> = {
  name: true,
  maxEntries: true,
  maxEntryChars: true,
};
const PROFILE_NAMES: OptionNames<ConstructorOptions<typeof CoreProfileSchema>> = {
  maxTotalChars: true,
  slots: true,
};
const NOTEBOOK_NAMES: OptionNames<ConstructorOptions<typeof NotebookConfig>> = {
  maxFileBytes: true,
  maxTotalBytes: true,
  maxFiles: true,
  maxPinnedBytes: true,
  routeUploadsOverBytes: true,
  expandMacros: true,
  sendFile: true,
};
const TEMPLATE_NAMES: OptionNames<ConstructorOptions<typeof Template>> = {
  id: true,
  persona: true,
  modelPolicy: true,
  ports: true,
  version: true,
  pinnedSkills: true,
  availableSkills: true,
  allowedTools: true,
  allowedMounts: true,
  allowedSubagents: true,
  maxSubagentDepth: true,
  manageSubagents: true,
  coreProfileSchema: true,
  budgetPolicy: true,
  gateTimeoutMs: true,
  autoRecallVault: true,
  autoRecallLimit: true,
  backgroundReview: true,
  time: true,
  plugins: true,
  purpose: true,
  basePrompt: true,
  projectInstructions: true,
  environment: true,
  surface: true,
  notebook: true,
};
const SUSPEND_NAMES: OptionNames<SuspendOptions & ConstructorOptions<typeof SuspendResult>> = {
  kind: true,
  prompt: true,
  payload: true,
  interactionId: true,
  onSteer: true,
};
const GATE_NAMES: OptionNames<ConstructorOptions<typeof GateResult>> = {
  passed: true,
  normalizedOutput: true,
  diagnostics: true,
  retryable: true,
};
const GATE_FAIL_NAMES: OptionNames<Parameters<typeof GateResult.fail>[1] & object> = {
  retryable: true,
};
const DECISION_NAMES: OptionNames<ConstructorOptions<typeof ResumeDecision>> = {
  kind: true,
  editedArgs: true,
  source: true,
  reason: true,
  mode: true,
  answers: true,
  forSession: true,
};
const REJECT_NAMES: OptionNames<Parameters<typeof ResumeDecision.reject>[1] & object> = {
  source: true,
};

function int(value: unknown): number {
  if (!value) return 0;
  const number = Math.trunc(Number(value));
  if (Number.isNaN(number)) {
    throw new BorrilValueError(`expected a number from the daemon, got ${inspect(value)}`);
  }
  return number;
}

function optionalInt(value: unknown): number | null {
  return value === undefined || value === null ? null : int(value);
}

function text(value: unknown): string {
  return value ? String(value) : "";
}

function optionalText(value: unknown): string | null {
  return value === undefined || value === null ? null : String(value);
}

function amount(value: unknown): number {
  return typeof value === "number" ? value : 0;
}

function field(raw: Wire, key: string): unknown {
  const value = raw[key];
  if (value === undefined) throw new BorrilValueError(`the daemon's reply has no '${key}'`);
  return value;
}

/** @internal */
export function member<T extends string>(
  members: Record<string, T>,
  name: string,
  value: unknown,
): T {
  const found = Object.values(members).find((candidate) => candidate === value);
  if (found === undefined) {
    const choices = Object.values(members).join(", ");
    throw new BorrilValueError(`'${String(value)}' is not a valid ${name}; use one of ${choices}`);
  }
  return found;
}

function list(value: unknown): unknown[] {
  return Array.isArray(value) ? [...value] : [];
}

function record(value: unknown): Wire {
  return isObject(value) ? { ...value } : {};
}

/** A concurrency value that runs calls with the same key one at a time. */
export interface ResourceKeyed {
  /** The resource the calls lock. */
  readonly resource_keyed: string;
}

/** How a tool call may run alongside other calls at the same time. */
export const Concurrency = {
  /** May run alongside other read-only calls. This is the default for tools. */
  READ_ONLY_PARALLEL: "read_only_parallel",
  /** Runs alone, with no other call running concurrently. */
  EXCLUSIVE: "exclusive",
  /**
   * Returns a concurrency value that serialises calls sharing `key`.
   *
   * Calls with the same key run one at a time; calls with different keys may run alongside each
   * other.
   *
   * @param key The resource name to lock, such as a file path or user id.
   * @returns A value to pass as a tool's `concurrency`.
   */
  resourceKeyed(key: string): ResourceKeyed {
    return { resource_keyed: key };
  },
} as const;
/** How a tool call may run alongside other calls at the same time. */
export type Concurrency = "read_only_parallel" | "exclusive" | ResourceKeyed;

/** How the model should treat the results of a tool's calls. */
export const Trust = {
  /** Results are ordinary tool output from the application. */
  TRUSTED: "trusted",
  /**
   * Results carry outside content, such as web pages or subagent replies. The model sees them
   * marked as untrusted data and the permission judge never sees them; reading them never changes
   * a later permission decision.
   */
  UNTRUSTED_EXTERNAL: "untrusted_external",
} as const;
/** How the model should treat the results of a tool's calls. */
export type Trust = (typeof Trust)[keyof typeof Trust];

/**
 * When a tool's calls need someone's approval before they run.
 *
 * Calls that need approval are decided by the session's `PermissionMode`. A tool that writes
 * memory must be declared mutating with an `EXCLUSIVE` or `resourceKeyed` concurrency and use
 * `ASK_IF_MUTATING` or `ASK`, so its writes are reviewed too; the daemon refuses a memory write
 * from a call that was not reviewed or allowed.
 */
export const Permission = {
  /**
   * Runs without approval in every mode but plan, where a mutating call is still refused. Checks
   * that always ask, such as sending a recorded secret off the machine, still ask a person.
   */
  ALLOW: "allow",
  /** Needs approval when the tool is not read-only. The default. */
  ASK_IF_MUTATING: "ask_if_mutating",
  /**
   * Needs approval for every call except in `PermissionMode.ALLOW_ALL`. In auto mode a person
   * answers, never the judge.
   */
  ASK: "ask",
} as const;
/** When a tool's calls need someone's approval before they run. */
export type Permission = (typeof Permission)[keyof typeof Permission];

/**
 * What Borril does with a call to a tool whose result was never stored when the turn's process
 * stopped, for example in a crash.
 */
export const Recovery = {
  /** The turn ends needing recovery so a person checks the outcome. The default. */
  MANUAL: "manual",
  /**
   * The call runs again with the same `callId`, so declare it only for a tool that is safe to
   * repeat or that dedupes on `callId`.
   */
  RERUN: "rerun",
  /**
   * The model gets an error result saying the call was interrupted and may have taken effect, and
   * the turn continues.
   */
  REPORT: "report",
} as const;
/** What Borril does with a call that was interrupted before its result was stored. */
export type Recovery = (typeof Recovery)[keyof typeof Recovery];

/** Name of the built-in tool the model presents its plan with in plan mode. */
export const PROPOSE_PLAN_TOOL = "propose_plan";

/** Who approves a session's calls that need approval. Only the host sets it. */
export const PermissionMode = {
  /** A person approves each call that needs approval. */
  ASK: "ask",
  /**
   * A judge model approves or denies each call that needs approval and asks a person when unsure.
   * Without a judge model it behaves as `ASK`.
   */
  AUTO: "auto",
  /**
   * Runs calls without a person or the judge. Checks that always ask, such as sending a recorded
   * secret off the machine, still ask a person.
   */
  ALLOW_ALL: "allow_all",
  /**
   * The agent reads, searches and proposes without changing anything. Calls that would change
   * files or other state are refused unless the tool declares that it keeps plan mode's promise
   * itself, and the model can only propose its plan for a person to approve.
   */
  PLAN: "plan",
} as const;
/** Who approves a session's calls that need approval. Only the host sets it. */
export type PermissionMode = (typeof PermissionMode)[keyof typeof PermissionMode];

/** @internal */
export function permissionMode(value: unknown): PermissionMode {
  return member<PermissionMode>(PermissionMode, "PermissionMode", value);
}

/** Where a permission rule applies. */
export const RuleScope = {
  /** One session, until the daemon stops or the session is deleted. */
  CONVERSATION: "conversation",
  /**
   * Every session in the daemon, after the session's own rules. The config file's `[permissions]`
   * table starts it. Held in memory, never stored.
   */
  DEVELOPER: "developer",
} as const;
/** Where a permission rule applies. */
export type RuleScope = (typeof RuleScope)[keyof typeof RuleScope];

/** A permission rule in effect, with the scope it comes from. */
export class ScopedRule {
  /** Where the rule applies. */
  readonly scope: RuleScope;
  /** The rule in canonical form, such as `bash(git status*)=allow`. */
  readonly rule: string;

  /**
   * Creates a scoped rule.
   *
   * @param options The rule and its scope.
   */
  constructor(options: Init<ScopedRule, "scope" | "rule">) {
    this.scope = options.scope;
    this.rule = options.rule;
  }
}

/** How a port streams reply text to the host. */
export const StreamMode = {
  /** Streams text deltas live as the model writes them. */
  LIVE_TEXT: "LiveText",
  /** Holds the draft reply until the port's verifier gate passes, then commits it as one piece. */
  BUFFERED_GATED: "BufferedGated",
  /**
   * Streams live and emits a stream reset when the verifier gate rejects a draft and starts a
   * retry.
   */
  LIVE_WITH_ROLLBACK: "LiveWithRollback",
} as const;
/** How a port streams reply text to the host. */
export type StreamMode = (typeof StreamMode)[keyof typeof StreamMode];

/** How full a session's context is. */
export interface ContextUsage {
  /** Estimated input tokens of the next model call. */
  readonly tokens: number;
  /** Size at which a turn compacts before calling the model. */
  readonly compactionThreshold: number;
  /** The model's context window. */
  readonly contextWindow: number;
}

/** @internal */
export function contextUsageFromWire(raw: unknown): ContextUsage | null {
  if (!isObject(raw)) return null;
  return {
    tokens: int(raw.tokens),
    compactionThreshold: int(raw.compaction_threshold),
    contextWindow: int(raw.context_window),
  };
}

/** Token use and cost of model calls. A field the daemon did not report is absent. */
export interface UsageSummary {
  /** Number of model calls. */
  readonly totalCalls?: number;
  /** Input tokens, cached ones included. */
  readonly tokensIn?: number;
  /** Input tokens read from the prompt cache. */
  readonly tokensCached?: number;
  /** Input tokens written to the prompt cache. */
  readonly tokensCacheWrite?: number;
  /** Output tokens. */
  readonly tokensOut?: number;
  /** Reasoning tokens. */
  readonly tokensReasoning?: number;
  /** `tokensCached / tokensIn`. */
  readonly cacheHitRate?: number;
  /** Mean time a model call took, in milliseconds. */
  readonly avgLatencyMs?: number;
  /** Cost in millionths of a US dollar. */
  readonly costMicrodollars?: number;
  /** Cost in US dollars. */
  readonly totalCostUsd?: number;
  /** The same metrics per key, when the request grouped them. */
  readonly groups?: readonly UsageGroup[];
}

/** The usage of one group, when a usage request asked for groups. */
export interface UsageGroup extends Omit<UsageSummary, "groups"> {
  /** What the group's calls share, such as a model name. */
  readonly key: string;
}

const USAGE_FIELDS = [
  ["totalCalls", "total_calls"],
  ["tokensIn", "tokens_in"],
  ["tokensCached", "tokens_cached"],
  ["tokensCacheWrite", "tokens_cache_write"],
  ["tokensOut", "tokens_out"],
  ["tokensReasoning", "tokens_reasoning"],
  ["cacheHitRate", "cache_hit_rate"],
  ["avgLatencyMs", "avg_latency_ms"],
  ["costMicrodollars", "cost_microdollars"],
  ["totalCostUsd", "total_cost_usd"],
] as const;

function usageMetrics(raw: Wire): Omit<UsageSummary, "groups"> {
  const out: { -readonly [K in (typeof USAGE_FIELDS)[number][0]]?: number } = {};
  for (const [name, key] of USAGE_FIELDS) {
    const value = raw[key];
    if (typeof value === "number") out[name] = value;
  }
  return out;
}

/** @internal */
export function usageSummaryFromWire(raw: unknown): UsageSummary | null {
  if (!isObject(raw)) return null;
  const metrics = usageMetrics(raw);
  if (!Array.isArray(raw.groups)) return metrics;
  return {
    ...metrics,
    groups: raw.groups
      .filter(isObject)
      .map((group) => ({ key: text(group.key), ...usageMetrics(group) })),
  };
}

/** Where a running turn stands against its spending limit, counted across its subagents. */
export interface TurnSpend {
  /** Settled spend so far, in millionths of a US dollar. */
  readonly spentMicrodollars: number;
  /** Spend held for model calls still running. */
  readonly reservedMicrodollars: number;
  /** The turn's spending limit, or `null` when it has none. */
  readonly capMicrodollars: number | null;
  /** Extra spend the root agent may use to wrap up once the limit is reached. */
  readonly allowanceMicrodollars: number;
  /** The limit plus the allowance, which no call may pass, or `null` without a limit. */
  readonly ceilingMicrodollars: number | null;
  /** Whether the turn reached its limit and is wrapping up. */
  readonly wrappingUp: boolean;
}

/** A turn that is running now. */
export interface ActiveTurn {
  /** The turn's id. */
  readonly turnId: string;
  /** The port the turn runs on. */
  readonly portId: string;
  /** What the turn is doing, such as waiting for the model or running a tool. */
  readonly phase: string;
  /** Model steps taken so far. */
  readonly stepIndex: number;
  /** Retries after transient model errors so far. */
  readonly modelRetries: number;
  /** Retries after verifier gate failures so far. */
  readonly gateRetries: number;
  /** When the turn started, in epoch milliseconds. */
  readonly startedAtMs: number;
  /** Where the turn stands against its spending limit, or `null` when the daemon did not say. */
  readonly spend: TurnSpend | null;
  /** The tool call running now, or `null`. */
  readonly tool: { readonly callId: string; readonly name: string } | null;
  /** What the model has written so far in the turn's latest step. */
  readonly text: string;
  /** The live event sequence `text` covers. */
  readonly textStreamSeq: number;
  /** The turn as the daemon sent it. */
  readonly raw: Readonly<Record<string, unknown>>;
}

/** @internal */
export function activeTurnFromWire(raw: unknown): ActiveTurn | null {
  if (!isObject(raw)) return null;
  const { spend, tool } = raw;
  return {
    turnId: text(raw.turn_id),
    portId: text(raw.port_id),
    phase: text(raw.phase),
    stepIndex: int(raw.step_index),
    modelRetries: int(raw.model_retries),
    gateRetries: int(raw.gate_retries),
    startedAtMs: int(raw.started_at_ms),
    spend: isObject(spend)
      ? {
          spentMicrodollars: int(spend.spent_microdollars),
          reservedMicrodollars: int(spend.reserved_microdollars),
          capMicrodollars: optionalInt(spend.cap_microdollars),
          allowanceMicrodollars: int(spend.allowance_microdollars),
          ceilingMicrodollars: optionalInt(spend.ceiling_microdollars),
          wrappingUp: Boolean(spend.wrapping_up),
        }
      : null,
    tool: isObject(tool) ? { callId: text(tool.call_id), name: text(tool.name) } : null,
    text: text(raw.text),
    textStreamSeq: int(raw.text_stream_seq),
    raw: { ...raw },
  };
}

/** An interaction a session is suspended on. */
export interface PendingInteraction {
  /** The id to answer or resume with. */
  readonly interactionId: string;
  /** What kind of interaction it is, such as `"ask_user"` or `"tool_approval"`. */
  readonly kind: string;
  /** Human-readable prompt. */
  readonly prompt: string;
  /** Structured payload, as the daemon sent it. */
  readonly payload: unknown;
  /** Whether a steering message keeps or cancels the suspension, or `null` when not reported. */
  readonly onSteer: OnSteerPolicy | null;
}

/** @internal */
export function pendingInteractionFromWire(raw: unknown): PendingInteraction | null {
  if (!isObject(raw)) return null;
  const policy = raw.on_steer;
  return {
    interactionId: text(raw.interaction_id),
    kind: text(raw.kind),
    prompt: text(raw.prompt),
    payload: raw.payload ?? null,
    onSteer: policy === "Keep" || policy === "Cancel" ? policy : null,
  };
}

/** One stored session's state, as `inspect` and `listInstances` report it. */
export class InstanceState {
  /** The session, as `templateId:key`. */
  readonly instanceId: string;
  /** The agent it runs. */
  readonly templateId: string;
  /** `"active"`, `"suspended"` and so on. */
  readonly lifecycle: string;
  /** Whether the session is loaded. */
  readonly resident: boolean;
  /** The history position its latest summary covers. */
  readonly checkpointSeq: number;
  /** The newest durable event position, `0` when none. */
  readonly latestEventSeq: number;
  /**
   * The running turn, with its `phase`, or `null`. Its `spend` says where the turn stands against
   * its spending limit, across its subagents.
   */
  readonly activeTurn: ActiveTurn | null;
  /** The interaction the session waits on, or `null`. */
  readonly suspendedInteraction: PendingInteraction | null;
  /** Usage of every model call so far. */
  readonly usageSummary: UsageSummary | null;
  /** Usage since the conversation was last cleared. */
  readonly chatUsage: UsageSummary | null;
  /** Usage of the latest turn that called a model. */
  readonly lastTurnUsage: UsageSummary | null;
  /** The turn `lastTurnUsage` belongs to. */
  readonly lastTurnId: string | null;
  /** Context size, or `null` while the session is not loaded. */
  readonly context: ContextUsage | null;
  /** When an idle compaction is due, in epoch milliseconds, if armed. */
  readonly idleCompactionDueAtMs: number | null;
  /** When the last model request started, in epoch milliseconds. */
  readonly lastModelCallAtMs: number | null;
  /**
   * When the prompt cache of that request expires, in epoch milliseconds, or `null` when the
   * session now uses another model than that request did.
   */
  readonly promptCacheExpiresAtMs: number | null;
  /** Every field the daemon sent, untouched, including ones not named here. */
  readonly raw: Readonly<Record<string, unknown>>;

  /**
   * Creates a state from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The state's fields.
   */
  constructor(
    options: Init<
      InstanceState,
      | "instanceId"
      | "templateId"
      | "lifecycle"
      | "resident"
      | "checkpointSeq"
      | "latestEventSeq"
      | "activeTurn"
      | "suspendedInteraction"
      | "usageSummary"
      | "chatUsage"
      | "lastTurnUsage"
      | "lastTurnId"
      | "context"
      | "idleCompactionDueAtMs"
      | "lastModelCallAtMs"
      | "promptCacheExpiresAtMs",
      "raw"
    >,
  ) {
    this.instanceId = options.instanceId;
    this.templateId = options.templateId;
    this.lifecycle = options.lifecycle;
    this.resident = options.resident;
    this.checkpointSeq = options.checkpointSeq;
    this.latestEventSeq = options.latestEventSeq;
    this.activeTurn = options.activeTurn;
    this.suspendedInteraction = options.suspendedInteraction;
    this.usageSummary = options.usageSummary;
    this.chatUsage = options.chatUsage;
    this.lastTurnUsage = options.lastTurnUsage;
    this.lastTurnId = options.lastTurnId;
    this.context = options.context;
    this.idleCompactionDueAtMs = options.idleCompactionDueAtMs;
    this.lastModelCallAtMs = options.lastModelCallAtMs;
    this.promptCacheExpiresAtMs = options.promptCacheExpiresAtMs;
    this.raw = options.raw ?? {};
  }

  /**
   * Builds the state from the daemon's instance object.
   *
   * @param raw One instance object from `instance.inspect` or `instance.list`.
   * @returns The parsed state.
   */
  static fromWire(raw: Record<string, unknown>): InstanceState {
    return new InstanceState({
      instanceId: text(raw.instance_id),
      templateId: text(raw.template_id),
      lifecycle: text(raw.lifecycle),
      resident: Boolean(raw.resident),
      checkpointSeq: int(raw.checkpoint_seq),
      latestEventSeq: int(raw.latest_event_seq),
      activeTurn: activeTurnFromWire(raw.active_turn),
      suspendedInteraction: pendingInteractionFromWire(raw.suspended_interaction),
      usageSummary: usageSummaryFromWire(raw.usage_summary),
      chatUsage: usageSummaryFromWire(raw.chat_usage),
      lastTurnUsage: usageSummaryFromWire(raw.last_turn_usage),
      lastTurnId: optionalText(raw.last_turn_id),
      context: contextUsageFromWire(raw.context),
      idleCompactionDueAtMs: optionalInt(raw.idle_compaction_due_at_ms),
      lastModelCallAtMs: optionalInt(raw.last_model_call_at_ms),
      promptCacheExpiresAtMs: optionalInt(raw.prompt_cache_expires_at_ms),
      raw: { ...raw },
    });
  }
}

/**
 * Why a session's stored messages can't run.
 *
 * They stay stored, and run once the reason is gone.
 */
export class Blocked {
  /** `"agent_not_registered"`, `"tools_missing"`, `"gate_missing"` or `"load_failed"`. */
  readonly reason: string;
  /** The names of what is missing: the agent, tools or ports. */
  readonly missing: readonly string[];
  /** The reason in words. */
  readonly detail: string;

  /**
   * Creates a reason from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The reason's fields.
   */
  constructor(options: Init<Blocked, "reason" | "missing" | "detail">) {
    this.reason = options.reason;
    this.missing = options.missing;
    this.detail = options.detail;
  }

  /**
   * Builds the reason from the daemon's `blocked` object.
   *
   * @param raw The object.
   * @returns The parsed reason.
   */
  static fromWire(raw: Record<string, unknown>): Blocked {
    return new Blocked({
      reason: text(raw.reason),
      missing: Array.isArray(raw.missing) ? raw.missing.map(String) : [],
      detail: text(raw.detail),
    });
  }
}

/** A session's state as `inspect` reports it, read without loading it. */
export class InstanceInspection {
  /**
   * Whether the session has run. A session whose first message is still stored has
   * `pendingMessages` but isn't found.
   */
  readonly found: boolean;
  /** The session's state, or `null` when it has none. */
  readonly instance: InstanceState | null;
  /** Subagents of the session running now. */
  readonly activeSubagents: number;
  /** Messages stored and not finished, the one a running turn answers included. */
  readonly pendingMessages: number;
  /** Why the stored messages can't run, or `null` when nothing keeps them from running. */
  readonly blocked: Blocked | null;
  /** The daemon's reply as it was sent. */
  readonly raw: Readonly<Record<string, unknown>>;

  /**
   * Creates an inspection from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The inspection's fields.
   */
  constructor(
    options: Init<
      InstanceInspection,
      "found" | "instance" | "activeSubagents",
      "pendingMessages" | "blocked" | "raw"
    >,
  ) {
    this.found = options.found;
    this.instance = options.instance;
    this.activeSubagents = options.activeSubagents;
    this.pendingMessages = options.pendingMessages ?? 0;
    this.blocked = options.blocked ?? null;
    this.raw = options.raw ?? {};
  }

  /**
   * Builds the inspection from the daemon's `instance.inspect` reply.
   *
   * @param raw The reply.
   * @returns The parsed inspection.
   */
  static fromWire(raw: Record<string, unknown>): InstanceInspection {
    const instance = raw.instance;
    return new InstanceInspection({
      found: Boolean(raw.found),
      instance:
        isObject(instance) && Object.keys(instance).length > 0
          ? InstanceState.fromWire(instance)
          : null,
      activeSubagents: int(raw.active_subagents),
      pendingMessages: int(raw.pending_messages),
      blocked: isObject(raw.blocked) ? Blocked.fromWire(raw.blocked) : null,
      raw: { ...raw },
    });
  }
}

const TURN_ENDINGS: ReadonlySet<string> = new Set([
  "turn.completed",
  "turn.failed",
  "turn.gate_failed",
  "turn.suspended",
]);

/**
 * One stored event of a session, as `eventsSince` and `waitTurn` return it.
 *
 * It shares its `type` and fields with the matching event notification, so one parser reads both.
 */
export class EventRecord {
  /** The notification name, such as `"turn.completed"` or `"interaction.answered"`. */
  readonly type: string;
  /** The event's durable position; page after it. */
  readonly eventSeq: number;
  /** The turn it belongs to. */
  readonly turnId: string;
  /** Always `true` for a stored event. */
  readonly durable: boolean;
  /** When it was stored, in epoch milliseconds, if the daemon said. */
  readonly createdAtMs: number | null;
  /**
   * The notification's fields as the daemon sent them, less `instance_id`, `event_seq` and
   * `stream_seq`.
   */
  readonly data: Readonly<Record<string, unknown>>;

  /**
   * Creates a record from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The record's fields.
   */
  constructor(
    options: Init<EventRecord, "type" | "eventSeq" | "turnId" | "durable" | "createdAtMs" | "data">,
  ) {
    this.type = options.type;
    this.eventSeq = options.eventSeq;
    this.turnId = options.turnId;
    this.durable = options.durable;
    this.createdAtMs = options.createdAtMs;
    this.data = options.data;
  }

  /**
   * Builds the record from one entry of an `instance.events_since` reply.
   *
   * @param raw The record.
   * @returns The parsed record.
   */
  static fromWire(raw: Record<string, unknown>): EventRecord {
    return new EventRecord({
      type: text(raw.type),
      eventSeq: int(raw.event_seq),
      turnId: text(raw.turn_id),
      durable: raw.durable === undefined || raw.durable === true,
      createdAtMs: optionalInt(raw.created_at_ms),
      data: record(raw.data),
    });
  }

  /** Whether this event ends or suspends its turn. */
  get endsTurn(): boolean {
    return TURN_ENDINGS.has(this.type);
  }
}

/** A page of a session's stored events, as `eventsSince` returns it. */
export class EventPage {
  /** The events after the cursor, oldest first. */
  readonly events: readonly EventRecord[];
  /** The newest stored position, whatever cursor was asked for. */
  readonly latestSeq: number;
  /** The oldest position still stored, or `latestSeq + 1` when none is. */
  readonly oldestSeq: number;

  /**
   * Creates a page from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The page's fields.
   */
  constructor(options: Init<EventPage, "events" | "latestSeq" | "oldestSeq">) {
    this.events = options.events;
    this.latestSeq = options.latestSeq;
    this.oldestSeq = options.oldestSeq;
  }

  /**
   * Builds the page from an `instance.events_since` reply.
   *
   * @param raw The reply.
   * @returns The parsed page.
   */
  static fromWire(raw: Record<string, unknown>): EventPage {
    const latestSeq = int(raw.latest_seq);
    return new EventPage({
      events: list(raw.events).map((event) => EventRecord.fromWire(record(event))),
      latestSeq,
      oldestSeq: int(raw.oldest_seq) || latestSeq + 1,
    });
  }

  /** The cursor to read the next page after, or `null` for an empty page. */
  get nextCursor(): number | null {
    return this.events.at(-1)?.eventSeq ?? null;
  }
}

/**
 * One stored history entry, exactly as the daemon keeps it.
 *
 * It has its position in `seq`, what it is in `kind` and, for a message or result a request named
 * someone for, `principal`. Details a tool attached for user interfaces are in
 * `metadata.tool_details`.
 */
export type HistoryEntry = Record<string, unknown>;

/** A page of a session's stored history, as `instanceHistory` returns it. */
export class HistoryPage {
  /** History entries in order. */
  readonly entries: readonly HistoryEntry[];
  /** The position to read the next page after. */
  readonly latestSeq: number;

  /**
   * Creates a page from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The page's fields.
   */
  constructor(options: Init<HistoryPage, "entries" | "latestSeq">) {
    this.entries = options.entries;
    this.latestSeq = options.latestSeq;
  }

  /**
   * Builds the page from an `instance.history` reply.
   *
   * @param raw The reply.
   * @returns The parsed page.
   */
  static fromWire(raw: Record<string, unknown>): HistoryPage {
    return new HistoryPage({
      entries: list(raw.entries).filter(isObject),
      latestSeq: int(raw.latest_seq),
    });
  }
}

/** What answering a suspended interaction started. */
export class ResumeResult {
  /** The resumed turn. */
  readonly turnId: string;
  /** Whether this was a retry of the answer that already won, matched by its idempotency key. */
  readonly replayed: boolean;

  /**
   * Creates a result from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The result's fields.
   */
  constructor(options: Init<ResumeResult, "turnId" | "replayed">) {
    this.turnId = options.turnId;
    this.replayed = options.replayed;
  }

  /**
   * Builds the result from an `instance.resume` reply.
   *
   * @param raw The reply.
   * @returns The parsed result.
   */
  static fromWire(raw: Record<string, unknown>): ResumeResult {
    return new ResumeResult({ turnId: text(raw.turn_id), replayed: Boolean(raw.replayed) });
  }
}

/** What a cancel stopped. */
export class CancelResult {
  /** Whether a turn was cancelled. */
  readonly cancelled: boolean;
  /** The cancelled turn, or `null` when nothing was or the turn was suspended without an id. */
  readonly turnId: string | null;

  /**
   * Creates a result from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The result's fields.
   */
  constructor(options: Init<CancelResult, "cancelled" | "turnId">) {
    this.cancelled = options.cancelled;
    this.turnId = options.turnId;
  }

  /**
   * Builds the result from an `instance.cancel` reply.
   *
   * @param raw The reply.
   * @returns The parsed result.
   */
  static fromWire(raw: Record<string, unknown>): CancelResult {
    return new CancelResult({
      cancelled: Boolean(raw.cancelled),
      turnId: optionalText(raw.turn_id),
    });
  }
}

/** One event `watch` yields: the runtime's rich event for terminals. */
export class WatchEvent {
  /** The event type, such as `"message_delta"`, `"user_message"` or `"interaction_answered"`. */
  readonly type: string;
  /** The turn it belongs to, or `null` for an event of no turn. */
  readonly turnId: string | null;
  /** Every field of the event as the daemon sent it, `type` included. */
  readonly data: Readonly<Record<string, unknown>>;

  /**
   * Creates an event from its fields; `fromWire` builds one from a notification.
   *
   * @param options The event's fields.
   */
  constructor(options: Init<WatchEvent, "type" | "turnId" | "data">) {
    this.type = options.type;
    this.turnId = options.turnId;
    this.data = options.data;
  }

  /**
   * Builds the event from the `event` of an `agent.event` notification.
   *
   * @param raw The event object.
   * @returns The parsed event.
   */
  static fromWire(raw: Record<string, unknown>): WatchEvent {
    return new WatchEvent({
      type: text(raw.type),
      turnId: optionalText(raw.turn_id),
      data: { ...raw },
    });
  }
}

/** How a requested compaction ended. A field the daemon did not report is absent. */
export interface CompactionReport {
  /** `"compacted"`, `"nothing_to_compact"` or `"failed"`. */
  readonly status?: string;
  /** Whether it waited for a summary that was already running. */
  readonly joined?: boolean;
  /**
   * The history position the last summary covers. It stays the same when replacing old tool
   * results was enough.
   */
  readonly checkpointSeq?: number;
  /** Why it failed. */
  readonly detail?: string;
}

/** @internal */
export function compactionReportFromWire(raw: Record<string, unknown>): CompactionReport {
  return {
    ...(raw.status === undefined ? {} : { status: String(raw.status) }),
    ...(raw.joined === undefined ? {} : { joined: Boolean(raw.joined) }),
    ...(raw.checkpoint_seq === undefined ? {} : { checkpointSeq: int(raw.checkpoint_seq) }),
    ...(raw.detail === undefined || raw.detail === null ? {} : { detail: String(raw.detail) }),
  };
}

/** What happens to a suspended turn when a new steering message arrives. */
export const OnSteerPolicy = {
  /** Cancels the suspended turn when a steering message arrives. */
  CANCEL: "Cancel",
  /** Keeps the turn suspended and leaves the interaction waiting. */
  KEEP: "Keep",
} as const;
/** What happens to a suspended turn when a new steering message arrives. */
export type OnSteerPolicy = (typeof OnSteerPolicy)[keyof typeof OnSteerPolicy];

/**
 * The daemon connection dropped and could not be restored.
 *
 * Thrown by a request when `autoReconnect` is off, or when it is on and every reconnect attempt
 * failed within `reconnectTimeoutMs` or the request's own timeout ended first; the request was then
 * not sent. A request that was already sent when the connection dropped also throws it; whether the
 * daemon applied that request is unknown.
 *
 * A private daemon that stops is not started again: every request throws this until `Agent.start`
 * is called once more.
 */
export class BorrilConnectionLost extends BorrilError {
  override name = "BorrilConnectionLost";
}

/**
 * The connected daemon speaks a protocol too old for a feature.
 *
 * Thrown before anything is sent, so nothing was done. Upgrade `borrild` or leave the feature out.
 */
export class BorrilProtocolError extends BorrilError {
  override name = "BorrilProtocolError";
  /** What needs the newer protocol, such as `"utilityModel"`. */
  readonly feature: string;
  /** The protocol version the feature needs. */
  readonly required: string;
  /** The version this connection negotiated. */
  readonly negotiated: string;

  /**
   * Creates the error.
   *
   * @param feature What needs the newer protocol.
   * @param required The protocol version the feature needs.
   * @param negotiated The version this connection negotiated.
   */
  constructor(feature: string, required: string, negotiated: string) {
    super(
      `${feature} needs borrild protocol ${required}; this connection negotiated ${negotiated}`,
    );
    this.feature = feature;
    this.required = required;
    this.negotiated = negotiated;
  }
}

/** An error reply from the daemon. */
export class BorrilRpcError extends BorrilError {
  override name = "BorrilRpcError";
  /** JSON-RPC error code. */
  readonly code: number;
  /** Structured error data as the daemon sent it, or `null`. */
  readonly data: unknown;

  /**
   * Creates the error for a daemon reply; `rpcError` picks the subclass.
   *
   * `message` holds the daemon's own words; `toString()` adds the code.
   *
   * @param code JSON-RPC error code.
   * @param message Human-readable error message from the daemon.
   * @param data The reply's structured `data`, or `null`.
   */
  constructor(code: number, message: string, data: unknown = null) {
    super(message);
    this.code = code;
    this.data = data;
  }

  /** Returns the message with its error code. */
  override toString(): string {
    return `Borril RPC error ${this.code}: ${this.message}`;
  }
}

/**
 * A user reached their daily spend cap, so the daemon refused a new turn.
 *
 * The message is ready to show, such as "daily limit reached for user 'alice': spent $5.20 of $5
 * in the last 24 hours, resets in 3h 12m".
 */
export class BorrilDailyLimitError extends BorrilRpcError {
  override name = "BorrilDailyLimitError";
  /** The user, a session key, counted across all agents. */
  readonly key: string;
  /** Spent in the last 24 hours, in dollars. */
  readonly spentUsd: number;
  /** The user's daily cap, in dollars. */
  readonly capUsd: number;
  /** Milliseconds until a new turn can start. */
  readonly resetsInMs: number;

  /**
   * Creates the error from the daemon's reply.
   *
   * @param message The ready-to-show message from the daemon.
   * @param data The reply's `data`, with `key`, `spent_microdollars`, `cap_microdollars` and
   *   `resets_in_ms`.
   */
  constructor(message: string, data: Record<string, unknown>) {
    super(DAILY_SPEND_LIMIT_CODE, message, data);
    this.key = text(data.key);
    this.spentUsd = amount(data.spent_microdollars) / 1_000_000;
    this.capUsd = amount(data.cap_microdollars) / 1_000_000;
    this.resetsInMs = amount(data.resets_in_ms);
  }

  /** Returns the ready-to-show message. */
  override toString(): string {
    return this.message;
  }
}

/**
 * A command waits for a person to confirm it; nothing was done.
 *
 * Show `dialog`, then repeat the same command with the confirmation the person gave, such as
 * `{ confirm: error.confirm() }`. A switch of a conversation whose context reaches
 * `switchConfirmContextTokens` to another model throws it, because the new model re-reads the
 * context uncached.
 */
export class BorrilConfirmationRequired extends BorrilRpcError {
  override name = "BorrilConfirmationRequired";
  /** What to ask, with the cost and the threshold in its body. */
  readonly dialog: Dialog;
  /** The option that lets the command go ahead. */
  readonly confirmOption: string;

  /**
   * Creates the error from the daemon's reply.
   *
   * @param message Human-readable message from the daemon.
   * @param data The reply's `data`, with the `dialog` to show and the `confirm_option` that lets
   *   the command go ahead.
   */
  constructor(message: string, data: Record<string, unknown>) {
    super(CONFIRMATION_REQUIRED_CODE, message, data);
    this.dialog = Dialog.fromWire(record(data.dialog));
    this.confirmOption = String(data.confirm_option ?? "");
  }

  /**
   * Returns the confirmation to repeat the command with.
   *
   * @param option The option the person chose; leave it out to go ahead.
   * @returns The confirmation naming this dialog and the option.
   */
  confirm(option?: string | null): Confirmation {
    return new Confirmation({ dialogId: this.dialog.id, option: option ?? this.confirmOption });
  }

  /** Returns the daemon's message. */
  override toString(): string {
    return this.message;
  }
}

/**
 * Builds the error for an error reply from the daemon.
 *
 * @param code JSON-RPC error code.
 * @param message Human-readable error message.
 * @param data Structured error data, or `null`.
 * @returns A `BorrilDailyLimitError`, `BorrilConfirmationRequired` or `BorrilRpcError` matching
 *   `code`.
 */
export function rpcError(code: number, message: string, data: unknown = null): BorrilRpcError {
  if (code === DAILY_SPEND_LIMIT_CODE && isObject(data)) {
    return new BorrilDailyLimitError(message, data);
  }
  if (code === CONFIRMATION_REQUIRED_CODE && isObject(data)) {
    return new BorrilConfirmationRequired(message, data);
  }
  return new BorrilRpcError(code, message, data);
}

/** One user's model spend over the last 24 hours, against their daily cap. */
export class DailySpend {
  /** The user, a session key, counted across all agents and subagents. */
  readonly key: string;
  /** Spent in the last 24 hours, in dollars. */
  readonly spentUsd: number;
  /** The cap in dollars, or `UNLIMITED`. */
  readonly capUsd: MoneyLimit;
  /**
   * Where the cap came from: `"host"` for a per-user override, otherwise `"built-in"`,
   * `"config file"` or `"flag"`.
   */
  readonly capSource: string;
  /** Whether new turns are refused for the user. */
  readonly limitReached: boolean;
  /** When the limit is reached, milliseconds until new turns can start; otherwise `null`. */
  readonly resetsInMs: number | null;

  /**
   * Creates a spend from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The spend's fields.
   */
  constructor(
    options: Init<
      DailySpend,
      "key" | "spentUsd" | "capUsd" | "capSource" | "limitReached" | "resetsInMs"
    >,
  ) {
    this.key = options.key;
    this.spentUsd = options.spentUsd;
    this.capUsd = options.capUsd;
    this.capSource = options.capSource;
    this.limitReached = options.limitReached;
    this.resetsInMs = options.resetsInMs;
  }

  /**
   * Builds a `DailySpend` from the daemon's wire object.
   *
   * @param raw The spend object from the daemon.
   * @returns The parsed spend.
   */
  static fromWire(raw: Record<string, unknown>): DailySpend {
    const cap = raw.cap_microdollars;
    const resets = raw.resets_in_ms;
    return new DailySpend({
      key: String(field(raw, "key")),
      spentUsd: amount(raw.spent_microdollars) / 1_000_000,
      capUsd: typeof cap === "number" ? cap / 1_000_000 : UNLIMITED,
      capSource: text(raw.cap_source),
      limitReached: Boolean(raw.limit_reached),
      resetsInMs: typeof resets === "number" ? resets : null,
    });
  }
}

/** A turn failed. */
export class BorrilTurnError extends BorrilError {
  override name = "BorrilTurnError";
  /** The `TurnFailed` event with the failure details. */
  readonly failed: TurnFailed;
  /** Stable failure code. */
  readonly code: string;
  /** Human-readable failure detail. */
  readonly detail: string;
  /** The failed turn. */
  readonly turnId: string;

  /**
   * Creates the error for a failed turn.
   *
   * @param failed The `TurnFailed` event that ended the turn.
   */
  constructor(failed: TurnFailed) {
    super(`Turn failed (${failed.code}): ${failed.detail}`);
    this.failed = failed;
    this.code = failed.code;
    this.detail = failed.detail;
    this.turnId = failed.turnId;
  }
}

/**
 * A turn suspended waiting for a person or host to answer an interaction.
 *
 * For an `ask_user` question, display `suspended.dialog` and answer with
 * `session.answer(interactionId, [answer, ...])`. Tool and plan approvals use the same error.
 */
export class BorrilSuspendedError extends BorrilError {
  override name = "BorrilSuspendedError";
  /** The `Suspended` event, including its `dialog` property. */
  readonly suspended: Suspended;
  /** The interaction to pass to `Session.answer` or `Session.resume`. */
  readonly interactionId: string;
  /** Interaction kind, such as `"ask_user"` or `"tool_approval"`. */
  readonly kind: string;
  /** Human-readable prompt. */
  readonly prompt: string;
  /** Structured interaction payload as the daemon sent it. */
  readonly payload: unknown;
  /** The suspended turn. */
  readonly turnId: string;

  /**
   * Creates the error for a suspended turn.
   *
   * @param suspended The `Suspended` event the turn stopped on.
   */
  constructor(suspended: Suspended) {
    super(
      `Turn suspended on interaction '${suspended.interactionId}' (${suspended.kind}): ${suspended.prompt}`,
    );
    this.suspended = suspended;
    this.interactionId = suspended.interactionId;
    this.kind = suspended.kind;
    this.prompt = suspended.prompt;
    this.payload = suspended.payload;
    this.turnId = suspended.turnId;
  }
}

/**
 * How much reasoning a model should do on a call.
 *
 * Provider adapters translate these values to the levels a model supports. `NONE` asks for
 * reasoning off, or the lowest supported level on models that cannot turn it off. `ADAPTIVE`
 * selects a provider's adaptive thinking mode and maps to medium where adaptive thinking is
 * unsupported. `MAX` requests the highest level the model lists, and a level the model does not
 * list moves to the nearest one it does.
 */
export const ReasoningEffort = {
  /** No reasoning, or the lowest reasoning level the model supports. */
  NONE: "none",
  /** Low reasoning effort. */
  LOW: "low",
  /** Medium reasoning effort. */
  MEDIUM: "medium",
  /** High reasoning effort. */
  HIGH: "high",
  /** Highest reasoning effort. */
  MAX: "max",
  /** Let the provider adapt the effort; maps to medium where unsupported. */
  ADAPTIVE: "adaptive",
} as const;
/** How much reasoning a model should do on a call. */
export type ReasoningEffort = (typeof ReasoningEffort)[keyof typeof ReasoningEffort];

const MEDIA_TYPES: Readonly<Record<string, string>> = {
  "3g2": "audio/3gpp2",
  "3gp": "audio/3gpp",
  aac: "audio/aac",
  aif: "audio/x-aiff",
  aifc: "audio/x-aiff",
  aiff: "audio/x-aiff",
  au: "audio/basic",
  avi: "video/x-msvideo",
  avif: "image/avif",
  bat: "text/plain",
  bin: "application/octet-stream",
  bmp: "image/bmp",
  c: "text/plain",
  css: "text/css",
  csv: "text/csv",
  doc: "application/msword",
  docx: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  dot: "application/msword",
  eml: "message/rfc822",
  eps: "application/postscript",
  epub: "application/epub+zip",
  flac: "audio/flac",
  gif: "image/gif",
  h: "text/plain",
  heic: "image/heic",
  heif: "image/heif",
  htm: "text/html",
  html: "text/html",
  ico: "image/vnd.microsoft.icon",
  ics: "text/calendar",
  jpe: "image/jpeg",
  jpeg: "image/jpeg",
  jpg: "image/jpeg",
  js: "text/javascript",
  json: "application/json",
  jxl: "image/jxl",
  ksh: "text/plain",
  log: "text/plain",
  m1v: "video/mpeg",
  m4a: "audio/mp4",
  markdown: "text/markdown",
  md: "text/markdown",
  mht: "message/rfc822",
  mhtml: "message/rfc822",
  mjs: "text/javascript",
  mov: "video/quicktime",
  mp2: "audio/mpeg",
  mp3: "audio/mpeg",
  mp4: "video/mp4",
  mpeg: "video/mpeg",
  mpg: "video/mpeg",
  odp: "application/vnd.oasis.opendocument.presentation",
  ods: "application/vnd.oasis.opendocument.spreadsheet",
  odt: "application/vnd.oasis.opendocument.text",
  ogg: "audio/ogg",
  opus: "audio/ogg",
  pbm: "image/x-portable-bitmap",
  pdf: "application/pdf",
  pgm: "image/x-portable-graymap",
  pl: "text/plain",
  png: "image/png",
  pnm: "image/x-portable-anymap",
  ppm: "image/x-portable-pixmap",
  pps: "application/vnd.ms-powerpoint",
  ppt: "application/vnd.ms-powerpoint",
  pptx: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  ps: "application/postscript",
  py: "text/x-python",
  qt: "video/quicktime",
  rst: "text/x-rst",
  rtf: "application/rtf",
  sh: "application/x-sh",
  snd: "audio/basic",
  sql: "application/sql",
  srt: "text/plain",
  svg: "image/svg+xml",
  svgz: "image/svg+xml",
  tar: "application/x-tar",
  taz: "application/x-tar",
  tbz2: "application/x-tar",
  tex: "application/x-tex",
  tgz: "application/x-tar",
  tif: "image/tiff",
  tiff: "image/tiff",
  tsv: "text/tab-separated-values",
  txt: "text/plain",
  txz: "application/x-tar",
  tz: "application/x-tar",
  vcf: "text/x-vcard",
  vtt: "text/vtt",
  wav: "audio/wav",
  weba: "audio/webm",
  webm: "video/webm",
  webp: "image/webp",
  xls: "application/vnd.ms-excel",
  xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
  xml: "text/xml",
  yaml: "application/yaml",
  yml: "application/yaml",
  zip: "application/zip",
};

const COMPRESSION = /\.(?:gz|Z|bz2|xz|br)$/;

function readPart(path: string | URL): { name: string; data: string; guessed: string | null } {
  const file = path instanceof URL ? fileURLToPath(path) : path;
  const name = basename(file);
  let bytes: Buffer;
  try {
    bytes = readFileSync(file);
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT") {
      throw new BorrilNotFoundError(`No such file: '${file}'`, { cause: error });
    }
    throw error;
  }
  const uncompressed = name.replace(COMPRESSION, "");
  const extension = /[^.]\.([^.]+)$/.exec(uncompressed)?.[1]?.toLowerCase() ?? "";
  return {
    name,
    data: bytes.toString("base64"),
    guessed: Object.hasOwn(MEDIA_TYPES, extension) ? (MEDIA_TYPES[extension] ?? null) : null,
  };
}

function toBase64(data: Uint8Array): string {
  return Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("base64");
}

/** What kind of content a `ContentPart` holds. */
export type ContentPartType = "text" | "image" | "document" | "audio";

/** Options of the `ContentPart` factories that take a media type. */
export interface MediaOptions {
  /** MIME type of the content, such as `"image/png"`. */
  readonly mediaType?: string | null;
}

/** Options of the `ContentPart` factories that make a document. */
export interface DocumentOptions extends MediaOptions {
  /** File name to send with the document. */
  readonly filename?: string | null;
}

/**
 * One text, image, document or audio part of a user message or tool result.
 *
 * Usually built with the static factories rather than directly.
 *
 * @example
 * ```ts
 * await session.run([
 *   ContentPart.fromText("What is in this picture?"),
 *   ContentPart.imageFile("photo.jpg"),
 * ]);
 * ```
 */
export class ContentPart {
  static {
    brand(ContentPart, "ContentPart");
  }

  /** Part kind: `"text"`, `"image"`, `"document"` or `"audio"`. */
  readonly type: ContentPartType;
  /** The text of a `"text"` part. */
  readonly text: string | null;
  /**
   * MIME type of an image, document or audio part, such as `"image/png"`, `"application/pdf"` or
   * `"audio/wav"`.
   */
  readonly mediaType: string | null;
  /** For an image, document or audio part, a URL or base64-encoded data. */
  readonly dataOrUrl: string | null;
  /** Optional file name of a document part, kept on the wire. */
  readonly filename: string | null;

  /**
   * Creates a part from its fields.
   *
   * @param options The part's kind and content.
   */
  constructor(options: Init<ContentPart, "type", "text" | "mediaType" | "dataOrUrl" | "filename">) {
    refuseUnknownOptions("ContentPart", options, PART_NAMES);
    this.type = options.type;
    this.text = options.text ?? null;
    this.mediaType = options.mediaType ?? null;
    this.dataOrUrl = options.dataOrUrl ?? null;
    this.filename = options.filename ?? null;
  }

  /**
   * Returns a text part for a message or tool result.
   *
   * @param text The text to include.
   * @returns A text `ContentPart`.
   */
  static fromText(text: string): ContentPart {
    return new ContentPart({ type: "text", text });
  }

  /**
   * Returns an image part pointing at a URL.
   *
   * @param url URL of the image.
   * @param options.mediaType MIME type of the image. Defaults to `"image/png"`.
   * @returns An image `ContentPart`.
   */
  static imageUrl(url: string | URL, options: MediaOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.imageUrl", options, MEDIA_NAMES);
    return new ContentPart({
      type: "image",
      mediaType: options.mediaType ?? "image/png",
      dataOrUrl: String(url),
    });
  }

  /**
   * Returns an image part that embeds a local file as base64 data.
   *
   * @param path Path to the image file to read.
   * @param options.mediaType MIME type of the image. When left out, guessed from the file
   *   extension, falling back to `"image/png"`.
   * @returns An image `ContentPart` holding the file's base64 bytes.
   * @throws {BorrilNotFoundError} The file does not exist.
   */
  static imageFile(path: string | URL, options: MediaOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.imageFile", options, MEDIA_NAMES);
    const file = readPart(path);
    return new ContentPart({
      type: "image",
      mediaType: options.mediaType || file.guessed || "image/png",
      dataOrUrl: file.data,
    });
  }

  /**
   * Returns an image part that embeds in-memory bytes as base64 data.
   *
   * @param data Raw encoded image bytes (such as PNG, JPEG, GIF or WebP).
   * @param options.mediaType MIME type of the image. Defaults to `"image/png"`.
   * @returns An image `ContentPart` holding the base64-encoded bytes.
   */
  static imageBytes(data: Uint8Array, options: MediaOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.imageBytes", options, MEDIA_NAMES);
    return new ContentPart({
      type: "image",
      mediaType: options.mediaType ?? "image/png",
      dataOrUrl: toBase64(data),
    });
  }

  /**
   * Returns a PDF document part that embeds a local file as base64 data.
   *
   * @param path Path to the PDF file to read. Its file name is kept as the part's `filename`.
   * @returns A document `ContentPart` with media type `"application/pdf"`.
   * @throws {BorrilNotFoundError} The file does not exist.
   */
  static pdfFile(path: string | URL): ContentPart {
    return ContentPart.documentFile(path, { mediaType: "application/pdf" });
  }

  /**
   * Returns a document part that embeds a local file as base64 data.
   *
   * @param path Path to the document file to read.
   * @param options.mediaType MIME type of the document. When left out, guessed from the file
   *   extension, falling back to `"application/pdf"`.
   * @param options.filename File name to send on the wire. Defaults to the file's basename.
   * @returns A document `ContentPart` holding the file's base64 bytes.
   * @throws {BorrilNotFoundError} The file does not exist.
   */
  static documentFile(path: string | URL, options: DocumentOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.documentFile", options, DOCUMENT_NAMES);
    const file = readPart(path);
    return new ContentPart({
      type: "document",
      mediaType: options.mediaType || file.guessed || "application/pdf",
      dataOrUrl: file.data,
      filename: options.filename ?? file.name,
    });
  }

  /**
   * Returns a document part that embeds in-memory bytes as base64 data.
   *
   * @param data Raw document bytes.
   * @param options.mediaType MIME type of the document. Defaults to `"application/pdf"`.
   * @param options.filename File name to send on the wire.
   * @returns A document `ContentPart` holding the base64-encoded bytes.
   */
  static documentBytes(data: Uint8Array, options: DocumentOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.documentBytes", options, DOCUMENT_NAMES);
    return new ContentPart({
      type: "document",
      mediaType: options.mediaType ?? "application/pdf",
      dataOrUrl: toBase64(data),
      filename: options.filename,
    });
  }

  /**
   * Returns an audio part that embeds a local file as base64 data.
   *
   * @param path Path to the audio file to read.
   * @param options.mediaType MIME type of the audio clip. When left out, guessed from the file
   *   extension, falling back to `"audio/wav"`.
   * @returns An audio `ContentPart` holding the file's base64 bytes.
   * @throws {BorrilNotFoundError} The file does not exist.
   */
  static audioFile(path: string | URL, options: MediaOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.audioFile", options, MEDIA_NAMES);
    const file = readPart(path);
    return new ContentPart({
      type: "audio",
      mediaType: options.mediaType || file.guessed || "audio/wav",
      dataOrUrl: file.data,
    });
  }

  /**
   * Returns an audio part that embeds in-memory bytes as base64 data.
   *
   * @param data Raw audio bytes (such as WAV, MP3, OGG, FLAC, MP4 or WebM).
   * @param options.mediaType MIME type of the audio clip. Defaults to `"audio/wav"`.
   * @returns An audio `ContentPart` holding the base64-encoded bytes.
   */
  static audioBytes(data: Uint8Array, options: MediaOptions = {}): ContentPart {
    refuseUnknownOptions("ContentPart.audioBytes", options, MEDIA_NAMES);
    return new ContentPart({
      type: "audio",
      mediaType: options.mediaType ?? "audio/wav",
      dataOrUrl: toBase64(data),
    });
  }

  /**
   * Returns this part as the wire object sent to the daemon.
   *
   * @returns An object with the part's type and fields, filling in default media types and empty
   *   text or data when unset.
   */
  toWire(): Record<string, unknown> {
    if (this.type === "text") return { type: "text", text: this.text ?? "" };
    if (this.type === "image") {
      return {
        type: "image",
        media_type: this.mediaType || "image/png",
        data_or_url: this.dataOrUrl ?? "",
      };
    }
    if (this.type === "audio") {
      return {
        type: "audio",
        media_type: this.mediaType || "audio/wav",
        data_or_url: this.dataOrUrl ?? "",
      };
    }
    return {
      type: "document",
      media_type: this.mediaType || "application/pdf",
      data_or_url: this.dataOrUrl ?? "",
      ...(this.filename === null ? {} : { filename: this.filename }),
    };
  }
}

/**
 * Returns whether a value is a `ContentPart`, from any copy of this package.
 *
 * @internal
 */
export function isContentPart(value: unknown): value is ContentPart {
  return hasBrand(value, "ContentPart");
}

/** A provider, model and optional reasoning effort. */
export class ModelRef {
  /** Provider id, the part before the `/` in `"provider/model"`, such as `"anthropic"`. */
  readonly provider: string;
  /** Model name within the provider, such as `"claude-sonnet-5-5"`. */
  readonly model: string;
  /** Reasoning effort to request from this model, or `null` to use the model's default. */
  readonly reasoningEffort: ReasoningEffort | null;

  /**
   * Creates a model reference.
   *
   * @param options The provider, model and optional effort.
   */
  constructor(options: Init<ModelRef, "provider" | "model", "reasoningEffort">) {
    refuseUnknownOptions("ModelRef", options, MODEL_NAMES);
    this.provider = options.provider;
    this.model = options.model;
    this.reasoningEffort = options.reasoningEffort ?? null;
  }

  /**
   * Returns this model reference as the wire object sent to the daemon.
   *
   * @returns An object with `provider` and `model`, plus `reasoning_effort` when set.
   */
  toWire(): Record<string, unknown> {
    return {
      provider: this.provider,
      model: this.model,
      ...(this.reasoningEffort === null ? {} : { reasoning_effort: this.reasoningEffort }),
    };
  }
}

/** Chooses the models an agent runs on. */
export class ModelPolicy {
  /** The model that serves every turn. */
  readonly primary: ModelRef;
  /**
   * The model that summarizes a transcript when the prompt cache has expired or the context
   * overflowed. When omitted, the daemon uses the cheap model its catalog names for the primary's
   * provider, such as `claude-haiku-5-5` on `anthropic`. Pass the primary model to summarize on it
   * instead.
   */
  readonly utility: ModelRef | null;
  /** The model a turn switches to when the primary fails. */
  readonly fallback: ModelRef | null;

  /**
   * Creates a model policy.
   *
   * @param options The primary model and the optional utility and fallback models.
   */
  constructor(options: Init<ModelPolicy, "primary", "utility" | "fallback">) {
    refuseUnknownOptions("ModelPolicy", options, POLICY_NAMES);
    this.primary = options.primary;
    this.utility = options.utility ?? null;
    this.fallback = options.fallback ?? null;
  }

  /**
   * Returns this model policy as the wire object sent to the daemon.
   *
   * @returns An object with `primary`, plus `utility` and `fallback` when set.
   */
  toWire(): Record<string, unknown> {
    return {
      primary: this.primary.toWire(),
      ...(this.utility === null ? {} : { utility: this.utility.toWire() }),
      ...(this.fallback === null ? {} : { fallback: this.fallback.toWire() }),
    };
  }
}

/**
 * A model's prices for a request with a long prompt. They apply to the whole request, in US
 * dollars per million tokens.
 */
export class LongPromptPricing {
  /** The largest prompt, cached tokens included, that still costs the normal prices. */
  readonly aboveInputTokens: number;
  /** Price per million uncached input tokens. */
  readonly inputPerMtokUsd: number;
  /** Price per million output tokens. */
  readonly outputPerMtokUsd: number;
  /**
   * Price per million input tokens read from the prompt cache; `null` bills them as other input.
   */
  readonly cachedReadPerMtokUsd: number | null;
  /**
   * Price per million input tokens written to the prompt cache; `null` bills them as other input.
   */
  readonly cacheWritePerMtokUsd: number | null;
  /**
   * Price per million input tokens the provider keeps in its cache for an hour; `null` bills them
   * as other cache writes.
   */
  readonly cacheWrite1hPerMtokUsd: number | null;

  /**
   * Creates the prices of a model's long prompts.
   *
   * @param options The size and the prices, in US dollars per million tokens.
   */
  constructor(
    options: Init<
      LongPromptPricing,
      "aboveInputTokens" | "inputPerMtokUsd" | "outputPerMtokUsd",
      "cachedReadPerMtokUsd" | "cacheWritePerMtokUsd" | "cacheWrite1hPerMtokUsd"
    >,
  ) {
    refuseUnknownOptions("LongPromptPricing", options, LONG_PROMPT_NAMES);
    this.aboveInputTokens = options.aboveInputTokens;
    this.inputPerMtokUsd = options.inputPerMtokUsd;
    this.outputPerMtokUsd = options.outputPerMtokUsd;
    this.cachedReadPerMtokUsd = options.cachedReadPerMtokUsd ?? null;
    this.cacheWritePerMtokUsd = options.cacheWritePerMtokUsd ?? null;
    this.cacheWrite1hPerMtokUsd = options.cacheWrite1hPerMtokUsd ?? null;
  }

  /**
   * Returns these prices as the wire object sent to the daemon.
   *
   * @returns An object with the size and the prices that are set.
   */
  toWire(): Record<string, unknown> {
    return {
      above_input_tokens: this.aboveInputTokens,
      input_per_mtok_usd: this.inputPerMtokUsd,
      output_per_mtok_usd: this.outputPerMtokUsd,
      ...(this.cachedReadPerMtokUsd === null
        ? {}
        : { cached_read_per_mtok_usd: this.cachedReadPerMtokUsd }),
      ...(this.cacheWritePerMtokUsd === null
        ? {}
        : { cache_write_per_mtok_usd: this.cacheWritePerMtokUsd }),
      ...(this.cacheWrite1hPerMtokUsd === null
        ? {}
        : { cache_write_1h_per_mtok_usd: this.cacheWrite1hPerMtokUsd }),
    };
  }
}

/** A model's prices in US dollars per million tokens. */
export class ModelPricing {
  /** Price per million uncached input tokens. */
  readonly inputPerMtokUsd: number;
  /** Price per million input tokens read from the prompt cache. */
  readonly cachedReadPerMtokUsd: number;
  /** Price per million input tokens written to the prompt cache. */
  readonly cacheWritePerMtokUsd: number;
  /** Price per million output tokens. */
  readonly outputPerMtokUsd: number;
  /**
   * Price per million reasoning tokens when billed above the output rate; `null` bills them at the
   * output rate.
   */
  readonly reasoningPerMtokUsd: number | null;
  /**
   * Price per million input tokens the provider keeps in its cache for an hour; `null` bills them
   * as other cache writes.
   */
  readonly cacheWrite1hPerMtokUsd: number | null;
  /** The prices of a request with a long prompt; `null` when they are the same. */
  readonly longPrompt: LongPromptPricing | null;

  /**
   * Creates a price list for one model.
   *
   * @param options The prices, in US dollars per million tokens.
   */
  constructor(
    options: Init<
      ModelPricing,
      "inputPerMtokUsd" | "cachedReadPerMtokUsd" | "cacheWritePerMtokUsd" | "outputPerMtokUsd",
      "reasoningPerMtokUsd" | "cacheWrite1hPerMtokUsd" | "longPrompt"
    >,
  ) {
    refuseUnknownOptions("ModelPricing", options, PRICING_NAMES);
    this.inputPerMtokUsd = options.inputPerMtokUsd;
    this.cachedReadPerMtokUsd = options.cachedReadPerMtokUsd;
    this.cacheWritePerMtokUsd = options.cacheWritePerMtokUsd;
    this.outputPerMtokUsd = options.outputPerMtokUsd;
    this.reasoningPerMtokUsd = options.reasoningPerMtokUsd ?? null;
    this.cacheWrite1hPerMtokUsd = options.cacheWrite1hPerMtokUsd ?? null;
    this.longPrompt = options.longPrompt ?? null;
  }

  /**
   * Returns these prices as the wire object sent to the daemon.
   *
   * @returns An object of per-million-token USD prices. An optional price is included only when
   *   set.
   */
  toWire(): Record<string, unknown> {
    return {
      input_per_mtok_usd: this.inputPerMtokUsd,
      cached_read_per_mtok_usd: this.cachedReadPerMtokUsd,
      cache_write_per_mtok_usd: this.cacheWritePerMtokUsd,
      output_per_mtok_usd: this.outputPerMtokUsd,
      ...(this.reasoningPerMtokUsd === null
        ? {}
        : { reasoning_per_mtok_usd: this.reasoningPerMtokUsd }),
      ...(this.cacheWrite1hPerMtokUsd === null
        ? {}
        : { cache_write_1h_per_mtok_usd: this.cacheWrite1hPerMtokUsd }),
      ...(this.longPrompt === null ? {} : { long_prompt: this.longPrompt.toWire() }),
    };
  }
}

/** One tool call of a scripted reply: the tool's name and its arguments. */
export type ScriptedToolCall = readonly [name: string, args: Readonly<Record<string, unknown>>];

/**
 * A model provider the daemon registers and uses for model calls.
 *
 * Pass it to `new Agent({ provider })`, `new Agent({ providers })` or
 * `BorrilClient.registerProvider`. For offline replies, build one with `ProviderSpec.scripted`.
 */
export class ProviderSpec {
  /** Provider id, the part before the `/` in `"provider/model"`, such as `"anthropic"`. */
  readonly id: string;
  /**
   * Adapter to use: `"anthropic"`, `"openai"`, `"openai_responses"`, `"openai_chat"`, `"gemini"`,
   * `"deepseek"`, `"openrouter"`, `"llama_cpp"`, `"ollama"`, `"openai_compat"`, or `"scripted"`.
   */
  readonly kind: string;
  /**
   * Base URL of the provider API. Required for `openai_compat`; optional overrides exist for the
   * built-in adapters, and `llama_cpp` and `ollama` have local defaults.
   */
  readonly baseUrl: string | null;
  /**
   * Literal API key sent to the provider. Mutually exclusive with `apiKeyEnv`; required for
   * Anthropic and OpenAI adapters unless `apiKeyEnv` is set.
   */
  readonly apiKey: string | null;
  /**
   * Name of an environment variable the daemon reads the API key from. The variable must be in the
   * daemon's allowed provider env allowlist; `null` uses `apiKey` instead.
   */
  readonly apiKeyEnv: string | null;
  /**
   * Maximum output tokens requested per model call, or `null` for the adapter's or model catalog's
   * default.
   */
  readonly maxTokens: number | null;
  /** Extra HTTP headers, as `[name, value]` pairs, added to every request. */
  readonly extraHeaders: readonly (readonly [name: string, value: string])[];
  /** Extra JSON fields merged into every request body, for every kind except `scripted`. */
  readonly extraBody: Readonly<Record<string, unknown>>;
  /**
   * Prices by model name or prefix pattern, registered when the provider is registered. Patterns
   * match case-insensitively against `provider:model` or `model`.
   */
  readonly pricing: Readonly<Record<string, ModelPricing>>;
  /**
   * Raw scripted replies when `kind` is `"scripted"`: each entry is `{ text: "..." }` or
   * `{ tool_calls: [{ name, args }] }` or `{ crash: true }`. Prefer `ProviderSpec.scripted` to build these.
   */
  readonly replies: readonly Readonly<Record<string, unknown>>[];

  /**
   * A scripted reply that kills the daemon process at that model call, to test how a turn recovers
   * from a crash.
   */
  static readonly CRASH: unique symbol = Symbol("ProviderSpec.CRASH");

  /**
   * Creates a provider description.
   *
   * @param options The provider's id, adapter and settings.
   */
  constructor(
    options: Init<
      ProviderSpec,
      "id" | "kind",
      | "baseUrl"
      | "apiKey"
      | "apiKeyEnv"
      | "maxTokens"
      | "extraHeaders"
      | "extraBody"
      | "pricing"
      | "replies"
    >,
  ) {
    refuseUnknownOptions("ProviderSpec", options, PROVIDER_NAMES);
    this.id = options.id;
    this.kind = options.kind;
    this.baseUrl = options.baseUrl ?? null;
    this.apiKey = options.apiKey ?? null;
    this.apiKeyEnv = options.apiKeyEnv ?? null;
    this.maxTokens = options.maxTokens ?? null;
    this.extraHeaders = options.extraHeaders ?? [];
    this.extraBody = options.extraBody ?? {};
    this.pricing = options.pricing ?? {};
    this.replies = options.replies ?? [];
  }

  /**
   * Returns a provider that plays back fixed model replies, with no network.
   *
   * Use it to run an agent offline, in a demo or a test: everything but the model is real, so
   * tools run, turns are stored and streams carry the usual events. Each model call takes the next
   * reply; once they run out, the model answers with nothing.
   *
   * @param id Provider id, the part of the agent's model before the `/`. Use the real provider's
   *   id, such as `"anthropic"`, to keep the agent's model unchanged.
   * @param replies One entry per model call: a string answers with that text, a list of
   *   `[toolName, args]` pairs calls those tools, and `ProviderSpec.CRASH` kills the daemon process
   *   there, as a crash would, with every earlier reply's tool results stored.
   * @returns The provider, to pass as `new Agent({ provider })`.
   * @throws {BorrilValueError} A reply is an empty list.
   * @throws {TypeError} `replies` is not an array.
   * @example
   * ```ts
   * const offline = ProviderSpec.scripted("anthropic", [
   *   [["get_weather", { city: "Paris" }]],
   *   "Paris is sunny.",
   * ]);
   * const agent = new Agent({ model: "anthropic/claude-sonnet-5-5", provider: offline });
   *
   * const crashes = ProviderSpec.scripted("anthropic", [
   *   [["get_weather", { city: "Paris" }]],
   *   ProviderSpec.CRASH,
   * ]);
   * ```
   */
  static scripted(
    id: string,
    replies: readonly (string | readonly ScriptedToolCall[] | typeof ProviderSpec.CRASH)[],
  ): ProviderSpec {
    const given: unknown = replies;
    if (!Array.isArray(given)) {
      throw new TypeError(`scripted replies must be an array, got ${shown(given)}`);
    }
    const wire = replies.map((reply): Record<string, unknown> => {
      if (reply === ProviderSpec.CRASH) return { crash: true };
      if (typeof reply === "string") return { text: reply };
      if (reply.length === 0) {
        throw new BorrilValueError("a scripted reply needs text or tool calls");
      }
      return { tool_calls: reply.map(([name, args]) => ({ name, args: { ...args } })) };
    });
    return new ProviderSpec({ id, kind: "scripted", replies: wire });
  }

  /**
   * Returns this provider spec as the wire object sent to the daemon.
   *
   * @returns An object with `id` and `kind`, plus every set option and non-empty collection, with
   *   pricing converted to wire form.
   */
  toWire(): Record<string, unknown> {
    const out: Wire = { id: this.id, kind: this.kind };
    if (this.replies.length > 0) out.replies = [...this.replies];
    if (this.baseUrl !== null) out.base_url = this.baseUrl;
    if (this.apiKey !== null) out.api_key = this.apiKey;
    if (this.apiKeyEnv !== null) out.api_key_env = this.apiKeyEnv;
    if (this.maxTokens !== null) out.max_tokens = this.maxTokens;
    if (this.extraHeaders.length > 0) {
      out.extra_headers = this.extraHeaders.map(([name, value]) => [name, value]);
    }
    if (Object.keys(this.extraBody).length > 0) out.extra_body = this.extraBody;
    const pricing = Object.entries(this.pricing);
    if (pricing.length > 0) {
      out.pricing = Object.fromEntries(pricing.map(([model, price]) => [model, price.toWire()]));
    }
    return out;
  }

  /** @internal */
  [inspect.custom](): string {
    return `ProviderSpec(${inspect(this.id)}, ${inspect(this.kind)})`;
  }
}

/** @internal */
export function extractJsonSchema(schema: unknown): Record<string, unknown> | null {
  if (schema === undefined || schema === null) return null;
  const extracted = jsonSchemaOf(schema);
  if (extracted !== null) return extracted;
  throw new TypeError(`Unsupported schema object: ${inspect(schema, { depth: 1 })}`);
}

/** An input port of an agent template and how its replies are handled. */
export class Port {
  /**
   * Port name, such as `"chat"` or `"solve"`. Must match the template port id used when routing
   * messages and registering gates.
   */
  readonly id: string;
  /** How reply text is streamed to the host. Defaults to `StreamMode.LIVE_TEXT`. */
  readonly streamMode: StreamMode;
  /**
   * JSON Schema the model is asked to answer with, as a plain object, an `s` schema or a Standard
   * Schema such as a Zod one, or `null` for unstructured text. It is added to the prompt and
   * requested as strict structured output where the provider supports it. Borril does not validate
   * the reply, so check `TurnReply.output` yourself.
   */
  readonly outputSchema: unknown;
  /**
   * Whether a host gate handler checks each draft reply before it becomes final. Requires a
   * `client.gate(templateId, portId, handler)` when the template is registered. Defaults to
   * `false`.
   */
  readonly hasVerifierGate: boolean;
  /** How many extra model attempts are allowed after a retryable gate failure. Defaults to 0. */
  readonly maxGateRetries: number;
  /**
   * Reasoning effort override for calls on this port, or `null` to use the primary model's effort.
   */
  readonly reasoningEffort: ReasoningEffort | null;

  /**
   * Creates a port.
   *
   * @param options The port's id and how its replies are handled.
   */
  constructor(
    options: Init<
      Port,
      "id",
      "streamMode" | "outputSchema" | "hasVerifierGate" | "maxGateRetries" | "reasoningEffort"
    >,
  ) {
    refuseUnknownOptions("Port", options, PORT_NAMES);
    this.id = options.id;
    this.streamMode = options.streamMode ?? StreamMode.LIVE_TEXT;
    this.outputSchema = options.outputSchema ?? null;
    this.hasVerifierGate = options.hasVerifierGate ?? false;
    this.maxGateRetries = options.maxGateRetries ?? 0;
    this.reasoningEffort = options.reasoningEffort ?? null;
  }

  /**
   * Returns this port as the wire object sent to the daemon.
   *
   * @returns An object with the port id, extracted JSON Schema, stream mode, gate settings and
   *   optional reasoning effort.
   * @throws {TypeError} `outputSchema` is not a schema.
   */
  toWire(): Record<string, unknown> {
    return {
      id: this.id,
      output_schema: extractJsonSchema(this.outputSchema),
      stream_mode: this.streamMode,
      has_verifier_gate: this.hasVerifierGate,
      max_gate_retries: this.maxGateRetries,
      ...(this.reasoningEffort === null ? {} : { reasoning_effort: this.reasoningEffort }),
    };
  }
}

/** Limits how much one agent's turns may spend and how its context is compacted. */
export class BudgetPolicy {
  /**
   * Model calls allowed in one turn. The last one must answer. `null` leaves it to the daemon's
   * profile; `UNLIMITED` lifts it.
   */
  readonly maxStepsPerTurn: Limit;
  /**
   * Dollars one turn may spend across its subagents, the permission judge and compaction. `null`
   * leaves it to the profile; `UNLIMITED` lifts it.
   */
  readonly maxTurnSpendUsd: MoneyLimit;
  /**
   * Model calls allowed across one turn's whole subagent tree. `null` leaves it to the profile.
   */
  readonly maxTurnModelCalls: Limit;
  /**
   * Share of the step and spend limits, from 0 to 1, at which every agent in the turn is told the
   * turn is getting close to its limit. `null` leaves it to the profile (0.8).
   */
  readonly wrapUpWarningAt: number | null;
  /**
   * Dollars the root agent may spend to wrap up once the turn reaches its spend limit. 0 stops
   * strictly at the limit. `null` leaves it to the profile: $10 in development, $2.50 in
   * production.
   */
  readonly wrapUpAllowanceUsd: number | null;
  /**
   * Extra model calls the agent may use to wrap up once the turn reaches its step limit. `null`
   * leaves it to the profile (3).
   */
  readonly wrapUpSteps: number | null;
  /**
   * Whether the limit notices tell the model the dollar amounts. `null` leaves it to the profile,
   * which leaves them out.
   */
  readonly wrapUpNoticeAmounts: boolean | null;
  /** Retries after a transient model error. Defaults to 3. */
  readonly maxModelRetries: number;
  /** The most context the agent uses, even on larger models. Defaults to 400,000 tokens. */
  readonly maxContextTokens: number;
  /**
   * Context size at which the agent compacts, when that comes before the end of the window. `null`
   * compacts only when the window, less `compactReserveTokens`, is full. Defaults to 128,000 when
   * left out.
   */
  readonly compactAtTokens: number | null;
  /** Idle time before the agent hibernates, in milliseconds. Defaults to 30,000. */
  readonly idleEvictMs: number;
  /**
   * Room kept free below the context limit. A turn compacts before any model call that would go
   * past it. Defaults to 16,384 tokens.
   */
  readonly compactReserveTokens: number;
  /** Recent history kept verbatim when compacting. Defaults to 20,000 tokens. */
  readonly compactKeepRecentTokens: number;
  /** Whether the context is compacted at all. Defaults to `true`. */
  readonly compactionEnabled: boolean;
  /**
   * How far below the compaction threshold a finished turn starts summarizing in the background
   * while the prompt cache is still warm, as a percentage of `compactAtTokens` or of the context
   * window if that is smaller. 0 turns background compaction off. Defaults to 10.
   */
  readonly compactAheadPercent: number;
  /**
   * Smallest context, in estimated tokens, that an idle agent summarizes shortly before the prompt
   * cache expires. `null` turns idle compaction off. Defaults to 100,000 when left out.
   */
  readonly idleCompactionMinTokens: number | null;

  /**
   * Creates a budget policy.
   *
   * @param options The limits to change; every one left out keeps its default.
   */
  constructor(
    options: Init<
      BudgetPolicy,
      never,
      | "maxStepsPerTurn"
      | "maxTurnSpendUsd"
      | "maxTurnModelCalls"
      | "wrapUpWarningAt"
      | "wrapUpAllowanceUsd"
      | "wrapUpSteps"
      | "wrapUpNoticeAmounts"
      | "maxModelRetries"
      | "maxContextTokens"
      | "compactAtTokens"
      | "idleEvictMs"
      | "compactReserveTokens"
      | "compactKeepRecentTokens"
      | "compactionEnabled"
      | "compactAheadPercent"
      | "idleCompactionMinTokens"
    > = {},
  ) {
    refuseUnknownOptions("BudgetPolicy", options, BUDGET_NAMES);
    this.maxStepsPerTurn = options.maxStepsPerTurn ?? null;
    this.maxTurnSpendUsd = options.maxTurnSpendUsd ?? null;
    this.maxTurnModelCalls = options.maxTurnModelCalls ?? null;
    this.wrapUpWarningAt = options.wrapUpWarningAt ?? null;
    this.wrapUpAllowanceUsd = options.wrapUpAllowanceUsd ?? null;
    this.wrapUpSteps = options.wrapUpSteps ?? null;
    this.wrapUpNoticeAmounts = options.wrapUpNoticeAmounts ?? null;
    this.maxModelRetries = options.maxModelRetries ?? 3;
    this.maxContextTokens = options.maxContextTokens ?? 400_000;
    this.compactAtTokens =
      options.compactAtTokens === undefined ? 128_000 : options.compactAtTokens;
    this.idleEvictMs = options.idleEvictMs ?? 30_000;
    this.compactReserveTokens = options.compactReserveTokens ?? 16_384;
    this.compactKeepRecentTokens = options.compactKeepRecentTokens ?? 20_000;
    this.compactionEnabled = options.compactionEnabled ?? true;
    this.compactAheadPercent = options.compactAheadPercent ?? 10;
    this.idleCompactionMinTokens =
      options.idleCompactionMinTokens === undefined ? 100_000 : options.idleCompactionMinTokens;
  }

  /**
   * Returns these limits and settings as the daemon's wire object.
   *
   * @returns Every setting; `null` where the profile decides.
   * @throws {TypeError} A limit has the wrong type.
   * @throws {BorrilValueError} A limit is out of range.
   */
  toWire(): Record<string, unknown> {
    return {
      ...wrapUpToWire({
        warningAt: this.wrapUpWarningAt,
        allowanceUsd: this.wrapUpAllowanceUsd,
        steps: this.wrapUpSteps,
        noticeAmounts: this.wrapUpNoticeAmounts,
      }),
      max_steps_per_turn: limitToWire("maxStepsPerTurn", this.maxStepsPerTurn, { minimum: 1 }),
      max_turn_spend_microdollars: usdToWire("maxTurnSpendUsd", this.maxTurnSpendUsd),
      max_turn_model_calls: limitToWire("maxTurnModelCalls", this.maxTurnModelCalls, {
        minimum: 1,
      }),
      max_model_retries: this.maxModelRetries,
      max_context_tokens: this.maxContextTokens,
      compact_at_tokens: this.compactAtTokens,
      compact_reserve_tokens: this.compactReserveTokens,
      compact_keep_recent_tokens: this.compactKeepRecentTokens,
      compaction_enabled: this.compactionEnabled,
      idle_evict_ms: this.idleEvictMs,
      compact_ahead_percent: this.compactAheadPercent,
      idle_compaction_min_tokens: this.idleCompactionMinTokens,
    };
  }
}

/** One named slot in an agent's core profile. */
export class CoreProfileSlot {
  /** Slot name, unique within the schema. */
  readonly name: string;
  /** Most entries the slot may hold. Defaults to 8. */
  readonly maxEntries: number;
  /** Character limit for each entry. Defaults to 240. */
  readonly maxEntryChars: number;

  /**
   * Creates a slot.
   *
   * @param options The slot's name and limits.
   */
  constructor(options: Init<CoreProfileSlot, "name", "maxEntries" | "maxEntryChars">) {
    refuseUnknownOptions("CoreProfileSlot", options, SLOT_NAMES);
    this.name = options.name;
    this.maxEntries = options.maxEntries ?? 8;
    this.maxEntryChars = options.maxEntryChars ?? 240;
  }

  /** Returns this slot as the daemon's wire object. */
  toWire(): Record<string, unknown> {
    return {
      name: this.name,
      max_entries: this.maxEntries,
      max_entry_chars: this.maxEntryChars,
    };
  }
}

/** The layout and limits of an agent's core profile. */
export class CoreProfileSchema {
  /** Total character budget across all slots. Defaults to 3200. */
  readonly maxTotalChars: number;
  /** Named slots the profile may fill. */
  readonly slots: readonly CoreProfileSlot[];

  /**
   * Creates a schema.
   *
   * @param options The slots and the total character budget.
   */
  constructor(options: Init<CoreProfileSchema, never, "maxTotalChars" | "slots"> = {}) {
    refuseUnknownOptions("CoreProfileSchema", options, PROFILE_NAMES);
    this.maxTotalChars = options.maxTotalChars ?? 3200;
    this.slots = options.slots ?? [];
  }

  /** Returns this schema as the daemon's wire object. */
  toWire(): Record<string, unknown> {
    return {
      max_total_chars: this.maxTotalChars,
      slots: this.slots.map((slot) => slot.toWire()),
    };
  }
}

/** Limits and options for an agent's per-session store-backed notebook. */
export class NotebookConfig {
  static {
    brand(NotebookConfig, "NotebookConfig");
  }

  /** Maximum UTF-8 byte length of one notebook document. */
  readonly maxFileBytes: number | null;
  /** Maximum combined bytes across all documents of one session. */
  readonly maxTotalBytes: number | null;
  /** Maximum number of documents in one session's notebook. */
  readonly maxFiles: number | null;
  /** Maximum combined bytes of pinned documents frozen into each epoch's session context. */
  readonly maxPinnedBytes: number | null;
  /**
   * When set, inbound UTF-8 text uploads of at least this many bytes are saved under
   * `%/uploads/...` and replaced with a compact pointer. `null` disables upload routing.
   */
  readonly routeUploadsOverBytes: number | null;
  /**
   * When `true`, `%name` tokens in incoming user messages expand matching notebook documents with
   * provenance tracking.
   */
  readonly expandMacros: boolean | null;
  /**
   * When `true`, exposes the `send_file` tool so the model can deliver files as durable turn
   * artifacts.
   */
  readonly sendFile: boolean | null;

  /**
   * Creates a notebook configuration.
   *
   * @param options The limits to change; every one left out is the daemon's choice.
   */
  constructor(
    options: Init<
      NotebookConfig,
      never,
      | "maxFileBytes"
      | "maxTotalBytes"
      | "maxFiles"
      | "maxPinnedBytes"
      | "routeUploadsOverBytes"
      | "expandMacros"
      | "sendFile"
    > = {},
  ) {
    refuseUnknownOptions("NotebookConfig", options, NOTEBOOK_NAMES);
    this.maxFileBytes = options.maxFileBytes ?? null;
    this.maxTotalBytes = options.maxTotalBytes ?? null;
    this.maxFiles = options.maxFiles ?? null;
    this.maxPinnedBytes = options.maxPinnedBytes ?? null;
    this.routeUploadsOverBytes = options.routeUploadsOverBytes ?? null;
    this.expandMacros = options.expandMacros ?? null;
    this.sendFile = options.sendFile ?? null;
  }

  /** Returns this notebook config as the wire object sent to the daemon. */
  toWire(): Record<string, unknown> {
    const out: Wire = {};
    if (this.maxFileBytes !== null) out.max_file_bytes = this.maxFileBytes;
    if (this.maxTotalBytes !== null) out.max_total_bytes = this.maxTotalBytes;
    if (this.maxFiles !== null) out.max_files = this.maxFiles;
    if (this.maxPinnedBytes !== null) out.max_pinned_bytes = this.maxPinnedBytes;
    if (this.routeUploadsOverBytes !== null) {
      out.route_uploads_over_bytes = this.routeUploadsOverBytes;
    }
    if (this.expandMacros !== null) out.expand_macros = this.expandMacros;
    if (this.sendFile !== null) out.send_file = this.sendFile;
    return out;
  }
}

/**
 * Returns whether a value is a `NotebookConfig`, from any copy of this package.
 *
 * @internal
 */
export function isNotebookConfig(value: unknown): value is NotebookConfig {
  return hasBrand(value, "NotebookConfig");
}

/** One UTF-8 text document stored in a session's notebook. */
export class NotebookDoc {
  /** Canonical instance id that owns the document. */
  readonly instanceId: string;
  /** Normalized relative path inside the notebook. */
  readonly path: string;
  /** Full UTF-8 document text. */
  readonly content: string;
  /** UTF-8 byte length of `content`. */
  readonly byteLen: number;
  /** 8-character lowercase hex revision token. */
  readonly rev: string;
  /** Whether this document is pinned into every epoch's context. */
  readonly pinned: boolean;
  /** Provenance of the latest write: `"user"` or `"model"`. */
  readonly lastWriter: string;
  /** Creation time in epoch milliseconds. */
  readonly createdAtMs: number;
  /** Last modification time in epoch milliseconds. */
  readonly updatedAtMs: number;

  /**
   * Creates a document from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The document's fields.
   */
  constructor(
    options: Init<
      NotebookDoc,
      | "instanceId"
      | "path"
      | "content"
      | "byteLen"
      | "rev"
      | "pinned"
      | "lastWriter"
      | "createdAtMs"
      | "updatedAtMs"
    >,
  ) {
    this.instanceId = options.instanceId;
    this.path = options.path;
    this.content = options.content;
    this.byteLen = options.byteLen;
    this.rev = options.rev;
    this.pinned = options.pinned;
    this.lastWriter = options.lastWriter;
    this.createdAtMs = options.createdAtMs;
    this.updatedAtMs = options.updatedAtMs;
  }

  /**
   * Builds a `NotebookDoc` from the daemon's wire object.
   *
   * @param raw The document as the daemon sends it.
   * @returns The parsed document.
   * @throws {BorrilValueError} A field is missing.
   */
  static fromWire(raw: Readonly<Record<string, unknown>>): NotebookDoc {
    return new NotebookDoc({
      instanceId: String(field(raw, "instance_id")),
      path: String(field(raw, "path")),
      content: String(field(raw, "content")),
      byteLen: int(field(raw, "byte_len")),
      rev: String(field(raw, "rev")),
      pinned: Boolean(field(raw, "pinned")),
      lastWriter: String(field(raw, "last_writer")),
      createdAtMs: int(field(raw, "created_at_ms")),
      updatedAtMs: int(field(raw, "updated_at_ms")),
    });
  }
}

/** Metadata for one notebook document without its body text. */
export class NotebookEntry {
  /** Normalized relative path inside the notebook. */
  readonly path: string;
  /** UTF-8 byte length of the document. */
  readonly byteLen: number;
  /** 8-character lowercase hex revision token. */
  readonly rev: string;
  /** Whether this document is pinned into every epoch's context. */
  readonly pinned: boolean;
  /** Provenance of the latest write: `"user"` or `"model"`. */
  readonly lastWriter: string;
  /** Creation time in epoch milliseconds. */
  readonly createdAtMs: number;
  /** Last modification time in epoch milliseconds. */
  readonly updatedAtMs: number;

  /**
   * Creates an entry from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The entry's fields.
   */
  constructor(
    options: Init<
      NotebookEntry,
      "path" | "byteLen" | "rev" | "pinned" | "lastWriter" | "createdAtMs" | "updatedAtMs"
    >,
  ) {
    this.path = options.path;
    this.byteLen = options.byteLen;
    this.rev = options.rev;
    this.pinned = options.pinned;
    this.lastWriter = options.lastWriter;
    this.createdAtMs = options.createdAtMs;
    this.updatedAtMs = options.updatedAtMs;
  }

  /**
   * Builds a `NotebookEntry` from the daemon's wire object.
   *
   * @param raw The entry as the daemon sends it.
   * @returns The parsed entry.
   * @throws {BorrilValueError} A field is missing.
   */
  static fromWire(raw: Readonly<Record<string, unknown>>): NotebookEntry {
    return new NotebookEntry({
      path: String(field(raw, "path")),
      byteLen: int(field(raw, "byte_len")),
      rev: String(field(raw, "rev")),
      pinned: Boolean(field(raw, "pinned")),
      lastWriter: String(field(raw, "last_writer")),
      createdAtMs: int(field(raw, "created_at_ms")),
      updatedAtMs: int(field(raw, "updated_at_ms")),
    });
  }
}

/** Aggregate document count and byte usage for one session's notebook. */
export class NotebookUsage {
  /** Number of documents stored in the session's notebook. */
  readonly fileCount: number;
  /** Combined UTF-8 bytes across all documents. */
  readonly totalBytes: number;

  /**
   * Creates a usage from its fields; `fromWire` builds one from a daemon reply.
   *
   * @param options The usage's fields.
   */
  constructor(options: Init<NotebookUsage, "fileCount" | "totalBytes">) {
    this.fileCount = options.fileCount;
    this.totalBytes = options.totalBytes;
  }

  /**
   * Builds a `NotebookUsage` from the daemon's wire object.
   *
   * @param raw The usage as the daemon sends it.
   * @returns The parsed usage.
   */
  static fromWire(raw: Readonly<Record<string, unknown>>): NotebookUsage {
    return new NotebookUsage({
      fileCount: int(raw.file_count),
      totalBytes: int(raw.total_bytes),
    });
  }
}

/** A tool a template may call: its name, a tool, a tool definition or a `ToolGroup`. */
export type TemplateTool =
  string | { readonly name: string } | { readonly toolNames: readonly string[] };

function toolNames(tool: TemplateTool): readonly string[] {
  if (typeof tool === "string") return [tool];
  return "toolNames" in tool ? tool.toolNames : [tool.name];
}

/**
 * A low-level agent template description sent to the daemon.
 *
 * Most applications use `new Agent({...})` instead of building a `Template`.
 */
export class Template {
  /** Template ID. Sessions are stored under it. */
  readonly id: string;
  /** The agent's instructions. */
  readonly persona: string;
  /** Models the template uses. */
  readonly modelPolicy: ModelPolicy;
  /** Input ports. */
  readonly ports: readonly Port[];
  /** Version recorded with the template. Defaults to `"0.1.0"`. */
  readonly version: string;
  /** Names of skills always in the prompt. */
  readonly pinnedSkills: readonly string[];
  /** Names of skills the model may load. */
  readonly availableSkills: readonly string[];
  /**
   * Tools the agent may call, as names, tools or `ToolGroup`s. `null` allows every tool registered
   * on the client.
   */
  readonly allowedTools: readonly TemplateTool[] | null;
  /**
   * Names of MCP servers registered on the client with `addMcpServer` whose tools this template
   * offers, the same as listing each server's `pluginName` in `plugins`. Registration fails if a
   * name is not a registered server.
   */
  readonly allowedMounts: readonly string[];
  /** Template IDs the model may delegate to. */
  readonly allowedSubagents: readonly string[];
  /** How deep subagents may nest. `null` leaves it to the profile. */
  readonly maxSubagentDepth: Limit;
  /** Give the model the tools that list, resume and discard its subagents. */
  readonly manageSubagents: boolean;
  /** Slots of the agent's core profile. */
  readonly coreProfileSchema: CoreProfileSchema;
  /** Turn limits and compaction settings. */
  readonly budgetPolicy: BudgetPolicy;
  /** Milliseconds the daemon waits for a verifier gate handler. Defaults to 30,000. */
  readonly gateTimeoutMs: number;
  /**
   * Before each turn, search the session's memory for entries matching the user's message and add
   * the matches to the context as untrusted reference notes.
   */
  readonly autoRecallVault: boolean;
  /** Most memory entries one auto-recall adds. Values below 1 count as 1. Defaults to 5. */
  readonly autoRecallLimit: number;
  /**
   * Review each finished turn in the background and save the durable facts it finds to the
   * session's memory. In `allow_all` every fact is saved; in `auto` only facts the judge approves;
   * in `ask`, `plan`, and `auto` without a judge model, nothing is saved.
   */
  readonly backgroundReview: boolean;
  /** Time settings, as the `time` option of `Agent`. */
  readonly time: TimeSettings | null;
  /** Names of plugins to enable. */
  readonly plugins: readonly string[];
  /** What the agent is for, as the `purpose` option of `Agent`. */
  readonly purpose: string | null;
  /** The built-in base prompt or your own, as the `basePrompt` option of `Agent`. */
  readonly basePrompt: PromptChoice;
  /** Project instruction texts by source, as the `projectInstructions` option of `Agent`. */
  readonly projectInstructions: Readonly<Record<string, string>> | null;
  /** The built-in environment prompt or your own, as the `environment` option of `Agent`. */
  readonly environment: PromptChoice;
  /** Where the user talks to the agent, as the `surface` option of `Agent`. */
  readonly surface: string | null;
  /** Whether sessions have a notebook, or its limits. `null` leaves it to the daemon. */
  readonly notebook: boolean | NotebookConfig | null;

  /**
   * Creates a template.
   *
   * @param options The template's id, instructions, models, ports and settings.
   */
  constructor(
    options: Init<
      Template,
      "id" | "persona" | "modelPolicy" | "ports",
      | "version"
      | "pinnedSkills"
      | "availableSkills"
      | "allowedTools"
      | "allowedMounts"
      | "allowedSubagents"
      | "maxSubagentDepth"
      | "manageSubagents"
      | "coreProfileSchema"
      | "budgetPolicy"
      | "gateTimeoutMs"
      | "autoRecallVault"
      | "autoRecallLimit"
      | "backgroundReview"
      | "time"
      | "plugins"
      | "purpose"
      | "basePrompt"
      | "projectInstructions"
      | "environment"
      | "surface"
      | "notebook"
    >,
  ) {
    refuseUnknownOptions("Template", options, TEMPLATE_NAMES);
    this.id = options.id;
    this.persona = options.persona;
    this.modelPolicy = options.modelPolicy;
    this.ports = options.ports;
    this.version = options.version ?? "0.1.0";
    this.pinnedSkills = options.pinnedSkills ?? [];
    this.availableSkills = options.availableSkills ?? [];
    this.allowedTools = options.allowedTools ?? null;
    this.allowedMounts = options.allowedMounts ?? [];
    this.allowedSubagents = options.allowedSubagents ?? [];
    this.maxSubagentDepth = options.maxSubagentDepth ?? null;
    this.manageSubagents = options.manageSubagents ?? false;
    this.coreProfileSchema = options.coreProfileSchema ?? new CoreProfileSchema();
    this.budgetPolicy = options.budgetPolicy ?? new BudgetPolicy();
    this.gateTimeoutMs = options.gateTimeoutMs ?? 30_000;
    this.autoRecallVault = options.autoRecallVault ?? false;
    this.autoRecallLimit = options.autoRecallLimit ?? 5;
    this.backgroundReview = options.backgroundReview ?? false;
    this.time = options.time ?? null;
    this.plugins = options.plugins ?? [];
    this.purpose = options.purpose ?? null;
    this.basePrompt = options.basePrompt ?? "default";
    this.projectInstructions = options.projectInstructions ?? null;
    this.environment = options.environment ?? "default";
    this.surface = options.surface ?? null;
    this.notebook = options.notebook ?? null;
  }

  /**
   * Returns this template as the wire object sent to the daemon.
   *
   * @param resolvedTools Tool names to send as `allowed_tools`. When left out, the names of the
   *   template's `allowedTools` are sent.
   * @returns The template object, with its model policy, ports, policies, skills and prompt fields
   *   converted to their wire forms.
   * @throws {TypeError} A setting has the wrong type.
   * @throws {BorrilValueError} A setting is out of range.
   */
  toWire(resolvedTools?: readonly string[] | null): Record<string, unknown> {
    const wire: Wire = {
      id: this.id,
      version: this.version,
      persona: this.persona,
      model_policy: this.modelPolicy.toWire(),
      pinned_skills: [...this.pinnedSkills],
      available_skills: [...this.availableSkills],
      allowed_tools: [...(resolvedTools ?? (this.allowedTools ?? []).flatMap(toolNames))],
      allowed_mounts: [...this.allowedMounts],
      allowed_subagents: [...this.allowedSubagents],
      max_subagent_depth: limitToWire("maxSubagentDepth", this.maxSubagentDepth),
      core_profile_schema: this.coreProfileSchema.toWire(),
      budget_policy: this.budgetPolicy.toWire(),
      ports: this.ports.map((port) => port.toWire()),
      gate_timeout_ms: this.gateTimeoutMs,
      auto_recall_vault: this.autoRecallVault,
      auto_recall_limit: this.autoRecallLimit,
      background_review: this.backgroundReview,
    };
    if (this.time !== null) wire.time = this.time.toWire();
    if (this.plugins.length > 0) wire.plugins = [...this.plugins];
    if (this.notebook !== null) {
      wire.notebook = isNotebookConfig(this.notebook)
        ? this.notebook.toWire()
        : Boolean(this.notebook);
    }
    if (this.manageSubagents) wire.manage_subagents = true;
    return {
      ...wire,
      ...promptToWire({
        basePrompt: this.basePrompt,
        purpose: this.purpose,
        projectInstructions: this.projectInstructions,
        environment: this.environment,
        surface: this.surface,
      }),
    };
  }
}

/** Returned by `ToolContext.suspend` to pause a tool for a host interaction. */
export class SuspendResult {
  static {
    brand(SuspendResult, "SuspendResult");
  }

  /** ID for the interaction. */
  readonly interactionId: string;
  /** Host-defined interaction kind. */
  readonly kind: string;
  /** Human-readable prompt for the host or person. */
  readonly prompt: string;
  /** Structured payload for the interaction. Defaults to an empty object. */
  readonly payload: unknown;
  /** Whether a steering message keeps or cancels the suspension. Defaults to `KEEP`. */
  readonly onSteer: OnSteerPolicy;

  /**
   * Creates a suspension; tools use `ToolContext.suspend`.
   *
   * @param options The interaction to suspend on.
   */
  constructor(
    options: Init<SuspendResult, "interactionId" | "kind" | "prompt", "payload" | "onSteer">,
  ) {
    refuseUnknownOptions("SuspendResult", options, SUSPEND_NAMES);
    this.interactionId = options.interactionId;
    this.kind = options.kind;
    this.prompt = options.prompt;
    this.payload = options.payload === undefined ? {} : options.payload;
    this.onSteer = options.onSteer ?? OnSteerPolicy.KEEP;
  }

  /** Returns this suspension as the daemon's wire object. */
  toWire(): Record<string, unknown> {
    return {
      kind: "suspend",
      interaction: {
        interaction_id: this.interactionId,
        kind: this.kind,
        prompt: this.prompt,
        payload: this.payload,
        on_steer: this.onSteer,
      },
    };
  }
}

/**
 * Returns whether a value is a `SuspendResult`, from any copy of this package.
 *
 * @internal
 */
export function isSuspendResult(value: unknown): value is SuspendResult {
  return hasBrand(value, "SuspendResult");
}

/**
 * The verdict a verifier gate returns for a draft reply.
 *
 * @example
 * ```ts
 * client.gate("solver", "solve", (_context, draft) =>
 *   Number(draft) > 0 ? GateResult.pass() : GateResult.fail("The answer must be positive."),
 * );
 * ```
 */
export class GateResult {
  static {
    brand(GateResult, "GateResult");
  }

  /** Whether the draft is accepted. */
  readonly passed: boolean;
  /** Replacement output when the gate normalized it, or `null` to keep the draft. */
  readonly normalizedOutput: unknown;
  /** Why the gate rejected the draft. */
  readonly diagnostics: string;
  /** Whether a rejection allows another model attempt. Defaults to `true`. */
  readonly retryable: boolean;

  /**
   * Creates a verdict; `GateResult.pass` and `GateResult.fail` are shorter.
   *
   * @param options The verdict's fields.
   */
  constructor(
    options: Init<GateResult, "passed", "normalizedOutput" | "diagnostics" | "retryable">,
  ) {
    refuseUnknownOptions("GateResult", options, GATE_NAMES);
    this.passed = options.passed;
    this.normalizedOutput = options.normalizedOutput ?? null;
    this.diagnostics = options.diagnostics ?? "";
    this.retryable = options.retryable ?? true;
  }

  /**
   * Returns a passing verdict, optionally with normalized output.
   *
   * @param normalizedOutput Replacement output; leave it out to keep the draft.
   * @returns A passing `GateResult`.
   */
  static pass(normalizedOutput: unknown = null): GateResult {
    return new GateResult({ passed: true, normalizedOutput });
  }

  /**
   * Returns a failing verdict with feedback for the model.
   *
   * @param diagnostics Feedback explaining why the draft failed.
   * @param options.retryable Whether the daemon may retry the model call. Defaults to `true`.
   * @returns A failing `GateResult`.
   */
  static fail(diagnostics: string, options: { readonly retryable?: boolean } = {}): GateResult {
    refuseUnknownOptions("GateResult.fail", options, GATE_FAIL_NAMES);
    return new GateResult({ passed: false, diagnostics, retryable: options.retryable });
  }

  /** Returns this verdict as the daemon's wire object. */
  toWire(): Record<string, unknown> {
    if (this.passed) {
      return {
        verdict: "pass",
        ...(this.normalizedOutput === null ? {} : { normalized_output: this.normalizedOutput }),
      };
    }
    return { verdict: "fail", diagnostics: this.diagnostics, retryable: this.retryable };
  }
}

/**
 * Returns whether a value is a `GateResult`, from any copy of this package.
 *
 * @internal
 */
export function isGateResult(value: unknown): value is GateResult {
  return hasBrand(value, "GateResult");
}

/** What a `ResumeDecision` decides. */
export type ResumeDecisionKind = "approve" | "reject" | "edit" | "answer" | "approve_plan";

/**
 * What a host decides for a suspended turn, passed to `Session.resume`.
 *
 * Prefer the static methods `approve`, `reject`, `edit`, `answer` and `approvePlan` over
 * constructing this directly.
 */
export class ResumeDecision {
  static {
    brand(ResumeDecision, "ResumeDecision");
  }

  /** Decision kind: `"approve"`, `"reject"`, `"edit"`, `"answer"` or `"approve_plan"`. */
  readonly kind: ResumeDecisionKind;
  /** Replacement tool arguments for an `"edit"` decision. */
  readonly editedArgs: unknown;
  /** Who made the decision. Defaults to `"user"`. */
  readonly source: string;
  /** Rejection reason sent back to the model. */
  readonly reason: string;
  /** Permission mode after `approvePlan`, or `null` for the default. */
  readonly mode: PermissionMode | null;
  /** Dialog answers for an `"answer"` decision. */
  readonly answers: readonly DialogAnswer[];
  /**
   * For an `"approve"` decision, also let the session call the approved tool without asking until
   * the daemon restarts or the tool's definition changes. Needs protocol 0.17.
   */
  readonly forSession: boolean;

  /**
   * Creates a decision; the static methods are shorter.
   *
   * @param options The decision's fields.
   */
  constructor(
    options: Init<
      ResumeDecision,
      "kind",
      "editedArgs" | "source" | "reason" | "mode" | "answers" | "forSession"
    >,
  ) {
    refuseUnknownOptions("ResumeDecision", options, DECISION_NAMES);
    this.kind = options.kind;
    this.editedArgs = options.editedArgs ?? null;
    this.source = options.source ?? "user";
    this.reason = options.reason ?? "";
    this.mode = options.mode ?? null;
    this.answers = options.answers ?? [];
    this.forSession = options.forSession ?? false;
  }

  /**
   * Answers the dialog the turn waits on.
   *
   * An answer to an `ask_user` question becomes the call's result and never approves anything. A
   * tool or plan approval takes the answer to its own dialog: approve, always (tool approvals) or
   * reject.
   *
   * @param answers One answer per question of the dialog.
   * @returns The decision to pass to `Session.resume`.
   */
  static answer(answers: readonly DialogAnswer[]): ResumeDecision {
    return new ResumeDecision({ kind: "answer", answers: [...answers] });
  }

  /**
   * Approves the pending tool call once.
   *
   * @returns The decision to pass to `Session.resume`.
   * @example
   * ```ts
   * await session.resume(interactionId, ResumeDecision.approve());
   * ```
   */
  static approve(): ResumeDecision {
    return new ResumeDecision({ kind: "approve" });
  }

  /**
   * Approves the pending tool call and lets the session call that tool again without asking.
   *
   * The daemon takes the tool from the pending approval and grants it only when this answer wins.
   * The grant lives in the daemon's memory: it ends when the daemon restarts or the session is
   * cleared, and a changed tool definition asks again. A daemon below protocol 0.17 can't grant,
   * so `resume` throws `BorrilProtocolError` there.
   *
   * @returns The decision to pass to `Session.resume`.
   */
  static approveForSession(): ResumeDecision {
    return new ResumeDecision({ kind: "approve", forSession: true });
  }

  /**
   * Approves the pending tool call with edited arguments.
   *
   * @param editedArgs Replacement arguments to run the tool with.
   * @returns The decision to pass to `Session.resume`.
   */
  static edit(editedArgs: unknown): ResumeDecision {
    return new ResumeDecision({ kind: "edit", editedArgs });
  }

  /**
   * Approves a plan the model proposed and ends plan mode.
   *
   * @param mode The mode the session continues in. Left out, it follows the template's mode, or
   *   `ask` when that is plan.
   * @returns The decision to pass to `Session.resume`.
   */
  static approvePlan(mode: PermissionMode | null = null): ResumeDecision {
    return new ResumeDecision({ kind: "approve_plan", mode });
  }

  /**
   * Rejects the pending tool call or question with a reason.
   *
   * @param reason Explanation the model reads in the tool result.
   * @param options.source Who rejected it. Defaults to `"user"`.
   * @returns The decision to pass to `Session.resume`.
   */
  static reject(reason: string, options: { readonly source?: string } = {}): ResumeDecision {
    refuseUnknownOptions("ResumeDecision.reject", options, REJECT_NAMES);
    return new ResumeDecision({ kind: "reject", reason, source: options.source });
  }

  /**
   * Returns this decision as the daemon's wire object.
   *
   * @throws {BorrilValueError} `mode` is not a permission mode.
   */
  toWire(): Record<string, unknown> {
    switch (this.kind) {
      case "approve":
        return this.forSession ? { kind: "approve", for_session: true } : { kind: "approve" };
      case "edit":
        return { kind: "edit", edited_args: this.editedArgs };
      case "approve_plan":
        if (this.mode === null) return { kind: "approve_plan" };
        return { kind: "approve_plan", mode: permissionMode(this.mode) };
      case "answer":
        return { kind: "answer", answers: this.answers.map((answer) => answer.toWire()) };
      default:
        return { kind: "reject", source: this.source, reason: this.reason };
    }
  }
}

/**
 * Returns whether a value is a `ResumeDecision`, from any copy of this package.
 *
 * @internal
 */
export function isResumeDecision(value: unknown): value is ResumeDecision {
  return hasBrand(value, "ResumeDecision");
}

/** Sends a tool's heartbeat to the daemon. */
export type HeartbeatFn = (callId: string, progressText: string | null) => Promise<void>;

/** Sends a tool's receipt to the daemon. */
export type ReceiptFn = (callId: string, content: unknown) => Promise<void>;

/** What a `ToolContext` is built from. The client builds one for every tool call. */
export interface ToolContextOptions
  extends Pick<
    ToolContext,
    | "callId"
    | "instanceId"
    | "sessionId"
    | "turnId"
    | "rootTurnId"
    | "depth"
    | "approved"
    | "timeoutMs"
  > {
  /** Called by `heartbeat` to reach the daemon. */
  readonly heartbeat: HeartbeatFn;
  /** Called by `receipt` to reach the daemon. Left out, `receipt` records nothing. */
  readonly receipt?: ReceiptFn | null;
  /** Aborted when the call is cancelled or times out. Left out, it never aborts. */
  readonly signal?: AbortSignal | null;
}

/** The interaction a tool suspends on, passed to `ToolContext.suspend`. */
export interface SuspendOptions {
  /** Interaction kind understood by the host. */
  readonly kind: string;
  /** Human-readable prompt for the host or person. Defaults to an empty string. */
  readonly prompt?: string | null;
  /** Structured payload for the interaction. Defaults to an empty object. */
  readonly payload?: unknown;
  /** Explicit interaction id; a random id is generated when omitted. */
  readonly interactionId?: string | null;
  /** Whether a steering message keeps or cancels the wait. Defaults to `KEEP`. */
  readonly onSteer?: OnSteerPolicy | null;
}

/**
 * What a tool knows about the call it is running for.
 *
 * A tool receives it as the second argument of `run`; the model does not see it.
 *
 * @example
 * ```ts
 * const listOrders = tool({
 *   name: "list_orders",
 *   description: "Lists the user's orders.",
 *   run: (_args, ctx) => orders.for(ctx.sessionKey),
 * });
 * ```
 */
export class ToolContext {
  /** ID of the tool call. */
  readonly callId: string;
  /**
   * The instance whose model made the call, as `templateId:key`. For a subagent, its own instance.
   */
  readonly instanceId: string;
  /**
   * The session the call belongs to, as `templateId:key`. For a subagent's call, the session that
   * started the subagent.
   */
  readonly sessionId: string;
  /** The turn that made the call. */
  readonly turnId: string;
  /** The session turn the call is part of. */
  readonly rootTurnId: string;
  /** How many subagents deep the call is; 0 in the session itself. */
  readonly depth: number;
  /** Whether a person approved this call. */
  readonly approved: boolean;
  /** Milliseconds the call may run without a heartbeat. */
  readonly timeoutMs: number;
  /**
   * Aborted when the daemon cancels the call or it times out. Pass it on, for example to `fetch`,
   * so the work stops with the call.
   */
  readonly signal: AbortSignal;
  readonly #heartbeat: HeartbeatFn;
  readonly #receipt: ReceiptFn | null;

  /**
   * Creates a context. The client does this for every call; create one yourself only to test a
   * tool.
   *
   * @param options The call's details and how to reach the daemon.
   */
  constructor(options: ToolContextOptions) {
    this.callId = options.callId;
    this.instanceId = options.instanceId;
    this.sessionId = options.sessionId;
    this.turnId = options.turnId;
    this.rootTurnId = options.rootTurnId;
    this.depth = options.depth;
    this.approved = options.approved;
    this.timeoutMs = options.timeoutMs;
    this.signal = options.signal ?? new AbortController().signal;
    this.#heartbeat = options.heartbeat;
    this.#receipt = options.receipt ?? null;
  }

  /**
   * The key of the session the call belongs to, as passed to `Agent.session`.
   *
   * Use it to find the user or conversation whose data a tool should use.
   */
  get sessionKey(): string {
    return this.sessionId.slice(this.sessionId.indexOf(":") + 1);
  }

  /**
   * Tells the daemon the tool is still working, resetting its timeout.
   *
   * @param progressText Progress to show the host, if any.
   */
  async heartbeat(progressText?: string | null): Promise<void> {
    await this.#heartbeat(this.callId, progressText ?? null);
  }

  /**
   * Records that the call took effect, and returns once that is durable.
   *
   * Await it right after an effect that must not happen twice, such as a payment, with what the
   * model should know about it. If the call is then cut off, because the daemon or this process
   * dies, the call times out or the user stops the turn, the model gets the receipt as the call's
   * result, whatever the tool's `recovery` says. A call that returns gives its own result as
   * usual, and a call that throws gives its error with the receipt. A second receipt replaces the
   * first.
   *
   * A crash between the effect and the receipt still leaves the outcome unknown.
   *
   * @param content What the model should know, as JSON data.
   * @throws {BorrilProtocolError} The daemon is older than protocol 0.19.
   * @throws {BorrilRpcError} The call has ended or been cancelled, or the store refused the
   *   receipt. The effect has still happened, so return a result that says so.
   * @throws {BorrilConnectionLost} The connection dropped before the daemon confirmed the receipt.
   * @example
   * ```ts
   * const refundId = await payments.refund(order);
   * await ctx.receipt({ refund_id: refundId });
   * await emailCustomer(order, refundId);
   * return `Refunded ${order}.`;
   * ```
   */
  async receipt(content: unknown): Promise<void> {
    await this.#receipt?.(this.callId, content ?? null);
  }

  /**
   * Suspends the running tool call on a host interaction.
   *
   * The tool returns this result to pause its call until the host or a person responds; the turn
   * becomes suspended like a tool approval.
   *
   * @param options The interaction's kind, prompt and payload.
   * @returns The `SuspendResult` to return from the tool.
   * @example
   * ```ts
   * return ctx.suspend({ kind: "payment", prompt: "Pay $20?", payload: { amount: 20 } });
   * ```
   */
  suspend(options: SuspendOptions): SuspendResult {
    refuseUnknownOptions("ToolContext.suspend", options, SUSPEND_NAMES);
    return new SuspendResult({
      interactionId: options.interactionId || `int_${randomUUID().replaceAll("-", "")}`,
      kind: options.kind,
      prompt: options.prompt ?? "",
      payload: options.payload ?? {},
      onSteer: options.onSteer,
    });
  }
}

/** Context passed to a host verifier gate handler. */
export class GateContext {
  /** Id of the pending gate call. */
  readonly gateId: string;
  /** The agent instance whose reply is being gated. */
  readonly instanceId: string;
  /** The turn being gated. */
  readonly turnId: string;
  /** Port whose verifier gate is running. */
  readonly portId: string;
  /** Verification attempt number, starting at 1. */
  readonly attempt: number;

  /**
   * Creates a context. The client does this for every gate call.
   *
   * @param options The gate call's details.
   */
  constructor(
    options: Init<GateContext, "gateId" | "instanceId" | "turnId" | "portId" | "attempt">,
  ) {
    this.gateId = options.gateId;
    this.instanceId = options.instanceId;
    this.turnId = options.turnId;
    this.portId = options.portId;
    this.attempt = options.attempt;
  }
}

/**
 * A low-level event notification from a subscription or turn stream.
 *
 * Durable events share their `type` and fields with the records `BorrilClient.eventsSince`
 * returns, so one parser reads both. Live events have `durable` false and no `eventSeq`.
 * Higher-level users receive `AgentEvent` objects from `Session.stream`.
 */
export class BorrilEvent {
  /** The notification name, such as `"turn.completed"` or `"stream.delta"`. */
  readonly type: string;
  /** The agent instance, as `templateId:key`. */
  readonly instanceId: string;
  /** The turn the event belongs to, or `""` when it belongs to none. */
  readonly turnId: string;
  /**
   * The notification's parameters as the daemon sent them, including `event_seq` and `durable`.
   */
  readonly data: Readonly<Record<string, unknown>>;

  /**
   * Creates an event. The client does this for every notification.
   *
   * @param options The event's fields.
   */
  constructor(options: Init<BorrilEvent, "type" | "instanceId" | "turnId" | "data">) {
    this.type = options.type;
    this.instanceId = options.instanceId;
    this.turnId = options.turnId;
    this.data = options.data;
  }

  /**
   * Position of a stored event in its instance's stream.
   *
   * `null` for a live event, which is not stored and cannot be resumed from; `durable` says which
   * it is.
   */
  get eventSeq(): number | null {
    return optionalInt(this.data.event_seq);
  }

  /** Whether the event is stored and replays after its `eventSeq`. */
  get durable(): boolean {
    return this.data.durable === true;
  }

  /** The answer text delta when this is a `stream.delta` event, else `null`. */
  get textDelta(): string | null {
    const value = this.type === "stream.delta" ? this.data.text_delta : null;
    return typeof value === "string" ? value : null;
  }

  /** The reasoning delta when this is a `stream.reasoning_delta` event, else `null`. */
  get reasoningDelta(): string | null {
    const value = this.type === "stream.reasoning_delta" ? this.data.reasoning_delta : null;
    return typeof value === "string" ? value : null;
  }

  /** The event's cost object as the daemon sent it, when it carries one, else `null`. */
  get cost(): Readonly<Record<string, unknown>> | null {
    return isObject(this.data.cost) ? this.data.cost : null;
  }

  /** The event's usage object as the daemon sent it, when it carries one, else `null`. */
  get usage(): Readonly<Record<string, unknown>> | null {
    return isObject(this.data.usage) ? this.data.usage : null;
  }

  /** Whether this event ends a turn. */
  get isTerminal(): boolean {
    return TURN_ENDINGS.has(this.type);
  }
}
