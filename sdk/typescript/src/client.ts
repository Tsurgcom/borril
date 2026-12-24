import { AsyncResource } from "node:async_hooks";
import { setTimeout as sleep } from "node:timers/promises";
import {
  ClientToken,
  ClientTokenInfo,
  type ClientTokenOptions,
  clientTokenParams,
} from "./client_tokens.ts";
import type { CommandInfo, CommandResult } from "./commands.ts";
import {
  _findBorrildBin,
  attachSocketPath,
  BorrilConnection,
  type ConnectionOptions,
  principalStorage,
  QueueReader,
  StreamClosed,
  SubscriberSlot,
  snapshotEvent,
  WatchSlot,
} from "./connection.ts";
import type { Confirmation } from "./dialogs.ts";
import { Usage } from "./events.ts";
import { type MoneyLimit, Profile, usdToWire } from "./limits.ts";
import { type MethodOptionNames, type OptionNames, refuseUnknownOptions } from "./options.ts";
import type { ProactiveEvent } from "./proactive.ts";
import type { Reply } from "./replies.ts";
import { isSandbox, type Sandbox } from "./sandbox.ts";
import { Schedule, scheduleTiming } from "./schedules.ts";
import { pathString } from "./skills.ts";
import { Subagent, SubagentResult } from "./subagents.ts";
import type { Duration } from "./timekeeping.ts";
import {
  Blocked,
  BorrilConnectionLost,
  BorrilEvent,
  BorrilRpcError,
  CancelResult,
  type CompactionReport,
  type ContentPart,
  type ContextUsage,
  compactionReportFromWire,
  contextUsageFromWire,
  DailySpend,
  EventPage,
  type EventRecord,
  HistoryPage,
  InstanceInspection,
  InstanceState,
  LongPromptPricing,
  ModelPricing,
  ModelRef,
  member,
  NotebookDoc,
  NotebookEntry,
  NotebookUsage,
  type PermissionMode,
  permissionMode,
  ReasoningEffort,
  type ResumeDecision,
  ResumeResult,
  RuleScope,
  ScopedRule,
  WatchEvent,
} from "./types.ts";
import {
  BorrilTimeoutError,
  BorrilValueError,
  isObject,
  type Logger,
  MAX_PRINCIPAL_CHARS,
} from "./wire.ts";

type Wire = Record<string, unknown>;

const SESSION_GRANT_AND_UTILITY_PROTOCOL = "0.17";
const CLIENT_TOKEN_PROTOCOL = "0.19";
const STREAM_CLOSED = Symbol("stream closed");
const LATE_EVENT_GRACE_MS = 1_000;

/** How many definitions of each kind a daemon has registered. */
export interface RegisteredCounts {
  /** Model providers. */
  readonly providers: number;
  /** Skills. */
  readonly skills: number;
  /** Host tools. */
  readonly tools: number;
  /** MCP servers. */
  readonly mounts: number;
  /** Agent templates. */
  readonly templates: number;
  /** Prices registered or listed for models. */
  readonly pricing: number;
  /** Active hooks. */
  readonly hooks: number;
}

/** The sessions of one agent whose stored messages can't run, for one reason. */
export interface BlockedAgent {
  /** The agent's name. */
  readonly agent: string;
  /** How many of its sessions are blocked for this reason. */
  readonly sessions: number;
  /** The reason. */
  readonly blocked: Blocked;
}

/** What the daemon's last recovery sweep found, in {@link DaemonStats.recovery}. */
export interface RecoveryStatus {
  /** How many sessions have stored messages that can't run. */
  readonly blockedSessions: number;
  /** The same by agent and reason. */
  readonly blocked: readonly BlockedAgent[];
}

/** Runtime statistics of a daemon, as {@link BorrilClient.daemonStats} returns them. */
export interface DaemonStats {
  /** `"ok"`, or `"draining"` while the daemon shuts down. */
  readonly status: string;
  /** Whether the daemon can serve its agents. */
  readonly ready: boolean;
  /** Why the daemon is not ready, or `null` when it is. */
  readonly notReady: string | null;
  /**
   * The sessions whose stored messages can't run, or `null` on a scoped connection, which can't
   * see them.
   */
  readonly recovery: RecoveryStatus | null;
  /** The daemon's profile, `"development"` or `"production"`. */
  readonly profile: string;
  /** The daemon's version. */
  readonly version: string;
  /** Newest wire protocol the daemon speaks. */
  readonly protocolVersion: string;
  /** Changes each time the daemon starts. */
  readonly daemonBootId: string;
  /** The daemon's process id. */
  readonly pid: number;
  /** Milliseconds since the daemon started. */
  readonly uptimeMs: number;
  /** Connections open now. */
  readonly connectedPeers: number;
  /** The connection that receives host callbacks, or `null` when no host is connected. */
  readonly callbackPeerId: number | null;
  /** Sessions loaded in memory. */
  readonly residentInstances: number;
  /** Turns running now. */
  readonly activeTurns: number;
  /** Subagents running now. */
  readonly activeSubagents: number;
  /** Tool, gate and hook calls waiting for a host. */
  readonly pendingHostCallbacks: number;
  /** Most requests one connection may have in flight. */
  readonly maxInflightRequests: number;
  /** Instances whose earlier owner was gone when the daemon started. */
  readonly reapedOrphans: string[];
  /** Names of the hooks a host handles. */
  readonly activeHooks: string[];
  /** How many definitions of each kind are registered. */
  readonly registeredCounts: RegisteredCounts;
  /** The daemon's reply as it was sent. */
  readonly raw: Record<string, unknown>;
}

/** A section {@link BorrilClient.registryList} can include. */
export type RegistrySection =
  | "providers"
  | "skills"
  | "tools"
  | "mounts"
  | "templates"
  | "plugins"
  | "pricing"
  | "hooks"
  | "catalog";

/** What a model provider supports. */
export interface ProviderCapabilities {
  /** Whether a turn can continue over one WebSocket. */
  readonly supportsWsContinuation: boolean;
  /** How the provider caches prompts, such as `"ExplicitBreakpoints"`. */
  readonly cacheMode: string;
  /** How long a cached prompt lives by default, in milliseconds. */
  readonly defaultCacheTtlMs: number;
  /**
   * Prompt cache lifetime idle compaction is timed against, in milliseconds, or `null` when the
   * provider's cache cannot be timed.
   */
  readonly idleCompactionTtlMs: number | null;
  /**
   * How long the provider keeps a prompt sent with its longer cache lifetime, in milliseconds, or
   * `null` when none is known.
   */
  readonly extendedCacheTtlMs: number | null;
  /** Most cache breakpoints one request may carry. */
  readonly maxCacheBreakpoints: number;
  /** Whether system messages may appear in the middle of a conversation. */
  readonly supportsMidConvoSystemDeltas: boolean;
  /** Whether tools can be added during a conversation. */
  readonly supportsIncrementalTools: boolean;
  /** Largest context, in tokens. */
  readonly maxContextTokens: number;
  /** Most output tokens per model call. */
  readonly maxOutputTokens: number;
}

/** A model provider the daemon has registered. */
export interface RegisteredProvider {
  /** Provider id, the part before the `/` in `"provider/model"`. */
  readonly id: string;
  /** Adapter kind, or `"builtin_or_env"` when no host registered it. */
  readonly kind: string;
  /** Base URL a host set, or `null`. */
  readonly baseUrl: string | null;
  /** Whether the daemon has an API key for it. */
  readonly hasApiKey: boolean;
  /** What the provider supports. */
  readonly capabilities: ProviderCapabilities;
}

/** A skill the daemon has registered. */
export interface RegisteredSkill {
  /** Skill id. */
  readonly id: string;
  /** Skill version. */
  readonly version: string;
  /** One-line summary the model sees. */
  readonly summary: string;
  /** SHA-256 of the skill's text. */
  readonly sha256: string;
  /** Digest of the text and its resources. */
  readonly digest: string;
  /** Paths of its resource files. */
  readonly resources: string[];
}

/** A host tool the daemon has registered. */
export interface RegisteredTool {
  /** Tool name. */
  readonly name: string;
  /** Description the model sees. */
  readonly description: string;
  /** The daemon's concurrency class: `"ReadOnlyParallel"`, `"Exclusive"` or `{ ResourceKeyed: key }`. */
  readonly concurrency: unknown;
  /** The daemon's trust level: `"Trusted"` or `"UntrustedExternal"`. */
  readonly trust: string;
  /** Whether the model has to look the tool up before it can call it. */
  readonly deferred: boolean;
  /** Whether its calls need approval. */
  readonly approval: boolean;
  /** When its calls need approval, such as `"ask_if_mutating"`. */
  readonly permission: string;
  /** Milliseconds one call may take. */
  readonly timeoutMs: number;
}

/** An MCP server the daemon is connected to. */
export interface RegisteredMount {
  /** Name its tools are prefixed with. */
  readonly id: string;
  /** `"stdio"` or `"http"`. */
  readonly transport: string;
  /** The program or URL. */
  readonly target: string;
  /** Whether its results are trusted. */
  readonly trusted: boolean;
  /** Names of its tools. */
  readonly tools: string[];
}

/** An agent template the daemon has registered. */
export interface RegisteredTemplate {
  /** Template id. */
  readonly id: string;
  /** Template version. */
  readonly version: string;
  /** The agent's instructions. */
  readonly persona: string;
  /** The model that serves its turns. */
  readonly primaryModel: ModelRef;
  /** Names of the tools it may use. */
  readonly tools: string[];
  /** Ids of its ports. */
  readonly ports: string[];
  /** Templates it may spawn as subagents. */
  readonly allowedSubagents: string[];
  /** Plugins it enables. */
  readonly plugins: string[];
  /** The whole template as the daemon sent it. */
  readonly raw: Record<string, unknown>;
}

/** A plugin the daemon has registered. */
export interface RegisteredPlugin {
  /** Name agents enable it by. */
  readonly name: string;
  /** One-line description. */
  readonly description: string;
  /** Names of its tools. */
  readonly tools: string[];
  /** Ids of its skills. */
  readonly skills: string[];
  /** Instructions added to the prompt of each agent that enables it. */
  readonly instructions: string;
  /** Whether it installs hooks. */
  readonly hooks: boolean;
  /** `"host"`, `"wasm"` or `"builtin"`. */
  readonly source: string;
}

/** The price of a model or a family of models. */
export interface RegisteredPricing {
  /** Model name or prefix pattern the price applies to. */
  readonly modelPattern: string;
  /** The price. */
  readonly pricing: ModelPricing;
}

/** A provider in the daemon's model catalog. */
export interface CatalogProvider {
  /** Provider id. */
  readonly id: string;
  /** Display name, or `null`. */
  readonly name: string | null;
  /** The API it speaks. */
  readonly api: string;
  /** Environment variables its API key is read from. */
  readonly apiKeyEnv: string[];
  /** Environment variables its base URL is read from. */
  readonly baseUrlEnv: string[];
  /** Number of models listed for it. */
  readonly models: number;
  /** Whether the daemon has it registered. */
  readonly registered: boolean;
}

/**
 * What a daemon has registered, as {@link BorrilClient.registryList} returns it.
 *
 * A section that was not asked for is left out.
 */
export interface RegistryListing {
  /** Model providers. */
  readonly providers?: RegisteredProvider[];
  /** Skills. */
  readonly skills?: RegisteredSkill[];
  /** Host tools. */
  readonly tools?: RegisteredTool[];
  /** MCP servers. */
  readonly mounts?: RegisteredMount[];
  /** Agent templates. */
  readonly templates?: RegisteredTemplate[];
  /** Plugins. */
  readonly plugins?: RegisteredPlugin[];
  /** Model prices. */
  readonly pricing?: RegisteredPricing[];
  /** Names of the active hooks. */
  readonly hooks?: string[];
  /** Providers of the model catalog, only when `include` names `"catalog"`. */
  readonly catalog?: CatalogProvider[];
  /** The daemon's reply as it was sent. */
  readonly raw: Record<string, unknown>;
}

/** One stored trace, such as a model call. */
export interface TraceRecord {
  /** Position of the trace; page after it with `afterId`. */
  readonly id: number;
  /** Session it belongs to, as `templateId:key`. */
  readonly instanceId: string;
  /** Turn it belongs to. */
  readonly turnId: string;
  /** Turn at the root of the subagent tree. */
  readonly rootTurnId: string;
  /** Step of the turn. */
  readonly stepIndex: number;
  /** What was traced. */
  readonly eventType: string;
  /** Provider that was called, or `null`. */
  readonly provider: string | null;
  /** Model that was called, or `null`. */
  readonly model: string | null;
  /** Input tokens, cached ones included. */
  readonly tokensIn: number;
  /** Input tokens read from the prompt cache. */
  readonly tokensCached: number;
  /** Input tokens written to the prompt cache. */
  readonly tokensCacheWrite: number;
  /** Output tokens. */
  readonly tokensOut: number;
  /** Reasoning tokens. */
  readonly tokensReasoning: number;
  /** Cost in millionths of a dollar. */
  readonly costMicrodollars: number;
  /** How long the call took, in milliseconds. */
  readonly latencyMs: number;
  /** Details of the event, as the daemon stored them. */
  readonly payload: unknown;
  /** When it was stored, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
}

/** A page of traces, as {@link BorrilClient.queryTraces} returns it. */
export interface TracePage {
  /** The traces, oldest first. */
  readonly traces: TraceRecord[];
  /** Pass it as `afterId` to read the next page, or `null` for an empty page. */
  readonly nextAfterId: number | null;
}

/** Totals of model usage and cost. */
export interface MetricsTotals {
  /** Number of model calls. */
  readonly totalCalls: number;
  /** Input tokens, cached ones included. */
  readonly tokensIn: number;
  /** Input tokens read from the prompt cache. */
  readonly tokensCached: number;
  /** Input tokens written to the prompt cache. */
  readonly tokensCacheWrite: number;
  /** Output tokens. */
  readonly tokensOut: number;
  /** Reasoning tokens. */
  readonly tokensReasoning: number;
  /** `tokensCached / tokensIn`. */
  readonly cacheHitRate: number;
  /** Average duration of a call, in milliseconds. */
  readonly avgLatencyMs: number;
  /** Cost in millionths of a dollar. */
  readonly costMicrodollars: number;
  /** Cost in US dollars. */
  readonly totalCostUsd: number;
}

/** The totals of one model, provider or session. */
export interface MetricsGroup extends MetricsTotals {
  /** The model, provider or instance the totals are for. */
  readonly key: string;
}

/** Model usage and cost, as {@link BorrilClient.metricsSummary} returns it. */
export interface MetricsSummary extends MetricsTotals {
  /** Totals per key when `groupBy` was given, else empty. */
  readonly groups: MetricsGroup[];
}

/** An artifact without its content, as {@link BorrilClient.listArtifacts} returns it. */
export interface ArtifactSummary {
  /** Id of the artifact. */
  readonly artifactId: string;
  /** Session it belongs to, as `templateId:key`. */
  readonly instanceId: string;
  /** Turn that stored it. */
  readonly turnId: string;
  /** Bookmark it was stored under, or `null`. */
  readonly bookmarkKey: string | null;
  /** MIME type of the content. */
  readonly contentType: string;
  /** Size of the whole content, in bytes. */
  readonly byteLen: number;
  /** SHA-256 of the whole content. */
  readonly sha256: string;
  /** When it was stored, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
}

/** An artifact with a range of its content. */
export interface Artifact extends ArtifactSummary {
  /** The content from `byteOffset` on, at most `maxBytes` long. */
  readonly content: string;
  /** Byte offset `content` starts at. */
  readonly byteOffset: number;
  /** Whether more content follows. */
  readonly truncated: boolean;
  /** Byte offset to read on from, or `null` at the end. */
  readonly nextOffset: number | null;
}

/** The reply of {@link BorrilClient.getArtifact}. */
export interface ArtifactLookup {
  /** Whether the artifact exists. */
  readonly found: boolean;
  /** The artifact, or `null` when there is none. */
  readonly artifact: Artifact | null;
}

/** The reply of {@link BorrilClient.prewarm}. */
export interface PrewarmResult {
  /** `"ready"` once the session is loaded. */
  readonly status: string;
}

/** What {@link BorrilClient.dispatchLine} did with a line. */
export interface LineResult {
  /** The turn the line started, or `null` when it ran a command. */
  readonly turnId: string | null;
  /** The command's result, or `null` when the line started a turn. */
  readonly command: CommandResult | null;
  /** Messages ahead of this one in the session's queue, or `null` for a command. */
  readonly queuedPosition: number | null;
  /** Whether an earlier line with the same idempotency key was already queued. */
  readonly deduplicated: boolean;
}

/** A write to the agent's core profile, as the daemon sends it. */
export type ProfilePatch =
  | { readonly Upsert: { readonly slot: string; readonly key: string; readonly value: string } }
  | { readonly Retire: { readonly slot: string; readonly key: string } };

/** Something an undone turn did that undo does not take back. */
export type UndoneSideEffect =
  | {
      /** A tool call that ran. */
      readonly kind: "tool_call";
      /** Turn that made the call. */
      readonly turnId: string;
      /** Id of the call. */
      readonly callId: string;
      /** Name of the tool. */
      readonly toolName: string;
      /** Whether the call returned an error. */
      readonly isError: boolean;
    }
  | {
      /** A core profile write, which stays in the profile. */
      readonly kind: "profile_patch";
      /** Turn that made the write. */
      readonly turnId: string;
      /** The write. */
      readonly patch: ProfilePatch;
    };

/** What an undo, redo or edit hid or showed again. */
export interface UndoReport {
  /** Identifies the operation in events. For an edit, the id of the new turn. */
  readonly opId: string;
  /** History position of the entry that records the move. */
  readonly markerSeq: number;
  /** First history position of the affected range. */
  readonly fromSeq: number;
  /** Last history position of the affected range. */
  readonly toSeq: number;
  /** The affected turns, oldest first. */
  readonly turnIds: string[];
  /** Tool calls and profile writes of the affected turns, which stay done. */
  readonly sideEffects: UndoneSideEffect[];
}

/** A turn whose project files can be restored. */
export interface Checkpoint {
  /** The turn. */
  readonly turnId: string;
  /** When its first checkpoint was taken, in milliseconds since the Unix epoch. */
  readonly atMs: number;
  /** Whether the files before the turn are kept. */
  readonly before: boolean;
  /** Whether the files after the turn are kept. */
  readonly after: boolean;
  /** Project-relative paths the turn changed, when both sides are kept. */
  readonly changed: string[];
}

/** A point to restore files to: just before or just after a turn. */
export interface CheckpointTarget {
  /** The turn. */
  readonly turnId: string;
  /** Before or after it. */
  readonly side: "before" | "after";
}

/** A file a restore changes. */
export interface FileChange {
  /** Project-relative path. */
  readonly path: string;
  /** `"modify"`, `"create"` or `"delete"`. */
  readonly kind: string;
}

/** A path a restore leaves as it is. */
export interface SkippedPath {
  /** Project-relative path. */
  readonly path: string;
  /** `"nested_repository"`, `"too_large"` or `"unsupported_name"`. */
  readonly reason: string;
}

/** What a file restore changed, or would change in a dry run. */
export interface RestorePlan {
  /** The checkpoint the files are restored to. */
  readonly target: CheckpointTarget;
  /** Files that are put back. */
  readonly changes: FileChange[];
  /** Paths changed outside the agent. While there are any, nothing is restored. */
  readonly conflicts: string[];
  /** Paths left as they are. */
  readonly skipped: SkippedPath[];
  /** Whether files were changed. */
  readonly applied: boolean;
}

/** The reply of {@link BorrilClient.edit}. */
export interface EditResult {
  /** The new turn. */
  readonly turnId: string;
  /** What the edit hid, as {@link BorrilClient.undo} reports it. */
  readonly undone: UndoReport;
}

/** The turn a session is running when a client subscribes. */
export interface RunningTurn {
  /** The turn. */
  readonly turnId: string;
  /** What it is doing, such as `"calling_model"`. */
  readonly state: string;
  /** The tool call running now, or `null`. */
  readonly tool: { readonly callId: string; readonly name: string } | null;
  /** What the model has written so far in the latest step. */
  readonly text: string;
  /** Position of the last text delta `text` holds. */
  readonly streamSeq: number;
}

/** The reply of {@link BorrilClient.subscribe}. */
export interface Subscription {
  /** Pass it to {@link BorrilClient.unsubscribe}. */
  readonly subscriptionId: string | null;
  /** The session, as `templateId:key`. */
  readonly instanceId: string;
  /** The position events are replayed after. */
  readonly afterSeq: number;
  /** The newest stored position. */
  readonly latestSeq: number;
  /** The oldest position still stored, or `null` when the daemon did not say. */
  readonly oldestSeq: number | null;
  /** The running turn, or `null` when the session is idle. */
  readonly activeTurnId: string | null;
  /** The running turn's state, tool and text, or `null` when the session is idle. */
  readonly activeTurn: RunningTurn | null;
  /** The daemon's reply as it was sent. */
  readonly raw: Record<string, unknown>;
}

/** The reply of {@link BorrilClient.unsubscribe}. */
export interface UnsubscribeResult {
  /** Whether the daemon handled the request. */
  readonly ok: boolean;
  /** `false` when no subscription with that id belongs to this connection. */
  readonly removed: boolean;
}

/** The reply of {@link BorrilClient.steer}. */
export interface SteerResult {
  /** `"queued"` or `"not_applied"`. */
  readonly action: string;
  /** Whether the model will read the message in the current turn. */
  readonly applied: boolean;
}

/** The reply of {@link BorrilClient.fork}. */
export interface ForkResult {
  /** Whether the session was copied. */
  readonly ok: boolean;
}

/** A model a session may be switched to. */
export interface AllowedModel {
  /** Provider of the model. */
  readonly provider: string;
  /** Model name at the provider. */
  readonly model: string;
  /** Reasoning effort a switch uses when it names none, or `null`. */
  readonly defaultEffort: ReasoningEffort | null;
  /** Efforts the model catalog lists. When empty, any effort is accepted. */
  readonly reasoningEfforts: ReasoningEffort[];
  /** Whether a price is known for the model. */
  readonly priced: boolean;
}

/** The model a session runs on and the models it may switch to. */
export interface ModelStatus {
  /** The model and effort of the next turn. */
  readonly current: ModelRef;
  /** The model and effort of the agent definition. */
  readonly definition: ModelRef;
  /** Whether the session was switched away from its definition. */
  readonly overridden: boolean;
  /** The models the agent allows, the definition's own first. */
  readonly allowed: AllowedModel[];
}

/** What a model or reasoning effort switch did. */
export interface ModelSwitch {
  /** The model and effort before the switch. */
  readonly previous: ModelRef;
  /** The model and effort of the next turn. */
  readonly current: ModelRef;
  /** Whether the session now differs from its agent definition. */
  readonly overridden: boolean;
  /** The context measured against the new model, or `null` while the session is not loaded. */
  readonly context: ContextUsage | null;
  /** Whether the next turn compacts the history before it calls the model. */
  readonly compactsBeforeNextTurn: boolean;
  /** About how many prompt tokens the next turn sends uncached, or `null` when unknown. */
  readonly coldPrefixTokens: number | null;
  /** What those tokens cost in millionths of a dollar, or `null` when unknown. */
  readonly coldPrefixCostMicrodollars: number | null;
}

/** What deleting a session removed. */
export interface DeletionReport {
  /** The deleted session, as `templateId:key`. */
  readonly instanceId: string;
  /** Whether anything was stored for it. */
  readonly existed: boolean;
  /** History entries removed. */
  readonly historyEntries: number;
  /** Queued, running and finished messages removed. */
  readonly messages: number;
  /** Stored events removed. */
  readonly events: number;
  /** Vault memories removed. */
  readonly vaultEntries: number;
  /** Artifacts removed. */
  readonly artifacts: number;
  /** Notebook documents removed. */
  readonly notebookDocuments: number;
  /** Traces removed. */
  readonly traces: number;
  /** Schedules removed, proactive ones included. */
  readonly schedules: number;
  /** Ids of the subagent instances removed with it. */
  readonly subagents: string[];
}

/** What {@link BorrilClient.deleteAgent} removed. */
export interface AgentDeletion {
  /** The agent's template id. */
  readonly agent: string;
  /** One report per session that had data stored, ordered by instance id. */
  readonly deleted: DeletionReport[];
}

/** A memory in a session's vault. */
export interface VaultEntry {
  /** Id of the entry. */
  readonly id: string;
  /** Namespace it is stored in, as `vault:<templateId>:<key>`. */
  readonly namespace: string;
  /** Category, such as `"episodic"`. */
  readonly category: string;
  /** The remembered text. */
  readonly content: string;
  /** Turn the memory came from. */
  readonly sourceTurnId: string;
  /** Confidence from 0 to 1. */
  readonly confidence: number;
  /** How often it was cited. */
  readonly citationCount: number;
  /** When it was last cited, in milliseconds since the Unix epoch, or `null`. */
  readonly lastCitedAtMs: number | null;
  /** When it was created, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
}

/** The reply of {@link BorrilClient.vaultInsert}. */
export interface VaultInsertResult {
  /** Whether the entry was stored. */
  readonly ok: boolean;
  /** Id of the entry. */
  readonly id: string;
}

/** The reply of {@link BorrilClient.vaultRecordCitation}. */
export interface VaultCitationResult {
  /** Whether the citation was recorded. */
  readonly ok: boolean;
}

/** A session's own state in an {@link InstanceExport}. */
export interface ExportedState {
  /** `"active"`, `"suspended"` and so on. */
  readonly lifecycle: string;
  /** The core profile, as the daemon stores it. */
  readonly coreProfile: Record<string, unknown>;
  /** Summary that replaced older history, or `null`. */
  readonly compactionSummary: string | null;
  /** The host's facts for the model, as they were given. */
  readonly hostTruth: unknown;
  /** The interaction the session waits on, as the daemon stores it, or `null`. */
  readonly suspended: unknown;
  /** The session's time zone, or `null`. */
  readonly timezone: string | null;
  /** The permission mode set for the session, or `null` when it uses its agent's. */
  readonly permissionMode: PermissionMode | null;
  /** The model chosen for the session, or `null` when it uses its agent's. */
  readonly modelOverride: ModelRef | null;
  /** When the session was last active, in milliseconds since the Unix epoch. */
  readonly lastActiveAtMs: number;
  /** When the last message arrived, in milliseconds since the Unix epoch, or `null`. */
  readonly lastMessageAtMs: number | null;
  /** When the state last changed, in milliseconds since the Unix epoch. */
  readonly updatedAtMs: number;
}

/** A message in an {@link InstanceExport}. */
export interface ExportedMessage {
  /** Where the message stands in the queue. */
  readonly status: string;
  /** How often the daemon tried to run it. */
  readonly attempts: number;
  /** The message, as the daemon stores it. */
  readonly envelope: Record<string, unknown>;
  /** When it arrived, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
}

/** A stored event in an {@link InstanceExport}. */
export interface ExportedEvent {
  /** Session it belongs to, as `templateId:key`. */
  readonly instanceId: string;
  /** Its position. */
  readonly eventSeq: number;
  /** Turn it belongs to. */
  readonly turnId: string;
  /** The event, as the daemon stores it. */
  readonly event: unknown;
  /** When it was stored, in milliseconds since the Unix epoch. */
  readonly createdAtMs: number;
}

/** An artifact with its whole content in an {@link InstanceExport}. */
export interface ExportedArtifact extends ArtifactSummary {
  /** The whole content. */
  readonly content: string;
  /** Whether the content came from a trusted source. */
  readonly trusted: boolean;
}

/** A subagent in an {@link InstanceExport}. */
export interface ExportedSubagent {
  /** The subagent, with its task and latest outcome. */
  readonly record: Subagent;
  /** Everything stored for the subagent itself. */
  readonly export: InstanceExport;
}

/** Everything stored for a session and its subagents. */
export interface InstanceExport {
  /** The session, as `templateId:key`. */
  readonly instanceId: string;
  /** Template of the session. */
  readonly templateId: string;
  /** Key of the session. */
  readonly key: string;
  /** When it was exported, in milliseconds since the Unix epoch. */
  readonly exportedAtMs: number;
  /** The session's state, or `null` when it never ran. */
  readonly state: ExportedState | null;
  /** History entries, as the daemon stores them. */
  readonly history: Record<string, unknown>[];
  /** Positions of the entries that undo or an edit hid. */
  readonly hiddenHistorySeqs: number[];
  /** Messages, whether queued, running or done. */
  readonly messages: ExportedMessage[];
  /** Steers the running turn has not read yet, as the daemon stores them. */
  readonly pendingSteers: Record<string, unknown>[];
  /** Receipts of the running turn's tool calls, as the daemon stores them. */
  readonly toolReceipts: Record<string, unknown>[];
  /** Stored events. */
  readonly events: ExportedEvent[];
  /** Vault memories. */
  readonly vault: VaultEntry[];
  /** Notebook documents with their content, in path order. */
  readonly notebook: NotebookDoc[];
  /** All schedules, cancelled, finished and proactive ones included. */
  readonly schedules: Schedule[];
  /** Artifacts with their content. */
  readonly artifacts: ExportedArtifact[];
  /** Traces. */
  readonly traces: TraceRecord[];
  /** Client tokens issued for the session, without the tokens themselves. */
  readonly clientTokens: ClientTokenInfo[];
  /** Subagents the session spawned, each with its own data. */
  readonly subagents: ExportedSubagent[];
  /** The export as the daemon sent it. */
  readonly raw: Record<string, unknown>;
}

/** How a proactive check ended. A field that does not apply to the outcome is `null`. */
export interface ProactiveCheck {
  /** `"acted"`, `"declined"`, `"skipped"` or `"failed"`. */
  readonly outcome: string;
  /** The checked session, as `templateId:key`. */
  readonly instanceId: string;
  /** The turn that was queued, when the agent acted. */
  readonly turnId: string | null;
  /** What the model said it would do, when it acted. */
  readonly message: string | null;
  /** When it declined, `false` if the decision could not be read and counted as declining. */
  readonly wellFormed: boolean | null;
  /**
   * Why it was skipped: `"outside_active_hours"`, `"daily_limit"`, `"busy"`, `"suspended"`,
   * `"disabled"` or `"empty_heartbeat"`.
   */
  readonly reason: string | null;
  /** What went wrong, when it failed. */
  readonly error: string | null;
  /** Id of the stored failure, when it failed and could be stored. */
  readonly checkId: string | null;
  /** Tokens the check used, when it asked the model. */
  readonly usage: Usage | null;
  /** The daemon's reply as it was sent. */
  readonly raw: Record<string, unknown>;
}

/** Receives the proactive events {@link BorrilClient.onProactive} registers for. */
export type ProactiveCallback = (event: ProactiveEvent) => unknown;

/** Receives the replies {@link BorrilClient.onReply} registers for. */
export type ReplyCallback = (reply: Reply) => unknown;

/** Options of {@link BorrilClient.local}. */
export interface LocalOptions {
  /** Serve on this Unix socket instead of over stdio. */
  socket?: string | URL | null;
  /**
   * Path to the `borrild` binary. By default `BORRILD_BIN`, then the daemon bundled with the SDK,
   * then `PATH`, then a build in a Borril checkout.
   */
  borrildBin?: string | URL | null;
  /** File the daemon appends OpenTelemetry spans to. */
  otelFile?: string | URL | null;
  /** Name the client gives the daemon. Defaults to `"borril-ts"`. */
  hostId?: string;
  /**
   * Milliseconds to wait for a daemon reply, and for a daemon on `socket` to start listening.
   * Defaults to 30 seconds.
   */
  rpcTimeoutMs?: number;
  /** Milliseconds a turn stream may go without events. Defaults to two minutes. */
  streamIdleTimeoutMs?: number | null;
  /** Handle daemon requests one at a time, in order. */
  orderedRequests?: boolean;
  /**
   * Limits, quota, expiry and network for the daemon's built-in sandbox. Left out, the daemon's
   * defaults apply, with no network.
   */
  sandbox?: Sandbox | null;
  /** Extra `borrild` command-line flags, added after the others. */
  daemonArgs?: readonly string[];
  /**
   * The daemon's profile, `Profile.DEVELOPMENT` or `Profile.PRODUCTION`. Left out, it comes from
   * `BORRIL_PROFILE`, then the config file `BORRIL_CONFIG` names, then development.
   */
  profile?: Profile | null;
  /**
   * Path patterns, such as `"secrets/**"` or `"~/.aws/**"`, of files the built-in `coding` plugin
   * treats as secret. Their values are masked in reads and every later result, and `bash` refuses
   * to print or copy them unless a person approves. Takes effect only when `daemonArgs` also
   * passes `--coding-root`.
   */
  codingSecretPaths?: readonly string[];
  /** Receives the client's and the daemon's log messages. */
  logger?: ConnectionOptions["logger"];
}

/** Options of {@link BorrilClient.connectUds}. */
export interface ConnectUdsOptions
  extends Omit<
    ConnectionOptions,
    | "socket"
    | "address"
    | "authToken"
    | "tlsCaFile"
    | "tlsServerName"
    | "optOutNotifications"
    | "streamQueueSize"
  > {
  /**
   * Reconnect after a lost socket. Defaults to `true`. A host, or a client with subscribers or
   * callbacks, reconnects at once; any other client reconnects on its next request. A host
   * registers its definitions again on the new connection.
   */
  autoReconnect?: boolean;
}

/** Options of {@link BorrilClient.connectTcp}. */
export interface ConnectTcpOptions
  extends Omit<
    ConnectionOptions,
    "socket" | "address" | "trustedDaemonUid" | "optOutNotifications" | "streamQueueSize"
  > {
  /**
   * Reconnect after a lost connection, as {@link BorrilClient.connectUds} does. Defaults to
   * `true`.
   */
  autoReconnect?: boolean;
}

/** Options of {@link attach}. */
export interface AttachOptions {
  /** Join as an observer that reads state and events and changes nothing. */
  readOnly?: boolean;
  /** The name other terminals see when this client answers an approval. */
  label?: string | null;
  /** Milliseconds to wait for each reply. Defaults to 30 seconds. */
  rpcTimeoutMs?: number;
  /** Receives the client's log messages. Defaults to warnings and errors on stderr. */
  logger?: Logger;
}

/** Options of {@link BorrilClient.listInstances}. */
export interface ListInstancesOptions {
  /** Only sessions of this template. */
  templateId?: string | null;
  /** Only sessions in this lifecycle, such as `"active"` or `"hibernated"`. */
  lifecycle?: string | null;
  /** Only sessions currently loaded in memory. */
  residentOnly?: boolean;
  /** Most sessions to return. Defaults to 100. */
  limit?: number;
  /** Number of sessions to skip. */
  offset?: number;
  /**
   * Only sessions with exactly this key, such as one user's pending approvals with
   * `lifecycle: "suspended"`.
   */
  key?: string | null;
}

/** Options that page through a session's history or events. */
export interface PageOptions {
  /** Return what follows this position. Defaults to 0, the beginning. */
  afterSeq?: number;
  /** Most entries to return. Defaults to 100. */
  limit?: number;
}

/** Filters of {@link BorrilClient.queryTraces}. */
export interface TraceFilter {
  /** Only traces of this session. */
  instanceId?: string | null;
  /** Only traces of this root turn, subagents included. */
  rootTurnId?: string | null;
  /** Only traces of this turn. */
  turnId?: string | null;
  /** Only traces of this event type. */
  eventType?: string | null;
  /** Only traces created at or after this time, in milliseconds since the Unix epoch. */
  sinceMs?: number | null;
  /** Only traces created at or before this time, in milliseconds since the Unix epoch. */
  untilMs?: number | null;
  /** Only traces with an id greater than this, for paging. */
  afterId?: number | null;
  /** Most traces to return. Defaults to 100. */
  limit?: number;
}

/** Filters of {@link BorrilClient.metricsSummary}. */
export interface MetricsFilter {
  /** Only usage of this session. */
  instanceId?: string | null;
  /** Only usage of sessions of this template. */
  templateId?: string | null;
  /** Only usage of this root turn, subagents included. */
  rootTurnId?: string | null;
  /** Only usage at or after this time, in milliseconds since the Unix epoch. */
  sinceMs?: number | null;
  /** Only usage at or before this time, in milliseconds since the Unix epoch. */
  untilMs?: number | null;
  /** Also break the totals down by `"model"`, `"provider"` or `"instance"`. */
  groupBy?: "model" | "provider" | "instance" | null;
}

/** Options of {@link BorrilClient.getArtifact}. */
export interface GetArtifactOptions {
  /** Byte offset in the content to start at. */
  byteOffset?: number;
  /** Most content bytes to return. Defaults to 1 MiB. */
  maxBytes?: number;
}

/** Options of {@link BorrilClient.listArtifacts}. */
export interface ListArtifactsOptions {
  /** Only artifacts of this turn. */
  turnId?: string | null;
  /** Most artifacts to return. Defaults to 100. */
  limit?: number;
}

/** Where the events of a turn a request starts go. */
export interface TurnRouting {
  /** Also forward text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
  /** Tag the turn's events with this stream id. */
  streamId?: string | null;
  /**
   * `"caller"` sends the turn's events to this connection, tagged with `streamId` when one is
   * given; `"none"` sends none. Defaults to `"caller"` with a `streamId` and `"none"` without
   * one, so a subscription sees each event once.
   */
  deliver?: "caller" | "none" | null;
}

/** What can accompany a message. */
export interface MessageExtras {
  /** Images, PDFs or text files sent with the message. */
  attachments?: readonly ContentPart[] | null;
  /** Host-provided facts the model should treat as true. */
  hostTruth?: Record<string, unknown> | null;
}

/** Options of {@link BorrilClient.dispatch}. */
export interface DispatchOptions extends TurnRouting, MessageExtras {
  /** Deduplicates retries of the same message. */
  idempotencyKey?: string | null;
}

/** Options of {@link BorrilClient.dispatchLine}. */
export interface DispatchLineOptions extends TurnRouting {
  /** Deduplicates retries of the same line. */
  idempotencyKey?: string | null;
}

/** Options of {@link BorrilClient.edit}. */
export interface EditTurnOptions extends TurnRouting, MessageExtras {}

/** Options of {@link BorrilClient.resume}. */
export interface ResumeTurnOptions extends TurnRouting {
  /** A key that makes a retried answer apply once. */
  idempotencyKey?: string | null;
}

/** Options of {@link BorrilClient.commandList}. Give one of the two. */
export interface CommandListOptions {
  /** The template. Used when both are given. */
  templateId?: string | null;
  /** A session, as `templateId:key`; its template's current commands are listed. */
  instanceId?: string | null;
}

/** Options of {@link BorrilClient.undo}. */
export interface UndoOptions {
  /** How many of the latest turns to take back. Defaults to 1. */
  turns?: number;
}

/** Options of {@link BorrilClient.restoreFiles}. */
export interface RestoreFilesOptions {
  /** The checkpoint to restore. Left out, it follows the conversation's head. */
  to?: CheckpointTarget | null;
  /** Only report what would change. */
  dryRun?: boolean;
  /** Paths to restore even though they changed outside the agent. */
  force?: readonly string[] | null;
}

/** Options of {@link BorrilClient.subscribe}. */
export interface SubscribeOptions {
  /** Replay stored events after this position first. Defaults to 0, the beginning. */
  afterSeq?: number;
  /** Only events of this turn. */
  turnId?: string | null;
  /** Also forward text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
  /** Stop after the first turn ends or suspends. */
  untilTerminal?: boolean;
  /** Stream that receives the events. */
  streamId?: string | null;
}

/** An option every stream takes. */
export interface AbortOptions {
  /** Ends the stream when it aborts: the pending read rejects with the signal's reason. */
  signal?: AbortSignal | null;
}

/** Options of {@link BorrilClient.subscribeStream}. */
export interface SubscribeStreamOptions extends Omit<SubscribeOptions, "streamId">, AbortOptions {
  /**
   * Milliseconds without an event, while no turn runs or waits in the queue, before giving up with
   * a {@link BorrilTimeoutError}. A subscription for one turn or `untilTerminal` defaults to the
   * client's `streamIdleTimeoutMs`; one that waits for any number of future turns never times out
   * unless this is set.
   */
  idleTimeoutMs?: number | null;
  /**
   * First yield an `instance.subscribed` event whose `data` is the daemon's subscribe reply, with
   * `latest_seq`, `oldest_seq` and `active_turn`, as soon as the subscription is in place. Text
   * deltas that `active_turn.text` already holds are not yielded again. After an automatic
   * reconnect another `instance.subscribed` comes: replace the text you show with its
   * `active_turn.text`. Without `snapshot`, a reconnect during a turn yields a `stream.gap` event
   * whose `kind` is `reconnected` instead, because text written meanwhile is lost.
   */
  snapshot?: boolean;
}

/** Options shared by the streams of one turn. */
export interface TurnStreamOptions extends AbortOptions {
  /** Also yield text and reasoning deltas. Defaults to `true`. */
  subscribeDeltas?: boolean;
  /**
   * Milliseconds without an event before checking whether the turn still runs or is queued.
   * Defaults to the client's `streamIdleTimeoutMs`.
   */
  idleTimeoutMs?: number | null;
}

/** Options of {@link BorrilClient.dispatchStream}. */
export interface DispatchStreamOptions extends TurnStreamOptions, MessageExtras {
  /** Deduplicates retries of the same message. */
  idempotencyKey?: string | null;
}

/** Options of {@link BorrilClient.waitTurn}. */
export interface WaitTurnOptions {
  /** Only scan events after this position. */
  afterSeq?: number;
  /** Milliseconds between polls. Defaults to 200. */
  pollIntervalMs?: number;
  /** Milliseconds to wait before giving up. Defaults to two minutes. */
  timeoutMs?: number;
}

/** Options of {@link BorrilClient.cancel}. */
export interface CancelTurnOptions {
  /**
   * `"tree"`, the default, cancels the current turn and all the session's running subagents;
   * `"turn"` cancels the current turn and the subagents it is waiting for.
   */
  scope?: "tree" | "turn";
  /**
   * Cancel only this turn: running, suspended or queued. Any other turn, such as one that already
   * finished, is left alone, and so is the session's running turn.
   */
  turnId?: string | null;
}

/** Options of {@link BorrilClient.scheduleCreate}. Give `at`, `delay` or `every`. */
export interface ScheduleCreateOptions {
  /** Time of the first firing. */
  at?: Date | null;
  /** Delay until the first firing. A number is milliseconds. */
  delay?: Duration | null;
  /**
   * Repeat interval. A number is milliseconds. Without `at` or `delay`, the first firing comes
   * after one interval.
   */
  every?: Duration | null;
  /** Port that receives the message. Defaults to the template's port. */
  portId?: string | null;
}

/** Options of a request that waits for a subagent's run. */
export interface SubagentWaitOptions {
  /**
   * Milliseconds to wait for the run. Left out, it waits until the run ends. With
   * `orderedRequests`, the connection answers nothing else, such as the approval a waiting
   * subagent asks for, until then.
   */
  timeoutMs?: number | null;
}

/** Options of {@link BorrilClient.subagentResume}. */
export interface SubagentResumeOptions extends SubagentWaitOptions {
  /**
   * Instructions for a new turn after the subagent's history. Without one, a stopped subagent
   * continues its task, a waiting one asks for its approval again on the session, and a completed
   * one returns its result.
   */
  message?: string | null;
}

/** Options of {@link BorrilClient.setTemplatePermissionMode}. */
export interface TemplatePermissionModeOptions {
  /**
   * Model that judges calls in auto mode, as `provider/model`. Left out, the template's utility
   * model judges.
   */
  judgeModel?: string | null;
}

/** Options of {@link BorrilClient.addPermissionRule} and {@link BorrilClient.removePermissionRule}. */
export interface PermissionRuleOptions {
  /**
   * `RuleScope.CONVERSATION`, the default, for this session, or `RuleScope.DEVELOPER` for every
   * session in the daemon.
   */
  scope?: RuleScope;
}

/** Options of {@link BorrilClient.suggestRule}. */
export interface SuggestRuleOptions {
  /**
   * The pending approval's interaction id, when known, so proxied subagent approvals resolve
   * against the subagent's template.
   */
  interactionId?: string | null;
}

/** Options of {@link BorrilClient.resetModel}. */
export interface ConfirmOptions {
  /** The person's answer to the confirmation an earlier attempt raised. */
  confirm?: Confirmation | null;
}

/** Options of {@link BorrilClient.switchModel}. */
export interface SwitchModelOptions extends ConfirmOptions {
  /** Reasoning effort for the new model. Left out, the one the agent gives it. */
  effort?: ReasoningEffort | null;
}

/** Options of {@link BorrilClient.instanceCompact}. */
export interface CompactOptions {
  /** Added to the summary prompt, for example what to keep. */
  instructions?: string | null;
}

/** Options of {@link BorrilClient.proactiveCheck}. */
export interface ProactiveCheckOptions {
  /**
   * An event the host just observed, at most 4000 characters. The model sees it next to the
   * standing instructions, and a turn the check starts gets it too.
   */
  context?: string | null;
  /** Ignore active hours and the daily cap. A busy or suspended session is still skipped. */
  force?: boolean;
}

/** Options of {@link BorrilClient.notebookPut}. */
export interface NotebookPutOptions {
  /** Keep the document in the agent's context at all times. */
  pinned?: boolean;
  /**
   * Store only when the document is still at this revision. `""` only creates and fails if the
   * document exists; the 8-character `rev` of an earlier read fails if the model or another writer
   * changed the document since.
   */
  expectedRev?: string | null;
}

/** Options of {@link BorrilClient.notebookList}. */
export interface NotebookListOptions {
  /** Only documents under this directory or path prefix. */
  prefix?: string | null;
}

/** A memory to store with {@link BorrilClient.vaultInsert}. */
export interface VaultMemory {
  /**
   * Id of the entry, unique across all users. Storing the same id again for the same session
   * replaces the entry.
   */
  entryId: string;
  /** Session, as `templateId:key`. */
  instanceId: string;
  /** Text to store and make searchable. */
  content: string;
  /** Turn the memory came from. */
  sourceTurnId: string;
  /** Memory category. Defaults to `"episodic"`. */
  category?: string;
  /** Confidence from 0 to 1. Defaults to 1. */
  confidence?: number;
  /** Creation time, in milliseconds since the Unix epoch. Defaults to 0. */
  createdAtMs?: number;
  /**
   * Vault namespace, as `vault:<templateId>:<key>`. Defaults to `vault:<instanceId>`, or
   * `instanceId` itself when it already starts with `vault:`.
   */
  namespace?: string | null;
}

/** Options of {@link BorrilClient.vaultRecall}. */
export interface VaultRecallOptions {
  /** Most entries to return. Defaults to 10. */
  limit?: number;
}

const string = (raw: Wire, key: string): string => {
  const value = raw[key];
  return value === undefined || value === null ? "" : String(value);
};

const stringOrNull = (raw: Wire, key: string): string | null => {
  const value = raw[key];
  return value === undefined || value === null ? null : String(value);
};

const number = (raw: Wire, key: string): number => Number(raw[key] ?? 0);

const numberOrNull = (raw: Wire, key: string): number | null => {
  const value = raw[key];
  return value === undefined || value === null ? null : Number(value);
};

const object = (raw: Wire, key: string): Wire => {
  const value = raw[key];
  return isObject(value) ? value : {};
};

const array = (raw: Wire, key: string): unknown[] => {
  const value = raw[key];
  return Array.isArray(value) ? value : [];
};

const objects = (raw: Wire, key: string): Wire[] => array(raw, key).filter(isObject);

const strings = (raw: Wire, key: string): string[] => array(raw, key).map(String);

function setGiven(params: Wire, key: string, value: unknown): void {
  if (value !== undefined && value !== null) {
    params[key] = value;
  }
}

const reasoningEffort = (value: unknown): ReasoningEffort =>
  member<ReasoningEffort>(ReasoningEffort, "ReasoningEffort", value);

const ruleScope = (value: unknown): RuleScope => member<RuleScope>(RuleScope, "RuleScope", value);

function recoveryStatus(raw: Wire): RecoveryStatus {
  return {
    blockedSessions: number(raw, "blocked_sessions"),
    blocked: array(raw, "blocked").map((entry) => {
      const agent = entry as Wire;
      return {
        agent: string(agent, "agent"),
        sessions: number(agent, "sessions"),
        blocked: Blocked.fromWire(agent),
      };
    }),
  };
}

function daemonStats(raw: Wire): DaemonStats {
  const counts = object(raw, "registered_counts");
  return {
    status: string(raw, "status"),
    ready: raw.ready === true,
    notReady: stringOrNull(raw, "not_ready"),
    recovery: raw.recovery ? recoveryStatus(object(raw, "recovery")) : null,
    profile: string(raw, "profile"),
    version: string(raw, "version"),
    protocolVersion: string(raw, "protocol_version"),
    daemonBootId: string(raw, "daemon_boot_id"),
    pid: number(raw, "pid"),
    uptimeMs: number(raw, "uptime_ms"),
    connectedPeers: number(raw, "connected_peers"),
    callbackPeerId: numberOrNull(raw, "callback_peer_id"),
    residentInstances: number(raw, "resident_instances"),
    activeTurns: number(raw, "active_turns"),
    activeSubagents: number(raw, "active_subagents"),
    pendingHostCallbacks: number(raw, "pending_host_callbacks"),
    maxInflightRequests: number(raw, "max_inflight_requests"),
    reapedOrphans: strings(raw, "reaped_orphans"),
    activeHooks: strings(raw, "active_hooks"),
    registeredCounts: {
      providers: number(counts, "providers"),
      skills: number(counts, "skills"),
      tools: number(counts, "tools"),
      mounts: number(counts, "mounts"),
      templates: number(counts, "templates"),
      pricing: number(counts, "pricing"),
      hooks: number(counts, "hooks"),
    },
    raw,
  };
}

function modelRef(raw: Wire): ModelRef {
  const effort = raw.reasoning_effort;
  return new ModelRef({
    provider: string(raw, "provider"),
    model: string(raw, "model"),
    reasoningEffort: effort === undefined || effort === null ? null : (effort as ReasoningEffort),
  });
}

function registeredProvider(raw: Wire): RegisteredProvider {
  const capabilities = object(raw, "capabilities");
  const idleTtlSecs = numberOrNull(capabilities, "idle_compaction_ttl_secs");
  const extendedTtlSecs = numberOrNull(capabilities, "extended_cache_ttl_secs");
  return {
    id: string(raw, "id"),
    kind: string(raw, "kind"),
    baseUrl: stringOrNull(raw, "base_url"),
    hasApiKey: raw.has_api_key === true,
    capabilities: {
      supportsWsContinuation: capabilities.supports_ws_continuation === true,
      cacheMode: string(capabilities, "cache_mode"),
      defaultCacheTtlMs: number(capabilities, "default_cache_ttl_secs") * 1000,
      idleCompactionTtlMs: idleTtlSecs === null ? null : idleTtlSecs * 1000,
      extendedCacheTtlMs: extendedTtlSecs === null ? null : extendedTtlSecs * 1000,
      maxCacheBreakpoints: number(capabilities, "max_cache_breakpoints"),
      supportsMidConvoSystemDeltas: capabilities.supports_mid_convo_system_deltas === true,
      supportsIncrementalTools: capabilities.supports_incremental_tools === true,
      maxContextTokens: number(capabilities, "max_context_tokens"),
      maxOutputTokens: number(capabilities, "max_output_tokens"),
    },
  };
}

function registeredSkill(raw: Wire): RegisteredSkill {
  return {
    id: string(raw, "id"),
    version: string(raw, "version"),
    summary: string(raw, "summary"),
    sha256: string(raw, "sha256"),
    digest: string(raw, "digest"),
    resources: strings(raw, "resources"),
  };
}

function registeredTool(raw: Wire): RegisteredTool {
  return {
    name: string(raw, "name"),
    description: string(raw, "description"),
    concurrency: raw.concurrency,
    trust: string(raw, "trust"),
    deferred: raw.deferred === true,
    approval: raw.approval === true,
    permission: string(raw, "permission"),
    timeoutMs: number(raw, "timeout_ms"),
  };
}

function registeredMount(raw: Wire): RegisteredMount {
  return {
    id: string(raw, "id"),
    transport: string(raw, "transport"),
    target: string(raw, "target"),
    trusted: raw.trusted === true,
    tools: strings(raw, "tools"),
  };
}

function registeredTemplate(raw: Wire): RegisteredTemplate {
  return {
    id: string(raw, "id"),
    version: string(raw, "version"),
    persona: string(raw, "persona"),
    primaryModel: modelRef(object(object(raw, "model_policy"), "primary")),
    tools: objects(raw, "tools").map((spec) => string(spec, "name")),
    ports: objects(raw, "ports").map((port) => string(port, "id")),
    allowedSubagents: strings(raw, "allowed_subagents"),
    plugins: strings(raw, "plugins"),
    raw,
  };
}

function registeredPlugin(raw: Wire): RegisteredPlugin {
  return {
    name: string(raw, "name"),
    description: string(raw, "description"),
    tools: strings(raw, "tools"),
    skills: strings(raw, "skills"),
    instructions: string(raw, "instructions"),
    hooks: raw.hooks === true,
    source: string(raw, "source"),
  };
}

function longPromptPricing(raw: unknown): LongPromptPricing | null {
  if (!isObject(raw)) return null;
  return new LongPromptPricing({
    aboveInputTokens: number(raw, "above_input_tokens"),
    inputPerMtokUsd: number(raw, "input_per_mtok_usd"),
    outputPerMtokUsd: number(raw, "output_per_mtok_usd"),
    cachedReadPerMtokUsd: numberOrNull(raw, "cached_read_per_mtok_usd"),
    cacheWritePerMtokUsd: numberOrNull(raw, "cache_write_per_mtok_usd"),
    cacheWrite1hPerMtokUsd: numberOrNull(raw, "cache_write_1h_per_mtok_usd"),
  });
}

function registeredPricing(raw: Wire): RegisteredPricing {
  const pricing = object(raw, "pricing");
  return {
    modelPattern: string(raw, "model_pattern"),
    pricing: new ModelPricing({
      inputPerMtokUsd: number(pricing, "input_per_mtok_usd"),
      cachedReadPerMtokUsd: number(pricing, "cached_read_per_mtok_usd"),
      cacheWritePerMtokUsd: number(pricing, "cache_write_per_mtok_usd"),
      outputPerMtokUsd: number(pricing, "output_per_mtok_usd"),
      reasoningPerMtokUsd: numberOrNull(pricing, "reasoning_per_mtok_usd"),
      cacheWrite1hPerMtokUsd: numberOrNull(pricing, "cache_write_1h_per_mtok_usd"),
      longPrompt: longPromptPricing(pricing.long_prompt),
    }),
  };
}

function catalogProvider(raw: Wire): CatalogProvider {
  return {
    id: string(raw, "id"),
    name: stringOrNull(raw, "name"),
    api: string(raw, "api"),
    apiKeyEnv: strings(raw, "api_key_env"),
    baseUrlEnv: strings(raw, "base_url_env"),
    models: number(raw, "models"),
    registered: raw.registered === true,
  };
}

function registryListing(raw: Wire): RegistryListing {
  return {
    ...("providers" in raw && { providers: objects(raw, "providers").map(registeredProvider) }),
    ...("skills" in raw && { skills: objects(raw, "skills").map(registeredSkill) }),
    ...("tools" in raw && { tools: objects(raw, "tools").map(registeredTool) }),
    ...("mounts" in raw && { mounts: objects(raw, "mounts").map(registeredMount) }),
    ...("templates" in raw && { templates: objects(raw, "templates").map(registeredTemplate) }),
    ...("plugins" in raw && { plugins: objects(raw, "plugins").map(registeredPlugin) }),
    ...("pricing" in raw && { pricing: objects(raw, "pricing").map(registeredPricing) }),
    ...("hooks" in raw && { hooks: strings(raw, "hooks") }),
    ...("catalog" in raw && { catalog: objects(raw, "catalog").map(catalogProvider) }),
    raw,
  };
}

function traceRecord(raw: Wire): TraceRecord {
  return {
    id: number(raw, "id"),
    instanceId: string(raw, "instance_id"),
    turnId: string(raw, "turn_id"),
    rootTurnId: string(raw, "root_turn_id"),
    stepIndex: number(raw, "step_index"),
    eventType: string(raw, "event_type"),
    provider: stringOrNull(raw, "provider"),
    model: stringOrNull(raw, "model"),
    tokensIn: number(raw, "tokens_in"),
    tokensCached: number(raw, "tokens_cached"),
    tokensCacheWrite: number(raw, "tokens_cache_write"),
    tokensOut: number(raw, "tokens_out"),
    tokensReasoning: number(raw, "tokens_reasoning"),
    costMicrodollars: number(raw, "cost_microdollars"),
    latencyMs: number(raw, "latency_ms"),
    payload: raw.payload ?? null,
    createdAtMs: number(raw, "created_at_ms"),
  };
}

function metricsTotals(raw: Wire): MetricsTotals {
  return {
    totalCalls: number(raw, "total_calls"),
    tokensIn: number(raw, "tokens_in"),
    tokensCached: number(raw, "tokens_cached"),
    tokensCacheWrite: number(raw, "tokens_cache_write"),
    tokensOut: number(raw, "tokens_out"),
    tokensReasoning: number(raw, "tokens_reasoning"),
    cacheHitRate: number(raw, "cache_hit_rate"),
    avgLatencyMs: number(raw, "avg_latency_ms"),
    costMicrodollars: number(raw, "cost_microdollars"),
    totalCostUsd: number(raw, "total_cost_usd"),
  };
}

function artifactSummary(raw: Wire): ArtifactSummary {
  return {
    artifactId: string(raw, "artifact_id"),
    instanceId: string(raw, "instance_id"),
    turnId: string(raw, "turn_id"),
    bookmarkKey: stringOrNull(raw, "bookmark_key"),
    contentType: string(raw, "content_type"),
    byteLen: number(raw, "byte_len"),
    sha256: string(raw, "sha256"),
    createdAtMs: number(raw, "created_at_ms"),
  };
}

function artifact(raw: Wire): Artifact {
  return {
    ...artifactSummary(raw),
    content: string(raw, "content"),
    byteOffset: number(raw, "byte_offset"),
    truncated: raw.truncated === true,
    nextOffset: numberOrNull(raw, "next_offset"),
  };
}

function commandInfo(raw: Wire): CommandInfo {
  return {
    name: string(raw, "name"),
    description: string(raw, "description"),
    kind: string(raw, "kind"),
    source: string(raw, "source"),
    plugin: stringOrNull(raw, "plugin"),
    argsSchema: object(raw, "args_schema"),
    argHint: stringOrNull(raw, "arg_hint"),
  };
}

function commandResult(raw: Wire): CommandResult {
  return {
    name: string(raw, "name"),
    kind: string(raw, "kind"),
    result: raw.result ?? null,
    switchTo: stringOrNull(raw, "switch_to"),
    isError: raw.is_error === true,
  };
}

function undoneSideEffect(raw: Wire): UndoneSideEffect {
  if (raw.kind === "profile_patch") {
    return {
      kind: "profile_patch",
      turnId: string(raw, "turn_id"),
      patch: raw.patch as ProfilePatch,
    };
  }
  return {
    kind: "tool_call",
    turnId: string(raw, "turn_id"),
    callId: string(raw, "call_id"),
    toolName: string(raw, "tool_name"),
    isError: raw.is_error === true,
  };
}

function undoReport(raw: Wire): UndoReport {
  return {
    opId: string(raw, "op_id"),
    markerSeq: number(raw, "marker_seq"),
    fromSeq: number(raw, "from_seq"),
    toSeq: number(raw, "to_seq"),
    turnIds: strings(raw, "turn_ids"),
    sideEffects: objects(raw, "side_effects").map(undoneSideEffect),
  };
}

function checkpoint(raw: Wire): Checkpoint {
  return {
    turnId: string(raw, "turn_id"),
    atMs: number(raw, "at_ms"),
    before: raw.before === true,
    after: raw.after === true,
    changed: strings(raw, "changed"),
  };
}

function restorePlan(raw: Wire): RestorePlan {
  const target = object(raw, "target");
  return {
    target: {
      turnId: string(target, "turn_id"),
      side: target.side === "after" ? "after" : "before",
    },
    changes: objects(raw, "changes").map((change) => ({
      path: string(change, "path"),
      kind: string(change, "kind"),
    })),
    conflicts: strings(raw, "conflicts"),
    skipped: objects(raw, "skipped").map((skip) => ({
      path: string(skip, "path"),
      reason: string(skip, "reason"),
    })),
    applied: raw.applied === true,
  };
}

function runningTurn(raw: Wire): RunningTurn {
  const tool = raw.tool;
  return {
    turnId: string(raw, "turn_id"),
    state: string(raw, "state"),
    tool: isObject(tool) ? { callId: string(tool, "call_id"), name: string(tool, "name") } : null,
    text: string(raw, "text"),
    streamSeq: number(raw, "stream_seq"),
  };
}

function subscription(raw: Wire): Subscription {
  const active = raw.active_turn;
  return {
    subscriptionId: stringOrNull(raw, "subscription_id"),
    instanceId: string(raw, "instance_id"),
    afterSeq: number(raw, "after_seq"),
    latestSeq: number(raw, "latest_seq"),
    oldestSeq: numberOrNull(raw, "oldest_seq"),
    activeTurnId: stringOrNull(raw, "active_turn_id"),
    activeTurn: isObject(active) ? runningTurn(active) : null,
    raw,
  };
}

function alreadyShown(event: BorrilEvent, snapshot: BorrilEvent): boolean {
  const active = snapshot.data.active_turn;
  const shownSeq = isObject(active) ? number(active, "stream_seq") : 0;
  return (
    shownSeq > 0 &&
    event.type === "stream.delta" &&
    event.turnId === snapshot.turnId &&
    number(event.data, "stream_seq") <= shownSeq
  );
}

function modelStatus(raw: Wire): ModelStatus {
  return {
    current: modelRef(object(raw, "current")),
    definition: modelRef(object(raw, "definition")),
    overridden: raw.overridden === true,
    allowed: objects(raw, "allowed").map((allowed) => ({
      provider: string(allowed, "provider"),
      model: string(allowed, "model"),
      defaultEffort: stringOrNull(allowed, "default_effort") as ReasoningEffort | null,
      reasoningEfforts: strings(allowed, "reasoning_efforts") as ReasoningEffort[],
      priced: allowed.priced === true,
    })),
  };
}

function modelSwitch(raw: Wire): ModelSwitch {
  return {
    previous: modelRef(object(raw, "previous")),
    current: modelRef(object(raw, "current")),
    overridden: raw.overridden === true,
    context: contextUsageFromWire(raw.context),
    compactsBeforeNextTurn: raw.compacts_before_next_turn === true,
    coldPrefixTokens: numberOrNull(raw, "cold_prefix_tokens"),
    coldPrefixCostMicrodollars: numberOrNull(raw, "cold_prefix_cost_microdollars"),
  };
}

function deletionReport(raw: Wire): DeletionReport {
  return {
    instanceId: string(raw, "instance_id"),
    existed: raw.existed === true,
    historyEntries: number(raw, "history_entries"),
    messages: number(raw, "messages"),
    events: number(raw, "events"),
    vaultEntries: number(raw, "vault_entries"),
    artifacts: number(raw, "artifacts"),
    notebookDocuments: number(raw, "notebook_documents"),
    traces: number(raw, "traces"),
    schedules: number(raw, "schedules"),
    subagents: strings(raw, "subagents"),
  };
}

function vaultEntry(raw: Wire): VaultEntry {
  return {
    id: string(raw, "id"),
    namespace: string(raw, "namespace"),
    category: string(raw, "category"),
    content: string(raw, "content"),
    sourceTurnId: string(raw, "source_turn_id"),
    confidence: number(raw, "confidence"),
    citationCount: number(raw, "citation_count"),
    lastCitedAtMs: numberOrNull(raw, "last_cited_at_ms"),
    createdAtMs: number(raw, "created_at_ms"),
  };
}

function exportedState(raw: Wire): ExportedState {
  return {
    lifecycle: string(raw, "lifecycle"),
    coreProfile: object(raw, "core_profile"),
    compactionSummary: stringOrNull(raw, "compaction_summary"),
    hostTruth: raw.host_truth ?? null,
    suspended: raw.suspended ?? null,
    timezone: stringOrNull(raw, "timezone"),
    permissionMode: stringOrNull(raw, "permission_mode") as PermissionMode | null,
    modelOverride: isObject(raw.model_override) ? modelRef(raw.model_override) : null,
    lastActiveAtMs: number(raw, "last_active_at_ms"),
    lastMessageAtMs: numberOrNull(raw, "last_message_at_ms"),
    updatedAtMs: number(raw, "updated_at_ms"),
  };
}

function instanceExport(raw: Wire): InstanceExport {
  const state = raw.state;
  return {
    instanceId: string(raw, "instance_id"),
    templateId: string(raw, "template_id"),
    key: string(raw, "key"),
    exportedAtMs: number(raw, "exported_at_ms"),
    state: isObject(state) ? exportedState(state) : null,
    history: objects(raw, "history"),
    hiddenHistorySeqs: array(raw, "hidden_history_seqs").map(Number),
    messages: objects(raw, "messages").map((message) => ({
      status: string(message, "status"),
      attempts: number(message, "attempts"),
      envelope: object(message, "envelope"),
      createdAtMs: number(message, "created_at_ms"),
    })),
    pendingSteers: objects(raw, "pending_steers"),
    toolReceipts: objects(raw, "tool_receipts"),
    events: objects(raw, "events").map((event) => ({
      instanceId: string(event, "instance_id"),
      eventSeq: number(event, "event_seq"),
      turnId: string(event, "turn_id"),
      event: event.event ?? null,
      createdAtMs: number(event, "created_at_ms"),
    })),
    vault: objects(raw, "vault").map(vaultEntry),
    notebook: objects(raw, "notebook").map((doc) => NotebookDoc.fromWire(doc)),
    schedules: objects(raw, "schedules").map((schedule) => Schedule.fromWire(schedule)),
    artifacts: objects(raw, "artifacts").map((stored) => ({
      ...artifactSummary(stored),
      content: string(stored, "content"),
      trusted: stored.trusted === true,
    })),
    traces: objects(raw, "traces").map(traceRecord),
    clientTokens: objects(raw, "client_tokens").map((token) => ClientTokenInfo.fromWire(token)),
    subagents: objects(raw, "subagents").map((subagent) => ({
      record: Subagent.fromWire(object(subagent, "record")),
      export: instanceExport(object(subagent, "export")),
    })),
    raw,
  };
}

function proactiveCheck(raw: Wire): ProactiveCheck {
  return {
    outcome: string(raw, "outcome"),
    instanceId: string(raw, "instance_id"),
    turnId: stringOrNull(raw, "turn_id"),
    message: stringOrNull(raw, "message"),
    wellFormed: typeof raw.well_formed === "boolean" ? raw.well_formed : null,
    reason: stringOrNull(raw, "reason"),
    error: stringOrNull(raw, "error"),
    checkId: stringOrNull(raw, "check_id"),
    usage: isObject(raw.usage) ? Usage.fromWire(raw.usage) : null,
    raw,
  };
}

function routeTurnEvents(params: Wire, routing: TurnRouting): void {
  setGiven(params, "stream_id", routing.streamId);
  setGiven(params, "deliver", routing.deliver);
  if (params.stream_id !== undefined && params.deliver === undefined) {
    params.deliver = "caller";
  }
}

function addMessageExtras(params: Wire, extras: MessageExtras): void {
  if (extras.attachments && extras.attachments.length > 0) {
    params.attachments = extras.attachments.map((part) => part.toWire());
  }
  setGiven(params, "host_truth", extras.hostTruth);
}

function requireStrings(value: unknown, name: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) {
    throw new TypeError(`${name} must be an array of strings`);
  }
  return value;
}

function daemonArgs(
  sandbox: Sandbox | null | undefined,
  extra: unknown,
  secretPaths: unknown,
): string[] {
  if (sandbox !== undefined && sandbox !== null && !isSandbox(sandbox)) {
    throw new TypeError("sandbox must be a borril Sandbox");
  }
  const flags = requireStrings(extra, "daemonArgs");
  const patterns = requireStrings(secretPaths, "codingSecretPaths");
  if (patterns.some((pattern) => pattern.trim() === "")) {
    throw new BorrilValueError("codingSecretPaths must not hold an empty pattern");
  }
  return [
    ...(sandbox ? sandbox.toArgs() : []),
    ...patterns.flatMap((pattern) => ["--coding-secret-path", pattern]),
    ...flags,
  ];
}

/**
 * Settles with `work`, or rejects with the signal's reason as soon as `halt` aborts.
 *
 * @internal
 */
export function until<T>(work: Promise<T>, halt: AbortSignal): Promise<T> {
  return new Promise((resolve, reject) => {
    const stop = () => reject(halt.reason);
    const settle = (finish: () => void) => {
      halt.removeEventListener("abort", stop);
      finish();
    };
    if (halt.aborted) {
      stop();
    } else {
      halt.addEventListener("abort", stop, { once: true });
    }
    work.then(
      (value) => settle(() => resolve(value)),
      (error) => settle(() => reject(error)),
    );
  });
}

/**
 * An async generator that can be stopped while it waits.
 *
 * `start` receives a signal that aborts when the consumer calls `return()` or when `signal` aborts,
 * and must wait only through `until(work, halt)`. `return()` then resolves a pending `next()` as
 * done, and `signal` rejects it with its reason; both run the generator's `finally` blocks at once.
 *
 * @internal
 */
export class LiveStream<T> implements AsyncGenerator<T, void, undefined> {
  readonly #halt = new AbortController();
  readonly #items: AsyncGenerator<T, void, undefined>;
  readonly #signal: AbortSignal | null;
  #onAbort = () => this.#abort();
  #reading = 0;
  #started = false;
  #done = false;
  #released: Promise<unknown> | null = null;

  constructor(
    signal: AbortSignal | null | undefined,
    start: (halt: AbortSignal) => AsyncGenerator<T, void, undefined>,
  ) {
    this.#signal = signal ?? null;
    this.#items = start(this.#halt.signal);
  }

  async next(): Promise<IteratorResult<T, void>> {
    if (this.#done) {
      return { done: true, value: undefined };
    }
    if (!this.#started) {
      this.#started = true;
      this.#onAbort = AsyncResource.bind(this.#onAbort);
      this.#signal?.addEventListener("abort", this.#onAbort, { once: true });
    }
    if (this.#signal?.aborted) {
      return this.#fail(this.#signal.reason);
    }
    this.#reading += 1;
    try {
      const item = await this.#items.next();
      if (this.#signal?.aborted && !item.done) {
        return await this.#fail(this.#signal.reason);
      }
      if (item.done) {
        this.#finish();
      }
      return item;
    } catch (error) {
      this.#finish();
      if (error === STREAM_CLOSED) {
        return { done: true, value: undefined };
      }
      throw error;
    } finally {
      this.#reading -= 1;
    }
  }

  async return(): Promise<IteratorResult<T, void>> {
    this.#finish();
    await this.#release(STREAM_CLOSED);
    return { done: true, value: undefined };
  }

  async throw(error: unknown): Promise<IteratorResult<T, void>> {
    await this.return();
    throw error;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.return();
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  #abort(): void {
    if (this.#reading > 0) {
      this.#halt.abort(this.#signal?.reason);
    } else {
      void this.#release(this.#signal?.reason);
    }
  }

  #release(reason: unknown): Promise<unknown> {
    this.#halt.abort(reason);
    this.#released ??= this.#items.return().catch(() => undefined);
    return this.#released;
  }

  #finish(): void {
    this.#done = true;
    this.#signal?.removeEventListener("abort", this.#onAbort);
  }

  async #fail(reason: unknown): Promise<never> {
    this.#finish();
    await this.#release(reason);
    throw reason;
  }
}

const LOCAL_NAMES: OptionNames<LocalOptions> = {
  socket: true,
  borrildBin: true,
  otelFile: true,
  hostId: true,
  rpcTimeoutMs: true,
  streamIdleTimeoutMs: true,
  orderedRequests: true,
  sandbox: true,
  daemonArgs: true,
  profile: true,
  codingSecretPaths: true,
  logger: true,
};
const CONNECT_UDS_NAMES: OptionNames<ConnectUdsOptions> = {
  hostId: true,
  role: true,
  takeover: true,
  pool: true,
  orderedRequests: true,
  rpcTimeoutMs: true,
  streamIdleTimeoutMs: true,
  autoReconnect: true,
  maxReconnectAttempts: true,
  reconnectTimeoutMs: true,
  label: true,
  trustedDaemonUid: true,
  scope: true,
  logger: true,
};
const CONNECT_TCP_NAMES: OptionNames<ConnectTcpOptions> = {
  authToken: true,
  tlsCaFile: true,
  tlsServerName: true,
  hostId: true,
  role: true,
  takeover: true,
  pool: true,
  orderedRequests: true,
  rpcTimeoutMs: true,
  streamIdleTimeoutMs: true,
  autoReconnect: true,
  maxReconnectAttempts: true,
  reconnectTimeoutMs: true,
  label: true,
  scope: true,
  logger: true,
};
const ATTACH_NAMES: OptionNames<AttachOptions> = {
  readOnly: true,
  label: true,
  rpcTimeoutMs: true,
  logger: true,
};

const PAGE_NAMES: OptionNames<PageOptions> = { afterSeq: true, limit: true };
const ROUTING_NAMES: OptionNames<TurnRouting> = {
  subscribeDeltas: true,
  streamId: true,
  deliver: true,
};
const EXTRAS_NAMES: OptionNames<MessageExtras> = { attachments: true, hostTruth: true };
const TURN_STREAM_NAMES: OptionNames<TurnStreamOptions> = {
  signal: true,
  subscribeDeltas: true,
  idleTimeoutMs: true,
};

const CLIENT_METHODS: MethodOptionNames<
  Omit<BorrilClient, Exclude<keyof BorrilConnection, "subscribe"> | `_${string}`>
> = {
  registryList: { include: true },
  listInstances: {
    templateId: true,
    lifecycle: true,
    residentOnly: true,
    limit: true,
    offset: true,
    key: true,
  },
  instanceHistory: PAGE_NAMES,
  queryTraces: {
    instanceId: true,
    rootTurnId: true,
    turnId: true,
    eventType: true,
    sinceMs: true,
    untilMs: true,
    afterId: true,
    limit: true,
  },
  metricsSummary: {
    instanceId: true,
    templateId: true,
    rootTurnId: true,
    sinceMs: true,
    untilMs: true,
    groupBy: true,
  },
  getArtifact: { byteOffset: true, maxBytes: true },
  listArtifacts: { turnId: true, limit: true },
  dispatch: { ...ROUTING_NAMES, ...EXTRAS_NAMES, idempotencyKey: true },
  dispatchLine: { ...ROUTING_NAMES, idempotencyKey: true },
  commandList: { templateId: true, instanceId: true },
  undo: { turns: true },
  restoreFiles: { to: true, dryRun: true, force: true },
  edit: { ...ROUTING_NAMES, ...EXTRAS_NAMES },
  subscribe: {
    afterSeq: true,
    turnId: true,
    subscribeDeltas: true,
    untilTerminal: true,
    streamId: true,
  },
  watch: { signal: true },
  subscribeStream: {
    afterSeq: true,
    turnId: true,
    subscribeDeltas: true,
    untilTerminal: true,
    signal: true,
    idleTimeoutMs: true,
    snapshot: true,
  },
  dispatchStream: { ...TURN_STREAM_NAMES, ...EXTRAS_NAMES, idempotencyKey: true },
  waitTurn: { afterSeq: true, pollIntervalMs: true, timeoutMs: true },
  cancel: { scope: true, turnId: true },
  resume: { ...ROUTING_NAMES, idempotencyKey: true },
  resumeStream: TURN_STREAM_NAMES,
  eventsSince: PAGE_NAMES,
  scheduleCreate: { at: true, delay: true, every: true, portId: true },
  clientTokenIssue: { allow: true, show: true, ttl: true, principal: true, hostTruth: true },
  subagentResume: { timeoutMs: true, message: true },
  subagentAnswer: { timeoutMs: true },
  setTemplatePermissionMode: { judgeModel: true },
  addPermissionRule: { scope: true },
  removePermissionRule: { scope: true },
  suggestRule: { interactionId: true },
  switchModel: { confirm: true, effort: true },
  resetModel: { confirm: true },
  instanceCompact: { instructions: true },
  proactiveCheck: { context: true, force: true },
  notebookPut: { pinned: true, expectedRev: true },
  notebookList: { prefix: true },
  vaultRecall: { limit: true },
};

function checkOptions(method: keyof typeof CLIENT_METHODS, options: unknown): void {
  refuseUnknownOptions(`BorrilClient.${method}`, options, CLIENT_METHODS[method]);
}

const AsyncFunction = (async () => undefined).constructor;
const STREAM_METHODS: ReadonlySet<PropertyKey> = new Set([
  "watch",
  "subscribeStream",
  "dispatchStream",
  "resumeStream",
  "_consumeStream",
]);

function streamActingAs<T>(
  items: AsyncGenerator<T, void, undefined>,
  principal: string,
): AsyncGenerator<T, void, undefined> {
  const acting = <R>(work: () => R): R => principalStorage.run(principal, work);
  return {
    next: () => acting(() => items.next()),
    return: () => acting(() => items.return()),
    throw: (error) => acting(() => items.throw(error)),
    [Symbol.asyncDispose]: async () => {
      await acting(() => items.return());
    },
    [Symbol.asyncIterator]() {
      return this;
    },
  };
}

/**
 * A connection to a `borrild` daemon.
 *
 * Most applications use `Agent`, which starts or shares a client and registers its agent. Use
 * `BorrilClient` directly to register providers, templates, tools, gates and hooks, dispatch
 * turns, subscribe to events and inspect what the daemon stores. Create one with
 * {@link BorrilClient.local} for a private daemon, {@link BorrilClient.connectUds} or
 * {@link attach} for a running one, or construct it with a socket path, then call `connect()`.
 *
 * An options object with a name that does not exist, such as a misspelled one, is refused with a
 * `TypeError` before anything is sent.
 *
 * @example
 * ```ts
 * const client = BorrilClient.local();
 * await client.connect();
 * try {
 *   const stats = await client.daemonStats();
 *   console.log(stats.version);
 * } finally {
 *   await client.close();
 * }
 * ```
 */
export class BorrilClient extends BorrilConnection {
  /**
   * Creates a client that starts its own `borrild` when it connects.
   *
   * @param db SQLite path for the daemon, or `":memory:"`.
   * @param options The daemon's settings.
   * @returns A client that is not connected yet.
   * @throws {TypeError} `sandbox` is not a `Sandbox`, or `daemonArgs` or `codingSecretPaths` is
   *   not an array of strings.
   * @throws {BorrilValueError} `profile` names no profile, or `codingSecretPaths` holds an empty
   *   pattern.
   * @throws {BorrilNotFoundError} No `borrild` binary was found.
   */
  static local(db: string | URL = ":memory:", options: LocalOptions = {}): BorrilClient {
    refuseUnknownOptions("BorrilClient.local", options, LOCAL_NAMES);
    const args = daemonArgs(
      options.sandbox,
      options.daemonArgs ?? [],
      options.codingSecretPaths ?? [],
    );
    if (options.profile !== undefined && options.profile !== null) {
      args.unshift("--profile", member<Profile>(Profile, "Profile", options.profile));
    }
    const client = new BorrilClient({
      socket: options.socket,
      hostId: options.hostId,
      role: "host",
      rpcTimeoutMs: options.rpcTimeoutMs,
      streamIdleTimeoutMs: options.streamIdleTimeoutMs,
      orderedRequests: options.orderedRequests,
      autoReconnect: false,
      logger: options.logger,
    });
    client._managed = {
      stdio: options.socket === undefined || options.socket === null,
      db: pathString(db),
      bin: _findBorrildBin(options.borrildBin),
      otelFile:
        options.otelFile === undefined || options.otelFile === null
          ? null
          : pathString(options.otelFile),
      args,
    };
    return client;
  }

  /**
   * Creates a client that connects to a running `borrild` Unix socket.
   *
   * The client is not connected until `connect()`. With `socketPath` left out it uses
   * `BORRIL_SOCKET`, else `$XDG_RUNTIME_DIR/borril.sock`, else `/run/user/<uid>/borril.sock`,
   * and on macOS `/tmp/borril-<uid>/borril.sock`.
   *
   * @param socketPath The daemon's Unix socket path, or `null` for the default socket.
   * @param options The connection's settings.
   * @returns A client that is not connected yet. `connect()` rejects with a
   *   {@link BorrilPermissionError} when the socket belongs to a uid other than the trusted one,
   *   and with a {@link BorrilError} when no socket path was given and no default one is found.
   */
  static connectUds(
    socketPath: string | URL | null = null,
    options: ConnectUdsOptions = {},
  ): BorrilClient {
    refuseUnknownOptions("BorrilClient.connectUds", options, CONNECT_UDS_NAMES);
    return new BorrilClient({
      ...options,
      socket: socketPath,
      autoReconnect: options.autoReconnect ?? true,
    });
  }

  /**
   * Creates a client that connects to a `borrild` TCP listener.
   *
   * The daemon must run with `--listen`. The client is not connected until `connect()`. It
   * verifies the daemon's certificate and name, then sends `authToken` in its handshake, again on
   * every reconnect. Roles and `scope` work as on the Unix socket.
   *
   * @param address `HOST:PORT` or `tls://HOST:PORT` for TLS, or `tcp://HOST:PORT` for plaintext to
   *   a loopback address, for a daemon started with `--listen-plaintext`.
   * @param options The connection's settings. `authToken` defaults to `BORRIL_AUTH_TOKEN`, and
   *   `tlsCaFile` to the system's authorities.
   * @returns A client that is not connected yet. `connect()` rejects with a
   *   {@link BorrilRpcError} of code `-32004` when the daemon refuses the token, and with a
   *   {@link BorrilError} when the daemon's certificate is not trusted or does not name the host.
   * @throws {BorrilValueError} `address` is not `HOST:PORT`, or asks for plaintext to an address
   *   that is not loopback.
   * @example
   * ```ts
   * const client = BorrilClient.connectTcp("borrild:7443", {
   *   role: "client",
   *   tlsCaFile: "/run/secrets/ca.pem",
   * });
   * ```
   */
  static connectTcp(address: string, options: ConnectTcpOptions = {}): BorrilClient {
    refuseUnknownOptions("BorrilClient.connectTcp", options, CONNECT_TCP_NAMES);
    return new BorrilClient({
      ...options,
      address,
      autoReconnect: options.autoReconnect ?? true,
    });
  }

  /**
   * Returns a view of this client whose requests act for `principal`.
   *
   * The view shares this connection. Every request made through it carries `principal`, the end
   * user a backend acts for, and the daemon stores it with the messages and answers it sends and
   * shows it in events and history.
   *
   * @param principal The end user, a non-empty string of at most 256 characters with no control
   *   characters.
   * @returns A view with the same methods as this client.
   * @throws {BorrilValueError} `principal` is empty, too long or holds a control character.
   *
   * @example
   * ```ts
   * const turnId = await client
   *   .actingAs("alice@example.com")
   *   .dispatch("support:team-1", "chat", { message: "Where is my order?" });
   * ```
   */
  actingAs(principal: string): BorrilClient {
    if (
      typeof principal !== "string" ||
      principal === "" ||
      [...principal].length > MAX_PRINCIPAL_CHARS ||
      /\p{Cc}/u.test(principal)
    ) {
      throw new BorrilValueError(
        `principal must be a non-empty string of at most ${MAX_PRINCIPAL_CHARS} characters with no control characters`,
      );
    }
    return new Proxy<BorrilClient>(this, {
      get(client, name) {
        const target: unknown = Reflect.get(client, name, client);
        if (typeof target !== "function" || name === "constructor") {
          return target;
        }
        if (STREAM_METHODS.has(name)) {
          return (...args: unknown[]) => streamActingAs(target.apply(client, args), principal);
        }
        if (target instanceof AsyncFunction) {
          return (...args: unknown[]) =>
            principalStorage.run(principal, () => target.apply(client, args));
        }
        return target.bind(client);
      },
    });
  }

  /**
   * Returns runtime statistics of the connected daemon.
   *
   * @returns The daemon's version, load and limits.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async daemonStats(): Promise<DaemonStats> {
    return daemonStats(await this._rpc("daemon.stats", {}));
  }

  /**
   * Lists what the connected daemon has registered.
   *
   * @param options.include The sections to return. Left out, every section but `catalog`, the
   *   providers of the model catalog.
   * @returns The sections, each a list of entries.
   * @throws {BorrilRpcError} The daemon rejected the request, for example an unknown section.
   */
  async registryList(
    options: { include?: readonly RegistrySection[] | null } = {},
  ): Promise<RegistryListing> {
    checkOptions("registryList", options);
    const params: Wire = {};
    setGiven(params, "include", options.include);
    return registryListing(await this._rpc("registry.list", params));
  }

  /**
   * Lists stored sessions, most recently active first.
   *
   * A scoped connection lists only the sessions in its scope.
   *
   * @param options Filters and paging.
   * @returns Each session's state, as `inspect` reports it in `instance`.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async listInstances(options: ListInstancesOptions = {}): Promise<InstanceState[]> {
    checkOptions("listInstances", options);
    const params: Wire = {
      resident_only: options.residentOnly ?? false,
      limit: options.limit ?? 100,
      offset: options.offset ?? 0,
    };
    setGiven(params, "template_id", options.templateId);
    setGiven(params, "lifecycle", options.lifecycle);
    setGiven(params, "key", options.key);
    const reply = await this._rpc("instance.list", params);
    return objects(reply, "instances").map((instance) => InstanceState.fromWire(instance));
  }

  /**
   * Returns a session's stored history entries after a position.
   *
   * Clients and observers receive user messages and steers with credentials masked.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Paging.
   * @returns The entries and the position to read the next page after.
   * @throws {BorrilRpcError} The daemon rejected the request, for example an invalid instance id.
   */
  async instanceHistory(instanceId: string, options: PageOptions = {}): Promise<HistoryPage> {
    checkOptions("instanceHistory", options);
    return HistoryPage.fromWire(
      await this._rpc("instance.history", {
        instance_id: instanceId,
        after_seq: options.afterSeq ?? 0,
        limit: options.limit ?? 100,
      }),
    );
  }

  /**
   * Queries stored model-call traces.
   *
   * @param filter Which traces to return, and paging.
   * @returns A page of traces with their models, token counts, cost and latency.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async queryTraces(filter: TraceFilter = {}): Promise<TracePage> {
    checkOptions("queryTraces", filter);
    const params: Wire = { limit: filter.limit ?? 100 };
    setGiven(params, "instance_id", filter.instanceId);
    setGiven(params, "root_turn_id", filter.rootTurnId);
    setGiven(params, "turn_id", filter.turnId);
    setGiven(params, "event_type", filter.eventType);
    setGiven(params, "since_ms", filter.sinceMs);
    setGiven(params, "until_ms", filter.untilMs);
    setGiven(params, "after_id", filter.afterId);
    const reply = await this._rpc("trace.query", params);
    return {
      traces: objects(reply, "traces").map(traceRecord),
      nextAfterId: numberOrNull(reply, "next_after_id"),
    };
  }

  /**
   * Summarizes model usage and cost from stored traces.
   *
   * @param filter Which usage to count, and how to group it.
   * @returns Totals, and the same totals per key in `groups` when `groupBy` is set.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async metricsSummary(filter: MetricsFilter = {}): Promise<MetricsSummary> {
    checkOptions("metricsSummary", filter);
    const params: Wire = {};
    setGiven(params, "instance_id", filter.instanceId);
    setGiven(params, "template_id", filter.templateId);
    setGiven(params, "root_turn_id", filter.rootTurnId);
    setGiven(params, "since_ms", filter.sinceMs);
    setGiven(params, "until_ms", filter.untilMs);
    setGiven(params, "group_by", filter.groupBy);
    const reply = await this._rpc("metrics.summary", params);
    return {
      ...metricsTotals(reply),
      groups: objects(reply, "groups").map((group) => ({
        key: string(group, "key"),
        ...metricsTotals(group),
      })),
    };
  }

  /**
   * Returns one stored artifact, or a byte range of its content.
   *
   * @param artifactId Id of the artifact.
   * @param options The range to return.
   * @returns The artifact, or `{ found: false, artifact: null }` when there is none.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async getArtifact(artifactId: string, options: GetArtifactOptions = {}): Promise<ArtifactLookup> {
    checkOptions("getArtifact", options);
    const reply = await this._rpc("artifact.get", {
      artifact_id: artifactId,
      byte_offset: options.byteOffset ?? 0,
      max_bytes: options.maxBytes ?? 1024 * 1024,
    });
    return {
      found: reply.found === true,
      artifact: isObject(reply.artifact) ? artifact(reply.artifact) : null,
    };
  }

  /**
   * Lists the artifacts stored for a session.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Filters.
   * @returns The artifacts without their content.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async listArtifacts(
    instanceId: string,
    options: ListArtifactsOptions = {},
  ): Promise<ArtifactSummary[]> {
    checkOptions("listArtifacts", options);
    const params: Wire = { instance_id: instanceId, limit: options.limit ?? 100 };
    setGiven(params, "turn_id", options.turnId);
    return objects(await this._rpc("artifact.list", params), "artifacts").map(artifactSummary);
  }

  /**
   * Loads a session into memory ahead of its first message.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns The daemon's reply, with `status` set to `"ready"`.
   * @throws {BorrilRpcError} The instance id is invalid or the session could not be loaded.
   */
  async prewarm(instanceId: string): Promise<PrewarmResult> {
    const reply = await this._rpc("instance.prewarm", { instance_id: instanceId });
    return { status: string(reply, "status") };
  }

  /**
   * Queues a message for a session's input port and returns its turn id.
   *
   * The turn runs on its own; follow its events with a subscription, `dispatchStream` or
   * `waitTurn`.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param port The template's input port.
   * @param payload The message or structured input, sent as it is.
   * @param options Attachments, deduplication and where the turn's events go.
   * @returns The new turn's id.
   * @throws {BorrilRpcError} The daemon rejected the dispatch, for example an invalid instance id,
   *   a conflicting idempotency key or a session being deleted.
   * @throws {BorrilDailyLimitError} The user reached their daily spend cap.
   */
  async dispatch(
    instanceId: string,
    port: string,
    payload: unknown,
    options: DispatchOptions = {},
  ): Promise<string> {
    checkOptions("dispatch", options);
    const params: Wire = {
      instance_id: instanceId,
      port_id: port,
      payload,
      subscribe_deltas: options.subscribeDeltas ?? true,
    };
    routeTurnEvents(params, options);
    addMessageExtras(params, options);
    setGiven(params, "idempotency_key", options.idempotencyKey);
    return string(await this._rpc("instance.dispatch", params), "turn_id");
  }

  /**
   * Sends a line a user typed, running it as a command if it is one.
   *
   * Only lines sent this way are read as commands. Text that reaches the session any other way,
   * such as a plain dispatch, a scheduled wake or a tool result, is never a command, even when it
   * starts with `/`.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param port The template's input port.
   * @param text The line as the user typed it.
   * @param options Deduplication and where the turn's events go.
   * @returns `turnId` when the line started a turn, or `command` when it ran a session, handler or
   *   UI command. The other one is `null`.
   * @throws {BorrilRpcError} The line names an unknown command, chains a command that must stand
   *   alone, or its arguments are invalid.
   */
  async dispatchLine(
    instanceId: string,
    port: string,
    text: string,
    options: DispatchLineOptions = {},
  ): Promise<LineResult> {
    checkOptions("dispatchLine", options);
    const params: Wire = {
      instance_id: instanceId,
      port_id: port,
      payload: { message: text },
      subscribe_deltas: options.subscribeDeltas ?? true,
      parse_commands: true,
    };
    routeTurnEvents(params, options);
    setGiven(params, "idempotency_key", options.idempotencyKey);
    const reply = await this._rpc("instance.dispatch", params, { timeoutMs: null });
    return {
      turnId: stringOrNull(reply, "turn_id"),
      command: isObject(reply.command) ? commandResult(reply.command) : null,
      queuedPosition: numberOrNull(reply, "queued_position"),
      deduplicated: reply.deduplicated === true,
    };
  }

  /**
   * Lists the slash commands of a template or of a session's template.
   *
   * @param options The template or the session. With both, the template is used.
   * @returns Every command, sorted by name, built-ins and skills included.
   * @throws {BorrilRpcError} Neither was given, or the template is not registered.
   */
  async commandList(options: CommandListOptions = {}): Promise<CommandInfo[]> {
    checkOptions("commandList", options);
    const params: Wire = {};
    setGiven(params, "template_id", options.templateId);
    setGiven(params, "instance_id", options.instanceId);
    return objects(await this._rpc("command.list", params), "commands").map(commandInfo);
  }

  /**
   * Runs a session, handler or UI command by name.
   *
   * Prompt and skill commands start a turn, so send them with `dispatchLine` instead.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param name Command name without the `/`.
   * @param args Arguments matching the command's `argsSchema`, sent as they are.
   * @returns The command's result.
   * @throws {BorrilRpcError} The command is unknown, starts a turn, or its arguments are invalid.
   */
  async commandInvoke(instanceId: string, name: string, args?: unknown): Promise<CommandResult> {
    const params: Wire = { instance_id: instanceId, name };
    setGiven(params, "args", args);
    return commandResult(await this._rpc("command.invoke", params, { timeoutMs: null }));
  }

  /**
   * Takes back the last turns of a session.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options How many turns to take back.
   * @returns What was hidden, with the side effects that stay.
   * @throws {BorrilRpcError} The turns cannot be undone now.
   */
  async undo(instanceId: string, options: UndoOptions = {}): Promise<UndoReport> {
    checkOptions("undo", options);
    return undoReport(
      await this._rpc("instance.undo", { instance_id: instanceId, turns: options.turns ?? 1 }),
    );
  }

  /**
   * Brings back the turns the last undo took back.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns What was shown again, as `undo` reports it.
   * @throws {BorrilRpcError} There is nothing to redo, or the session is busy.
   */
  async redo(instanceId: string): Promise<UndoReport> {
    return undoReport(await this._rpc("instance.redo", { instance_id: instanceId }));
  }

  /**
   * Lists the turns of a session whose files can be restored, oldest first.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns The checkpoints.
   * @throws {BorrilRpcError} The agent keeps no file checkpoints, or they can't work here.
   *   `data.checkpoint` is `"unavailable"`.
   */
  async checkpoints(instanceId: string): Promise<Checkpoint[]> {
    const reply = await this._rpc("instance.checkpoints", { instance_id: instanceId });
    return objects(reply, "checkpoints").map(checkpoint);
  }

  /**
   * Puts a session's project files back to a checkpoint.
   *
   * Undo, redo and edit move only the conversation. Call this afterwards, once the user agrees, to
   * make the files match. Files the agent did not create are never deleted.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options The checkpoint, a dry run, and conflicts to override.
   * @returns What changed, or would change.
   * @throws {BorrilRpcError} A turn is running (`data.checkpoint` is `"busy"`), the target has no
   *   checkpoint (`"not_found"`), or checkpoints are unavailable (`"unavailable"`).
   */
  async restoreFiles(instanceId: string, options: RestoreFilesOptions = {}): Promise<RestorePlan> {
    checkOptions("restoreFiles", options);
    const params: Wire = { instance_id: instanceId, dry_run: options.dryRun ?? false };
    if (options.to) {
      params.to = { turn_id: options.to.turnId, side: options.to.side };
    }
    if (options.force && options.force.length > 0) {
      params.force = [...options.force];
    }
    return restorePlan(await this._rpc("instance.restore_files", params));
  }

  /**
   * Replaces the user message of an earlier turn and starts the new turn.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param turnId The turn whose user message is replaced.
   * @param port Port of the new message.
   * @param payload The new message, sent as it is.
   * @param options Attachments and where the new turn's events go.
   * @returns The new turn and what the edit hid.
   * @throws {BorrilRpcError} The turn cannot be edited now.
   */
  async edit(
    instanceId: string,
    turnId: string,
    port: string,
    payload: unknown,
    options: EditTurnOptions = {},
  ): Promise<EditResult> {
    checkOptions("edit", options);
    const params: Wire = {
      instance_id: instanceId,
      turn_id: turnId,
      port_id: port,
      payload,
      subscribe_deltas: options.subscribeDeltas ?? true,
    };
    routeTurnEvents(params, options);
    addMessageExtras(params, options);
    const reply = await this._rpc("instance.edit", params);
    return { turnId: string(reply, "turn_id"), undone: undoReport(object(reply, "undone")) };
  }

  /**
   * Subscribes to a session's events on the connected daemon.
   *
   * Creates a daemon subscription whose events are forwarded on this connection, optionally tagged
   * with `streamId`; call `unsubscribe` with the returned `subscriptionId` when done. Most callers
   * want `subscribeStream`, which does both.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Which events to forward.
   * @returns The subscription, with the running turn's state, tool and text, if one runs.
   * @throws {BorrilRpcError} The daemon rejected the subscription. See `eventsSince` for expired
   *   and invalid cursor codes.
   */
  async subscribe(instanceId: string, options: SubscribeOptions = {}): Promise<Subscription> {
    checkOptions("subscribe", options);
    const params: Wire = {
      instance_id: instanceId,
      after_seq: options.afterSeq ?? 0,
      subscribe_deltas: options.subscribeDeltas ?? true,
      until_terminal: options.untilTerminal ?? false,
    };
    setGiven(params, "turn_id", options.turnId);
    setGiven(params, "stream_id", options.streamId);
    return subscription(await this._rpc("instance.subscribe", params));
  }

  /**
   * Follows every event of a session, whatever started the work.
   *
   * Turns started by any client, scheduled and proactive turns, compaction, answers to approvals
   * and permission mode changes all arrive, as the runtime's events with a `type` such as
   * `"message_delta"` or `"interaction_answered"`.
   *
   * @param instanceId The session to follow, as `templateId:key`.
   * @param options `signal` ends the stream.
   * @returns A {@link WatchEvent} for each live update, until the connection closes or you leave
   *   the loop.
   * @throws {BorrilRpcError} The daemon refused, for example because the instance id is malformed.
   *
   * @example
   * ```ts
   * for await (const event of client.watch("support:alice")) {
   *   console.log(event.type, event.turnId);
   * }
   * ```
   */
  watch(
    instanceId: string,
    options: AbortOptions = {},
  ): AsyncGenerator<WatchEvent, void, undefined> {
    checkOptions("watch", options);
    return new LiveStream(options.signal, (halt) => this.#watch(instanceId, halt));
  }

  async *#watch(
    instanceId: string,
    halt: AbortSignal,
  ): AsyncGenerator<WatchEvent, void, undefined> {
    const slot = new WatchSlot();
    const updates = new QueueReader(slot.queue, halt);
    const watching = this._watches.get(instanceId);
    if (watching) {
      watching.push(slot);
    } else {
      this._watches.set(instanceId, [slot]);
    }
    try {
      const request = this._rpc("instance.watch", { instance_id: instanceId });
      const reply = await until(request, halt).catch((error) => {
        this.#dropLate(request, (late) => stringOrNull(late, "watch_id"), halt);
        throw error;
      });
      slot.watchId = stringOrNull(reply, "watch_id");
      while (true) {
        const event = await updates.next();
        if (event instanceof StreamClosed) {
          slot.watchId = null;
          return;
        }
        yield WatchEvent.fromWire(event);
      }
    } finally {
      updates.close();
      const slots = this._watches.get(instanceId);
      const position = slots?.indexOf(slot) ?? -1;
      if (slots && position >= 0) {
        slots.splice(position, 1);
        if (slots.length === 0) {
          this._watches.delete(instanceId);
        }
      }
      if (slot.watchId !== null && !this._closing) {
        await this.unsubscribe(slot.watchId).catch(() => undefined);
      }
    }
  }

  #dropLate<T>(request: Promise<T>, idOf: (reply: T) => string | null, halt: AbortSignal): void {
    if (!halt.aborted) {
      return;
    }
    request
      .then(async (reply) => {
        const id = idOf(reply);
        if (id !== null && !this._closing) {
          await this.unsubscribe(id);
        }
      })
      .catch(() => undefined);
  }

  /**
   * Cancels a subscription created by `subscribe`.
   *
   * @param subscriptionId The id `subscribe` returned.
   * @returns `removed` is `false` when no subscription with that id belongs to this connection.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async unsubscribe(subscriptionId: string): Promise<UnsubscribeResult> {
    const reply = await this._rpc("instance.unsubscribe", { subscription_id: subscriptionId });
    return { ok: reply.ok === true, removed: reply.removed === true };
  }

  /**
   * Yields a session's stored and live events, oldest first.
   *
   * Most hosts want `Agent.onReply` instead, which delivers the replies of turns the host did not
   * start. Leaving the loop, or aborting `signal`, removes the subscription.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Which events to yield, and how long to wait for them.
   * @returns The events.
   * @throws {BorrilRpcError} The daemon refused the cursor, as `subscribe` describes, also when
   *   resubscribing after a reconnect, for example because the session was deleted meanwhile.
   * @throws {BorrilTimeoutError} The subscription was idle for `idleTimeoutMs`.
   * @throws {BorrilConnectionLost} The connection closed and could not be restored.
   *
   * @example
   * ```ts
   * for await (const event of client.subscribeStream("support:alice", { untilTerminal: true })) {
   *   if (event.textDelta !== null) process.stdout.write(event.textDelta);
   * }
   * ```
   */
  subscribeStream(
    instanceId: string,
    options: SubscribeStreamOptions = {},
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    checkOptions("subscribeStream", options);
    return new LiveStream(options.signal, (halt) =>
      this.#subscribeStream(instanceId, options, halt),
    );
  }

  async *#subscribeStream(
    instanceId: string,
    options: SubscribeStreamOptions,
    halt: AbortSignal,
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    const turnId = options.turnId ?? null;
    const untilTerminal = options.untilTerminal ?? false;
    const filter = {
      afterSeq: options.afterSeq ?? 0,
      turnId,
      subscribeDeltas: options.subscribeDeltas ?? true,
      untilTerminal,
    };
    const snapshot = options.snapshot ?? false;
    const slot = new SubscriberSlot({ ...filter, snapshot, limit: this.streamQueueSize });
    this._subscribeSlot(instanceId, slot);
    const waitsForTurns = turnId === null && !untilTerminal;
    const idleTimeoutMs =
      options.idleTimeoutMs ?? (waitsForTurns ? null : this.streamIdleTimeoutMs);
    try {
      const request = this.subscribe(instanceId, { ...filter, streamId: slot.streamId });
      const reply = await until(request, halt).catch((error) => {
        this.#dropLate(request, (late) => late.subscriptionId, halt);
        throw error;
      });
      slot.subscriptionId ??= reply.subscriptionId;
      let shown = snapshotEvent(instanceId, reply.raw);
      if (snapshot) {
        yield shown;
      }
      const events = this._consumeStream(slot, instanceId, {
        idleTimeoutMs,
        closeMessage: "connection closed before stream completed",
        signal: halt,
      });
      for await (const event of events) {
        if (event.type === "instance.subscribed") {
          shown = event;
        } else if (snapshot && alreadyShown(event, shown)) {
          continue;
        }
        yield event;
      }
    } finally {
      await this._teardownSlot(instanceId, slot);
    }
  }

  /** @internal */
  _consumeStream(
    slot: SubscriberSlot,
    instanceId: string,
    options: {
      idleTimeoutMs: number | null;
      closeMessage: string;
      signal?: AbortSignal | null;
    },
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    return new LiveStream(options.signal, (halt) =>
      this.#consumeStream(slot, instanceId, options, halt),
    );
  }

  async *#consumeStream(
    slot: SubscriberSlot,
    instanceId: string,
    options: { idleTimeoutMs: number | null; closeMessage: string },
    halt: AbortSignal,
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    const events = new QueueReader(slot.queue, halt, options.idleTimeoutMs);
    try {
      while (true) {
        let item: BorrilEvent | StreamClosed;
        try {
          item = await events.next();
        } catch (error) {
          if (halt.aborted || !(error instanceof BorrilTimeoutError)) {
            throw error;
          }
          if (await until(this._turnInProgress(instanceId, slot.turnId), halt)) {
            continue;
          }
          item = await this.#lateItem(slot, halt, options.idleTimeoutMs, error);
        }
        if (item instanceof StreamClosed) {
          throw item.error ?? new BorrilConnectionLost(options.closeMessage);
        }
        const otherTurn = slot.turnId && item.turnId && item.turnId !== slot.turnId;
        if (otherTurn && item.type !== "instance.subscribed") {
          continue;
        }
        yield item;
        if (slot.untilTerminal && item.isTerminal) {
          return;
        }
      }
    } finally {
      events.close();
    }
  }

  async #lateItem(
    slot: SubscriberSlot,
    halt: AbortSignal,
    idleTimeoutMs: number | null,
    idle: BorrilTimeoutError,
  ): Promise<BorrilEvent | StreamClosed> {
    const graceMs = Math.min(idleTimeoutMs ?? LATE_EVENT_GRACE_MS, LATE_EVENT_GRACE_MS);
    const events = new QueueReader(slot.queue, halt, graceMs);
    try {
      return await events.next();
    } catch (error) {
      throw halt.aborted ? error : idle;
    } finally {
      events.close();
    }
  }

  /**
   * Dispatches a message and yields the events of its turn.
   *
   * Registers a temporary subscription, dispatches and yields each {@link BorrilEvent} of the new
   * turn until a terminal event (`isTerminal`). The subscription is removed when the stream ends,
   * when you leave the loop, or when `signal` aborts; the turn itself keeps running.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param port The template's input port.
   * @param payload The message or structured input, sent as it is.
   * @param options Attachments, deduplication and how long to wait for events.
   * @returns The events of the turn, its terminal event included.
   * @throws {BorrilRpcError} The daemon rejected the dispatch.
   * @throws {BorrilDailyLimitError} The user reached their daily spend cap.
   * @throws {BorrilTimeoutError} The stream was idle and the turn is no longer running or queued.
   * @throws {BorrilConnectionLost} The connection closed before the turn completed.
   *
   * @example
   * ```ts
   * const events = client.dispatchStream("support:alice", "chat", { message: "Hello" });
   * for await (const event of events) {
   *   if (event.textDelta !== null) process.stdout.write(event.textDelta);
   * }
   * ```
   */
  dispatchStream(
    instanceId: string,
    port: string,
    payload: unknown,
    options: DispatchStreamOptions = {},
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    checkOptions("dispatchStream", options);
    return new LiveStream(options.signal, (halt) =>
      this.#turnStream(
        instanceId,
        options,
        "connection closed before turn completed",
        (routing) =>
          this.dispatch(instanceId, port, payload, {
            attachments: options.attachments,
            hostTruth: options.hostTruth,
            idempotencyKey: options.idempotencyKey,
            ...routing,
          }),
        halt,
      ),
    );
  }

  async *#turnStream(
    instanceId: string,
    options: TurnStreamOptions,
    closeMessage: string,
    start: (routing: TurnRouting) => Promise<string>,
    halt: AbortSignal,
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    const subscribeDeltas = options.subscribeDeltas ?? true;
    const slot = new SubscriberSlot({
      limit: this.streamQueueSize,
      subscribeDeltas,
      untilTerminal: true,
    });
    this._subscribeSlot(instanceId, slot);
    try {
      const turnId = await until(start({ subscribeDeltas, streamId: slot.streamId }), halt);
      slot.turnId = turnId || null;
      yield* this._consumeStream(slot, instanceId, {
        idleTimeoutMs: options.idleTimeoutMs ?? this.streamIdleTimeoutMs,
        closeMessage,
        signal: halt,
      });
    } finally {
      await this._teardownSlot(instanceId, slot);
    }
  }

  /**
   * Waits for a turn to finish or suspend by polling its stored events.
   *
   * Polls `eventsSince` from `afterSeq` until it finds a stored `turn.completed`, `turn.failed`,
   * `turn.gate_failed` or `turn.suspended` record for `turnId`.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param turnId The turn to wait for.
   * @param options Where to start, how often to poll and when to give up.
   * @returns The stored record of the turn's terminal or suspension event.
   * @throws {BorrilTimeoutError} No such event was stored within `timeoutMs`.
   * @throws {BorrilRpcError} The daemon rejected a poll request.
   */
  async waitTurn(
    instanceId: string,
    turnId: string,
    options: WaitTurnOptions = {},
  ): Promise<EventRecord> {
    checkOptions("waitTurn", options);
    const deadline = performance.now() + (options.timeoutMs ?? 120_000);
    let cursor = options.afterSeq ?? 0;
    while (true) {
      const page = await this.eventsSince(instanceId, { afterSeq: cursor, limit: 500 });
      for (const record of page.events) {
        cursor = Math.max(cursor, record.eventSeq);
        if (record.turnId === turnId && record.endsTurn) {
          return record;
        }
      }
      if (performance.now() >= deadline) {
        throw new BorrilTimeoutError(`timed out waiting for terminal event on turn '${turnId}'`);
      }
      await sleep(options.pollIntervalMs ?? 200);
    }
  }

  /**
   * Adds a message to a running turn.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param content The message for the model.
   * @returns `applied` is `true` when the model will read the message in the current turn, and
   *   `false` when no turn could take it, such as when none is running or the turn is suspended.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async steer(instanceId: string, content: string): Promise<SteerResult> {
    const reply = await this._rpc("instance.steer", { instance_id: instanceId, content });
    return { action: string(reply, "action"), applied: reply.applied === true };
  }

  /**
   * Cancels a session's running or suspended turn, or a queued one.
   *
   * Also cancels pending host callbacks for the session.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Which turn to cancel, and whether its subagents stop too.
   * @returns Whether a turn was cancelled, and which.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async cancel(instanceId: string, options: CancelTurnOptions = {}): Promise<CancelResult> {
    checkOptions("cancel", options);
    const params: Wire = { instance_id: instanceId, scope: options.scope ?? "tree" };
    setGiven(params, "turn_id", options.turnId);
    return CancelResult.fromWire(await this._rpc("instance.cancel", params));
  }

  /**
   * Answers a suspended interaction and lets the turn continue.
   *
   * The first answer wins and is stored with who gave it. A retry with the winning answer's
   * `idempotencyKey` and the same decision returns its turn again, however long ago it won, so a
   * request whose reply was lost can be sent again safely.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param interactionId The interaction the session is suspended on.
   * @param decision What to do, built with `ResumeDecision.approve()`, `.reject()`, `.edit()`,
   *   `.answer()` or `.approvePlan()`.
   * @param options Deduplication and where the resumed turn's events go.
   * @returns The resumed turn, and whether this was a retry of the winning answer.
   * @throws {BorrilRpcError} The interaction was already answered (`ALREADY_ANSWERED_CODE`, with
   *   the winning answer in `data`), is not pending (`INTERACTION_NOT_PENDING_CODE`), was won with
   *   this `idempotencyKey` and a different decision (`IDEMPOTENCY_CONFLICT_CODE`, with
   *   `idempotency_key` and `turn_id` in `data`), or the decision does not fit it.
   * @throws {BorrilProtocolError} The decision grants a tool for the session and the daemon speaks
   *   a protocol below 0.17.
   */
  async resume(
    instanceId: string,
    interactionId: string,
    decision: ResumeDecision,
    options: ResumeTurnOptions = {},
  ): Promise<ResumeResult> {
    checkOptions("resume", options);
    if (decision.forSession) {
      this._requireProtocol("ResumeDecision.approveForSession", SESSION_GRANT_AND_UTILITY_PROTOCOL);
    }
    const params: Wire = {
      instance_id: instanceId,
      interaction_id: interactionId,
      decision: decision.toWire(),
      subscribe_deltas: options.subscribeDeltas ?? true,
    };
    routeTurnEvents(params, options);
    setGiven(params, "idempotency_key", options.idempotencyKey);
    return ResumeResult.fromWire(await this._rpc("instance.resume", params));
  }

  /**
   * Resumes a suspended turn and yields the events of its resumed turn.
   *
   * Registers a temporary subscription, calls `resume` and yields each {@link BorrilEvent} of the
   * resumed turn until a terminal event. The subscription is removed when the stream ends, when
   * you leave the loop, or when `signal` aborts.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param interactionId The interaction the session is suspended on.
   * @param decision What to do, built with `ResumeDecision.approve()`, `.reject()`, `.edit()`,
   *   `.answer()` or `.approvePlan()`.
   * @param options How long to wait for events.
   * @returns The events of the resumed turn, its terminal event included.
   * @throws {BorrilRpcError} The interaction is unknown or the decision does not fit it.
   * @throws {BorrilTimeoutError} The stream was idle and the turn is no longer running or queued.
   * @throws {BorrilConnectionLost} The connection closed before the turn completed.
   */
  resumeStream(
    instanceId: string,
    interactionId: string,
    decision: ResumeDecision,
    options: TurnStreamOptions = {},
  ): AsyncGenerator<BorrilEvent, void, undefined> {
    checkOptions("resumeStream", options);
    return new LiveStream(options.signal, (halt) =>
      this.#turnStream(
        instanceId,
        options,
        "connection closed before resumed turn completed",
        async (routing) => (await this.resume(instanceId, interactionId, decision, routing)).turnId,
        halt,
      ),
    );
  }

  /**
   * Copies a session's stored state and history into a new session.
   *
   * @param sourceInstanceId Session to copy from, as `templateId:key`.
   * @param targetInstanceId New session, as `templateId:key`; it must not exist yet.
   * @returns The daemon's reply, `{ ok: true }`.
   * @throws {BorrilRpcError} The source is missing, has a running turn or is being deleted, the
   *   target already exists, or an instance id is invalid.
   */
  async fork(sourceInstanceId: string, targetInstanceId: string): Promise<ForkResult> {
    const reply = await this._rpc("instance.fork", {
      source_instance_id: sourceInstanceId,
      target_instance_id: targetInstanceId,
    });
    return { ok: reply.ok === true };
  }

  /**
   * Returns a session's durable events after a position.
   *
   * Durable events include turn endings, suspensions, answers to them, undo and redo, and failed
   * proactive checks.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options Paging.
   * @returns The events, each in the notification vocabulary, with `latestSeq`, the newest stored
   *   position, and `oldestSeq`, the oldest one still stored. Page with `nextCursor`, the last
   *   event's `eventSeq`, not `latestSeq`.
   * @throws {BorrilRpcError} `CURSOR_EXPIRED_CODE` when `afterSeq` points into events that are no
   *   longer stored, `CURSOR_INVALID_CODE` when it is past `latestSeq`, or another refusal.
   */
  async eventsSince(instanceId: string, options: PageOptions = {}): Promise<EventPage> {
    checkOptions("eventsSince", options);
    return EventPage.fromWire(
      await this._rpc("instance.events_since", {
        instance_id: instanceId,
        after_seq: options.afterSeq ?? 0,
        limit: options.limit ?? 100,
      }),
    );
  }

  /**
   * Reads a session's state without loading it into memory.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns Whether anything is stored, the session's state when it is, and how many of its
   *   subagents run now.
   * @throws {BorrilRpcError} The daemon rejected the request, for example an invalid instance id.
   */
  async inspect(instanceId: string): Promise<InstanceInspection> {
    return InstanceInspection.fromWire(
      await this._rpc("instance.inspect", { instance_id: instanceId }),
    );
  }

  /** @internal */
  async _turnInProgress(instanceId: string, turnId: string | null = null): Promise<boolean> {
    try {
      const { instance } = await this.inspect(instanceId);
      if (instance === null) {
        return false;
      }
      if (instance.lifecycle === "suspended" || instance.suspendedInteraction) {
        if (!turnId) {
          return false;
        }
        const page = await this.eventsSince(instanceId, {
          afterSeq: Math.max(instance.latestEventSeq - 1, 0),
          limit: 4,
        });
        const latest = page.events.at(-1);
        if (latest === undefined || latest.turnId === turnId) {
          return false;
        }
      } else if (instance.activeTurn) {
        return true;
      }
      return (
        number(instance.raw, "mailbox_queued") > 0 || number(instance.raw, "mailbox_claimed") > 0
      );
    } catch (error) {
      if (error instanceof BorrilRpcError) {
        return false;
      }
      throw error;
    }
  }

  /**
   * Creates a durable schedule that sends `message` to a session later.
   *
   * @param templateId Template of the target session.
   * @param key Key of the target session.
   * @param message Text, or a JSON payload as passed to `dispatch`.
   * @param options When it fires: `at`, `delay` or `every`.
   * @returns The created schedule.
   * @throws {BorrilValueError} Both `at` and `delay` are given, or none of the three.
   * @throws {BorrilRpcError} The daemon rejected the schedule, for example because the template is
   *   not registered or the interval is under one second.
   *
   * @example
   * ```ts
   * await client.scheduleCreate("coach", "alice", "Ask how the run went.", { delay: "2h" });
   * ```
   */
  async scheduleCreate(
    templateId: string,
    key: string,
    message: unknown,
    options: ScheduleCreateOptions = {},
  ): Promise<Schedule> {
    checkOptions("scheduleCreate", options);
    const params: Wire = {
      template_id: templateId,
      key,
      message: typeof message === "string" ? { message } : message,
      ...scheduleTiming(options.at, options.delay, options.every),
    };
    setGiven(params, "port_id", options.portId);
    return Schedule.fromWire(object(await this._rpc("schedule.create", params), "schedule"));
  }

  /**
   * Lists a session's active schedules, soonest first.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns Active schedules, including wake-ups the agent set itself.
   */
  async scheduleList(templateId: string, key: string): Promise<Schedule[]> {
    const reply = await this._rpc("schedule.list", { template_id: templateId, key });
    return objects(reply, "schedules").map((schedule) => Schedule.fromWire(schedule));
  }

  /**
   * Cancels a session's schedule so it never fires again.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param scheduleId Id of the schedule to cancel.
   * @returns `true` if an active schedule was cancelled, `false` if none matched.
   */
  async scheduleCancel(templateId: string, key: string, scheduleId: string): Promise<boolean> {
    const reply = await this._rpc("schedule.cancel", {
      template_id: templateId,
      key,
      schedule_id: scheduleId,
    });
    return Boolean(reply.cancelled);
  }

  /**
   * Issues a token that lets one user's client reach one session.
   *
   * The daemon stores only a hash of the token, so it can't be read again.
   *
   * @param templateId Template of the session.
   * @param key Key of the session, which doesn't have to exist yet.
   * @param options What the token allows and how long it works.
   * @returns The new token.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   * @throws {BorrilRpcError} The template isn't registered, or an option is out of range.
   *
   * @example
   * ```ts
   * const token = await client.clientTokenIssue("support", "ada", { ttl: "1h" });
   * ```
   */
  async clientTokenIssue(
    templateId: string,
    key: string,
    options: ClientTokenOptions = {},
  ): Promise<ClientToken> {
    checkOptions("clientTokenIssue", options);
    this._requireProtocol("client tokens", CLIENT_TOKEN_PROTOCOL);
    const params = { template_id: templateId, key, ...clientTokenParams(options) };
    return ClientToken.fromWire(await this._rpc("client_token.issue", params));
  }

  /**
   * Lists a session's client tokens that still work, oldest first.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns What each token allows, without the token itself.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   */
  async clientTokenList(templateId: string, key: string): Promise<ClientTokenInfo[]> {
    this._requireProtocol("client tokens", CLIENT_TOKEN_PROTOCOL);
    const reply = await this._rpc("client_token.list", { template_id: templateId, key });
    return objects(reply, "tokens").map((token) => ClientTokenInfo.fromWire(token));
  }

  /**
   * Revokes a session's client tokens, so they stop working at once.
   *
   * A turn that runs already goes on.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param tokenId Id of the one token to revoke. Without it, all of the session's tokens are
   *   revoked.
   * @returns How many working tokens were revoked.
   * @throws {BorrilProtocolError} The daemon is too old for client tokens.
   */
  async clientTokenRevoke(
    templateId: string,
    key: string,
    tokenId: string | null = null,
  ): Promise<number> {
    this._requireProtocol("client tokens", CLIENT_TOKEN_PROTOCOL);
    const params: Wire = { template_id: templateId, key };
    setGiven(params, "token_id", tokenId);
    return number(await this._rpc("client_token.revoke", params), "revoked");
  }

  /**
   * Lists the subagents a session's agent spawned, oldest first.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The session's subagents with their task, status and latest outcome. A subagent whose
   *   run was interrupted is reported as `"stopped"`.
   */
  async subagentList(templateId: string, key: string): Promise<Subagent[]> {
    const reply = await this._rpc("subagent.list", { template_id: templateId, key });
    return objects(reply, "subagents").map((subagent) => Subagent.fromWire(subagent));
  }

  /**
   * Continues one of a session's subagents and waits for the run to end.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param subagentId Id of the subagent.
   * @param options New instructions, and how long to wait.
   * @returns How the run ended.
   * @throws {BorrilRpcError} The session has no such subagent, it is already running, or the
   *   message is too long.
   */
  async subagentResume(
    templateId: string,
    key: string,
    subagentId: string,
    options: SubagentResumeOptions = {},
  ): Promise<SubagentResult> {
    checkOptions("subagentResume", options);
    const params: Wire = { template_id: templateId, key, subagent_id: subagentId };
    setGiven(params, "message", options.message);
    return SubagentResult.fromWire(
      await this._rpc("subagent.resume", params, { timeoutMs: options.timeoutMs ?? null }),
    );
  }

  /**
   * Answers the approval a waiting subagent of a session asks for and waits for its run.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param subagentId Id of the subagent.
   * @param interactionId Id of the approval it waits for.
   * @param decision Whether to approve, edit or reject the call.
   * @param options How long to wait.
   * @returns How the run ended.
   * @throws {BorrilValueError} `decision` grants the tool for the session, which a subagent's
   *   approval can't do.
   * @throws {BorrilRpcError} The session has no such subagent, it isn't waiting for
   *   `interactionId`, or a turn of the session still waits on it.
   */
  async subagentAnswer(
    templateId: string,
    key: string,
    subagentId: string,
    interactionId: string,
    decision: ResumeDecision,
    options: SubagentWaitOptions = {},
  ): Promise<SubagentResult> {
    checkOptions("subagentAnswer", options);
    if (decision.forSession) {
      throw new BorrilValueError("a subagent's approval can't grant a tool for the session");
    }
    return SubagentResult.fromWire(
      await this._rpc(
        "subagent.answer",
        {
          template_id: templateId,
          key,
          subagent_id: subagentId,
          interaction_id: interactionId,
          decision: decision.toWire(),
        },
        { timeoutMs: options.timeoutMs ?? null },
      ),
    );
  }

  /**
   * Stops a running subagent of a session and keeps its work.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param subagentId Id of the subagent.
   * @returns `true` if the subagent was running and has stopped, `false` if it was not running.
   * @throws {BorrilRpcError} The session has no such subagent.
   */
  async subagentStop(templateId: string, key: string, subagentId: string): Promise<boolean> {
    const reply = await this._rpc("subagent.stop", {
      template_id: templateId,
      key,
      subagent_id: subagentId,
    });
    return Boolean(reply.stopped);
  }

  /**
   * Deletes a subagent of a session, its own subagents and all of their work.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param subagentId Id of the subagent.
   * @returns `true` if the subagent was deleted, `false` if the session has no such subagent.
   */
  async subagentDiscard(templateId: string, key: string, subagentId: string): Promise<boolean> {
    const reply = await this._rpc("subagent.discard", {
      template_id: templateId,
      key,
      subagent_id: subagentId,
    });
    return Boolean(reply.discarded);
  }

  /**
   * Sets the time zone that stamps a session's future messages.
   *
   * The zone overrides the template's `TimeSettings.timezone` for this session. Stamps already in
   * the history keep their zone. The session does not need to exist yet.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param timezone IANA time zone such as `Europe/Berlin`, matched without regard to case, or
   *   `null` to fall back to the template's zone.
   * @returns The canonical zone name, or `null` when cleared.
   * @throws {BorrilRpcError} The zone or the template is unknown.
   */
  async setTimezone(
    templateId: string,
    key: string,
    timezone: string | null,
  ): Promise<string | null> {
    const reply = await this._rpc("instance.set_timezone", {
      template_id: templateId,
      key,
      timezone: timezone ?? null,
    });
    return stringOrNull(reply, "timezone");
  }

  /**
   * Sets the permission mode one session runs in.
   *
   * Only the host sets a mode; nothing the model, a tool or another session sends can change it.
   * Undo, redo and edit keep it. The session does not need to exist yet.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param mode The session's mode, or `null` to follow its template.
   * @returns The mode the session's next call is decided in.
   * @throws {BorrilValueError} `mode` is not a permission mode.
   * @throws {BorrilRpcError} The template is unknown or the session is being deleted.
   */
  async setPermissionMode(
    templateId: string,
    key: string,
    mode: PermissionMode | null,
  ): Promise<PermissionMode> {
    const reply = await this._rpc("instance.set_permission_mode", {
      template_id: templateId,
      key,
      mode: mode === null || mode === undefined ? null : permissionMode(mode),
    });
    return permissionMode(reply.mode);
  }

  /**
   * Returns the permission mode a session's next call is decided in.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The session's own mode if the host set one, else its template's.
   */
  async permissionMode(templateId: string, key: string): Promise<PermissionMode> {
    const reply = await this._rpc("instance.permission_mode", { template_id: templateId, key });
    return permissionMode(reply.mode);
  }

  /**
   * Returns the permission mode a template's sessions default to.
   *
   * @param templateId The template.
   * @returns The mode sessions without one of their own are decided in.
   */
  async templatePermissionMode(templateId: string): Promise<PermissionMode> {
    const reply = await this._rpc("template.permission_mode", { template_id: templateId });
    return permissionMode(reply.mode);
  }

  /**
   * Sets the permission mode a template's sessions default to.
   *
   * Loaded sessions pick it up at their next model call. The daemon keeps it in memory: pass
   * `permissionMode` to `upsertTemplate` to have it set again whenever the template is registered.
   *
   * @param templateId The template.
   * @param mode Mode for sessions that have none of their own.
   * @param options The model that judges calls in auto mode.
   * @throws {BorrilValueError} `mode` is not a permission mode.
   * @throws {BorrilRpcError} `judgeModel` is not `provider/model`.
   */
  async setTemplatePermissionMode(
    templateId: string,
    mode: PermissionMode,
    options: TemplatePermissionModeOptions = {},
  ): Promise<void> {
    checkOptions("setTemplatePermissionMode", options);
    await this._rpc("template.set_permission_mode", {
      template_id: templateId,
      mode: permissionMode(mode),
      judge_model: options.judgeModel ?? null,
    });
  }

  /**
   * Adds an allow, ask or deny rule on a tool and its argument.
   *
   * A rule is `TOOL` or `TOOL(PATTERN)`, optionally followed by `=allow` (the default), `=ask` or
   * `=deny`, such as `bash(git status*)`, `edit(src/**)` or `read(~/.ssh/**)=deny`. A deny rule
   * wins wherever it is; otherwise the first rule that matches a call decides it, trying the
   * conversation's rules and then the developer's. Rules are held in memory, never stored. Only
   * the host adds rules; nothing the model, a tool or a message sends can.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param rule The rule.
   * @param options Whether the rule is for this session or for every session in the daemon.
   * @returns Whether the rule was new.
   * @throws {BorrilValueError} `scope` is not a rule scope.
   * @throws {BorrilRpcError} The rule doesn't parse.
   */
  async addPermissionRule(
    templateId: string,
    key: string,
    rule: string,
    options: PermissionRuleOptions = {},
  ): Promise<boolean> {
    checkOptions("addPermissionRule", options);
    const reply = await this._rpc("instance.add_permission_rule", {
      template_id: templateId,
      key,
      scope: ruleScope(options.scope ?? RuleScope.CONVERSATION),
      rule,
    });
    return Boolean(reply.added);
  }

  /**
   * Removes a permission rule.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param rule The rule, as added.
   * @param options Where it was added.
   * @returns Whether the rule was there.
   * @throws {BorrilValueError} `scope` is not a rule scope.
   * @throws {BorrilRpcError} The rule doesn't parse.
   */
  async removePermissionRule(
    templateId: string,
    key: string,
    rule: string,
    options: PermissionRuleOptions = {},
  ): Promise<boolean> {
    checkOptions("removePermissionRule", options);
    const reply = await this._rpc("instance.remove_permission_rule", {
      template_id: templateId,
      key,
      scope: ruleScope(options.scope ?? RuleScope.CONVERSATION),
      rule,
    });
    return Boolean(reply.removed);
  }

  /**
   * Returns the permission rules in effect for a session, in the order they are tried.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The conversation's rules, then the developer's.
   */
  async permissionRules(templateId: string, key: string): Promise<ScopedRule[]> {
    const reply = await this._rpc("instance.permission_rules", { template_id: templateId, key });
    return objects(reply, "rules").map(
      (raw) => new ScopedRule({ scope: ruleScope(raw.scope), rule: string(raw, "rule") }),
    );
  }

  /**
   * Suggests the rule an "always allow" answer to an approval would add.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param toolName The tool the approval is for.
   * @param args The call's arguments, sent as they are.
   * @param options The pending approval.
   * @returns A rule such as `bash(git status *)=allow`, or `null` for a shell command with several
   *   parts or one no prefix rule describes safely.
   */
  async suggestRule(
    templateId: string,
    key: string,
    toolName: string,
    args: unknown,
    options: SuggestRuleOptions = {},
  ): Promise<string | null> {
    checkOptions("suggestRule", options);
    const params: Wire = {
      template_id: templateId,
      key,
      tool_name: toolName,
      args: args ?? null,
    };
    setGiven(params, "interaction_id", options.interactionId);
    return stringOrNull(await this._rpc("instance.suggest_rule", params), "rule");
  }

  /**
   * Returns the model a session runs on and the models it may switch to.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The current model, the agent's own, and the models it allows with their reasoning
   *   efforts and whether they are priced.
   * @throws {BorrilRpcError} The template is unknown.
   */
  async modelStatus(templateId: string, key: string): Promise<ModelStatus> {
    return modelStatus(await this._rpc("instance.model", { template_id: templateId, key }));
  }

  /**
   * Switches a session to another model its agent allows, from its next turn.
   *
   * A running turn finishes on its model first. The choice is stored with the session and survives
   * restarts. Only the host or the user switches models; the model itself cannot. A switch to
   * another model of a conversation whose context reaches `switch_confirm_context_tokens` asks a
   * person first: it throws {@link BorrilConfirmationRequired}, and the same call with `confirm`
   * set goes ahead.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param model `provider/model`, or a model name only one allowed model has.
   * @param options The reasoning effort, and the person's confirmation.
   * @returns The switch, with the context measured against the new model and the uncached prompt
   *   the next turn sends.
   * @throws {BorrilConfirmationRequired} The switch waits for a person to confirm it.
   * @throws {BorrilValueError} `effort` is not a reasoning effort.
   * @throws {BorrilRpcError} The agent does not allow the model or effort, the session is waiting
   *   on an approval, or the person chose to keep the current model.
   */
  async switchModel(
    templateId: string,
    key: string,
    model: string,
    options: SwitchModelOptions = {},
  ): Promise<ModelSwitch> {
    checkOptions("switchModel", options);
    const params: Wire = { template_id: templateId, key, model };
    if (options.effort !== undefined && options.effort !== null) {
      params.effort = reasoningEffort(options.effort);
    }
    setGiven(params, "confirm", options.confirm?.toWire());
    return modelSwitch(await this._rpc("instance.switch_model", params));
  }

  /**
   * Changes the reasoning effort of a session's model, from its next turn.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param effort An effort the model catalog lists for the model.
   * @returns The switch, as `switchModel` returns it.
   * @throws {BorrilValueError} `effort` is not a reasoning effort.
   * @throws {BorrilRpcError} The model does not support the effort, or a port of the agent sets its
   *   own effort.
   */
  async setReasoningEffort(
    templateId: string,
    key: string,
    effort: ReasoningEffort,
  ): Promise<ModelSwitch> {
    return modelSwitch(
      await this._rpc("instance.set_reasoning_effort", {
        template_id: templateId,
        key,
        effort: reasoningEffort(effort),
      }),
    );
  }

  /**
   * Puts a session back on its agent's model and effort, from its next turn.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param options The person's confirmation.
   * @returns The switch, as `switchModel` returns it.
   * @throws {BorrilConfirmationRequired} The switch waits for a person to confirm it, as with
   *   `switchModel`.
   * @throws {BorrilRpcError} The session is waiting on an approval.
   */
  async resetModel(
    templateId: string,
    key: string,
    options: ConfirmOptions = {},
  ): Promise<ModelSwitch> {
    checkOptions("resetModel", options);
    const params: Wire = { template_id: templateId, key };
    setGiven(params, "confirm", options.confirm?.toWire());
    return modelSwitch(await this._rpc("instance.reset_model", params));
  }

  /**
   * Deletes everything stored for a session and its subagents.
   *
   * Stops the session and its subagents, then removes their history, queued messages, approvals,
   * schedules, vault memories, artifacts, traces and plugin data such as sandbox workspaces. A
   * later message starts a new, empty conversation. Deleting a session with nothing stored
   * succeeds.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns What was removed.
   * @throws {BorrilRpcError} The session did not stop in time, a plugin could not remove its data,
   *   or the store failed. Retrying is safe.
   */
  async instanceDelete(templateId: string, key: string): Promise<DeletionReport> {
    return deletionReport(await this._rpc("instance.delete", { template_id: templateId, key }));
  }

  /**
   * Deletes everything stored under a key in every agent of the daemon.
   *
   * @param key Session key, such as a user id.
   * @returns One deletion report for each session that had data stored.
   * @throws {BorrilRpcError} A deletion failed. Sessions before it are already deleted; retrying
   *   finishes the rest.
   */
  async instanceDeleteKey(key: string): Promise<DeletionReport[]> {
    return objects(await this._rpc("instance.delete_key", { key }), "deleted").map(deletionReport);
  }

  /**
   * Deletes everything the daemon stores under an agent name, for every user.
   *
   * This is destructive and cannot be undone. Each of the agent's sessions is deleted as
   * `instanceDelete` deletes one, with its subagents, even when no host has registered the agent.
   * Running turns end without a result. The agent's registration is kept, so a later message
   * starts a new, empty conversation.
   *
   * @param agent The agent's template id, such as `support`.
   * @returns One deletion report for each session that had data stored, ordered by instance id.
   * @throws {BorrilRpcError} A deletion failed. Its `data.deleted` lists the sessions already
   *   deleted; retrying finishes the rest.
   */
  async deleteAgent(agent: string): Promise<AgentDeletion> {
    const reply = await this._rpc("agent.delete", { agent });
    return {
      agent: string(reply, "agent"),
      deleted: objects(reply, "deleted").map(deletionReport),
    };
  }

  /**
   * Returns what a user spent in the last 24 hours and their daily cap.
   *
   * @param key The user's session key, counted across all agents.
   * @returns The spend, the cap that applies and when it resets.
   * @throws {BorrilRpcError} The daemon could not read the spend.
   */
  async userDailySpend(key: string): Promise<DailySpend> {
    return DailySpend.fromWire(await this._rpc("user.daily_spend", { key }));
  }

  /**
   * Overrides a user's daily spend cap, such as for a paid tier.
   *
   * The override is stored by the daemon and survives restarts.
   *
   * @param key The user's session key.
   * @param capUsd The cap in dollars, `UNLIMITED` to lift it, or `null` to remove the override so
   *   the daemon's limit applies again.
   * @returns The user's spend under the new cap.
   * @throws {TypeError} `capUsd` is not a number, `UNLIMITED` or `null`.
   * @throws {BorrilValueError} `capUsd` is negative or not finite.
   * @throws {BorrilRpcError} The key was empty or the cap could not be stored.
   */
  async userSetDailySpendCap(key: string, capUsd: MoneyLimit): Promise<DailySpend> {
    return DailySpend.fromWire(
      await this._rpc("user.set_daily_spend_cap", {
        key,
        cap_microdollars: usdToWire("capUsd", capUsd),
      }),
    );
  }

  /**
   * Returns everything stored for a session and its subagents.
   *
   * Files a plugin keeps, such as a sandbox workspace, are not included.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The export, or `null` when nothing is stored. Its `raw` is the daemon's own object,
   *   ready to write to a file.
   */
  async instanceExport(templateId: string, key: string): Promise<InstanceExport | null> {
    const reply = await this._rpc("instance.export", { template_id: templateId, key });
    return isObject(reply.export) ? instanceExport(reply.export) : null;
  }

  /**
   * Replaces a session's older history with a summary now.
   *
   * Waits for a running turn to end first. If a summary is already being written, waits for that
   * one instead of starting a second.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param options What to tell the model that writes the summary.
   * @returns The report: `status` (`"compacted"`, `"nothing_to_compact"` or `"failed"`), `joined`
   *   (`true` when it waited for a summary already running, whose instructions were used instead),
   *   `checkpointSeq`, and `detail` when it failed.
   * @throws {BorrilRpcError} The session is suspended on an interaction.
   */
  async instanceCompact(
    templateId: string,
    key: string,
    options: CompactOptions = {},
  ): Promise<CompactionReport> {
    checkOptions("instanceCompact", options);
    const params: Wire = { template_id: templateId, key };
    setGiven(params, "instructions", options.instructions);
    return compactionReportFromWire(
      await this._rpc("instance.compact", params, { timeoutMs: null }),
    );
  }

  /**
   * Runs a proactive check for a session now, outside its schedule.
   *
   * The check follows the same rules as a scheduled one: active hours, the daily cap, and no check
   * while a turn runs or the session waits for an approval.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @param options The event that prompted the check, and whether to ignore the limits.
   * @returns How the check ended.
   * @throws {BorrilRpcError} The template is not registered or `context` is too long.
   */
  async proactiveCheck(
    templateId: string,
    key: string,
    options: ProactiveCheckOptions = {},
  ): Promise<ProactiveCheck> {
    checkOptions("proactiveCheck", options);
    const params: Wire = { template_id: templateId, key };
    setGiven(params, "context", options.context);
    if (options.force) {
      params.force = true;
    }
    return proactiveCheck(await this._rpc("proactive.check", params));
  }

  /**
   * Returns a session's sandbox workspace directory, creating it if needed.
   *
   * @param templateId Template of the session.
   * @param key Key of the session.
   * @returns The directory on the daemon's machine that the sandbox mounts at `/workspace` for this
   *   session.
   * @throws {BorrilRpcError} The daemon has no built-in sandbox, the template is not registered, or
   *   it uses neither `sandbox` nor `sandbox-net`.
   */
  async sandboxWorkspace(templateId: string, key: string): Promise<string> {
    return string(await this._rpc("sandbox.workspace", { template_id: templateId, key }), "path");
  }

  /**
   * Calls `callback` for each proactive event of a template's sessions.
   *
   * The daemon keeps the end and suspension of proactive turns and failed checks until a host that
   * registered the template is connected, so events from while the host was away, or from recovery
   * after a restart, arrive once it registers the template. Events that arrive before the
   * template's first callback is registered are passed to that callback. After a reconnect the
   * client asks for the events it missed, and each event reaches the callbacks once. If the daemon
   * came back with another store, such as a new in-memory one or one restored from a backup, the
   * client starts over with that store's events. A failed check that the daemon could not store
   * arrives without a `cursor`.
   *
   * @param templateId Template whose proactive turns to receive.
   * @param callback Function taking a {@link ProactiveEvent}, sync or async. A slow callback does
   *   not hold up other messages.
   */
  onProactive(templateId: string, callback: ProactiveCallback): void {
    const callbacks = this._proactiveHandlers.get(templateId);
    if (callbacks) {
      callbacks.push(callback);
    } else {
      this._proactiveHandlers.set(templateId, [callback]);
    }
    const unclaimed = this._unclaimedProactive.get(templateId) ?? [];
    this._unclaimedProactive.delete(templateId);
    for (const event of unclaimed) {
      this._startProactiveCallback(callback, event);
    }
  }

  /**
   * Calls `callback` with the reply of each turn of a template's sessions that the host did not
   * start: turns started by schedules and by proactive checks.
   *
   * Replies are delivered from the daemon's store like proactive events: those that arrive before
   * the template's first callback is registered are passed to that callback, and after a reconnect
   * each reply reaches the callbacks once.
   *
   * @param templateId Template whose replies to receive.
   * @param callback Function taking a {@link Reply}, sync or async.
   */
  onReply(templateId: string, callback: ReplyCallback): void {
    const callbacks = this._replyHandlers.get(templateId);
    if (callbacks) {
      callbacks.push(callback);
    } else {
      this._replyHandlers.set(templateId, [callback]);
    }
    const unclaimed = this._unclaimedReplies.get(templateId) ?? [];
    this._unclaimedReplies.delete(templateId);
    for (const reply of unclaimed) {
      this._startProactiveCallback(callback, reply);
    }
  }

  /**
   * Sends a message from one session to another's input port.
   *
   * @param fromInstanceId Sending session, as `templateId:key`.
   * @param targetInstanceId Receiving session, as `templateId:key`.
   * @param portId The target template's input port.
   * @param payload The message or structured input, sent as it is.
   * @returns The turn id queued on the target session.
   * @throws {BorrilRpcError} The daemon rejected the request, for example an invalid instance id or
   *   a session being deleted.
   */
  async busSend(
    fromInstanceId: string,
    targetInstanceId: string,
    portId: string,
    payload: unknown,
  ): Promise<string> {
    const reply = await this._rpc("bus.send", {
      from_instance_id: fromInstanceId,
      target_instance_id: targetInstanceId,
      port_id: portId,
      payload,
    });
    return string(reply, "turn_id");
  }

  /**
   * Reads one document from a session's notebook.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param path Document path inside the notebook, with or without `%/`.
   * @returns The document, or `null` when none exists at `path`.
   * @throws {BorrilRpcError} `path` is invalid or the store failed.
   */
  async notebookGet(instanceId: string, path: string): Promise<NotebookDoc | null> {
    const reply = await this._rpc("notebook.get", { instance_id: instanceId, path });
    return reply.found && isObject(reply.doc) ? NotebookDoc.fromWire(reply.doc) : null;
  }

  /**
   * Creates or replaces a document in a session's notebook as the user or host.
   *
   * When a loaded session edits, pins or unpins a pinned document, the model sees the change as an
   * appended diff, and the prompt it already has cached stays as it is.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param path Document path inside the notebook, with or without `%/`.
   * @param content The whole document text.
   * @param options Pinning, and a guard against concurrent changes.
   * @returns The stored document.
   * @throws {BorrilRpcError} `path` is invalid, the write exceeds notebook limits, or
   *   `expectedRev` does not match the current revision.
   */
  async notebookPut(
    instanceId: string,
    path: string,
    content: string,
    options: NotebookPutOptions = {},
  ): Promise<NotebookDoc> {
    checkOptions("notebookPut", options);
    const params: Wire = {
      instance_id: instanceId,
      path,
      content,
      pinned: options.pinned ?? false,
    };
    setGiven(params, "expected_rev", options.expectedRev);
    return NotebookDoc.fromWire(object(await this._rpc("notebook.put", params), "doc"));
  }

  /**
   * Deletes one document from a session's notebook.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param path Document path inside the notebook, with or without `%/`.
   * @returns `true` if a document was removed, `false` if it did not exist.
   * @throws {BorrilRpcError} `path` is invalid or the store failed.
   */
  async notebookDelete(instanceId: string, path: string): Promise<boolean> {
    const reply = await this._rpc("notebook.delete", { instance_id: instanceId, path });
    return Boolean(reply.deleted);
  }

  /**
   * Lists the documents of a session's notebook in path order, without their text.
   *
   * @param instanceId Session, as `templateId:key`.
   * @param options A path prefix to filter by.
   * @returns The matching entries.
   * @throws {BorrilRpcError} `prefix` is invalid or the store failed.
   */
  async notebookList(
    instanceId: string,
    options: NotebookListOptions = {},
  ): Promise<NotebookEntry[]> {
    checkOptions("notebookList", options);
    const params: Wire = { instance_id: instanceId };
    setGiven(params, "prefix", options.prefix);
    const reply = await this._rpc("notebook.list", params);
    return objects(reply, "entries").map((entry) => NotebookEntry.fromWire(entry));
  }

  /**
   * Returns the pinned documents of a session's notebook in path order.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns The pinned documents.
   */
  async notebookPinned(instanceId: string): Promise<NotebookDoc[]> {
    const reply = await this._rpc("notebook.pinned", { instance_id: instanceId });
    return objects(reply, "docs").map((doc) => NotebookDoc.fromWire(doc));
  }

  /**
   * Returns how many documents a session's notebook holds and how large they are.
   *
   * @param instanceId Session, as `templateId:key`.
   * @returns The notebook's document count and size.
   */
  async notebookUsage(instanceId: string): Promise<NotebookUsage> {
    return NotebookUsage.fromWire(await this._rpc("notebook.usage", { instance_id: instanceId }));
  }

  /**
   * Stores or replaces a memory in a session's vault.
   *
   * @param memory The memory and where it came from.
   * @returns The daemon's reply, with the entry's id.
   * @throws {BorrilRpcError} The daemon rejected the entry, for example an invalid namespace, an id
   *   another session already uses, or a session being deleted.
   */
  async vaultInsert(memory: VaultMemory): Promise<VaultInsertResult> {
    const { instanceId } = memory;
    const reply = await this._rpc("vault.insert", {
      id: memory.entryId,
      namespace:
        memory.namespace ?? (instanceId.startsWith("vault:") ? instanceId : `vault:${instanceId}`),
      category: memory.category ?? "episodic",
      content: memory.content,
      source_turn_id: memory.sourceTurnId,
      confidence: memory.confidence ?? 1,
      citation_count: 0,
      last_cited_at_ms: null,
      created_at_ms: memory.createdAtMs ?? 0,
    });
    return { ok: reply.ok === true, id: string(reply, "id") };
  }

  /**
   * Searches a session's vault for memories matching a query.
   *
   * @param instanceId Session, as `templateId:key`; its `vault:<instanceId>` namespace is searched.
   * @param query Search text.
   * @param options How many entries to return.
   * @returns Matching entries, ranked by relevance and citations.
   * @throws {BorrilRpcError} The daemon rejected the request, for example an invalid instance id.
   */
  async vaultRecall(
    instanceId: string,
    query: string,
    options: VaultRecallOptions = {},
  ): Promise<VaultEntry[]> {
    checkOptions("vaultRecall", options);
    const reply = await this._rpc("vault.recall", {
      instance_id: instanceId,
      query,
      limit: options.limit ?? 10,
    });
    return objects(reply, "entries").map(vaultEntry);
  }

  /**
   * Records that a vault memory was cited, adding one to its citation count.
   *
   * Also sets the entry's `lastCitedAtMs` to the current time.
   *
   * @param entryId Id of the vault entry.
   * @returns The daemon's reply, `{ ok: true }`.
   * @throws {BorrilRpcError} The daemon rejected the request.
   */
  async vaultRecordCitation(entryId: string): Promise<VaultCitationResult> {
    const reply = await this._rpc("vault.record_citation", { entry_id: entryId });
    return { ok: reply.ok === true };
  }
}

/**
 * Returns a client of the process that holds a SQLite database, such as a running app or
 * `borril repl`.
 *
 * The client joins that process's agents: it can send and steer messages, answer approvals, undo
 * and redo, switch models and follow every event with {@link BorrilClient.watch}, but never
 * register tools, templates or plugins. Connect it with `connect()`.
 *
 * @param dbPath The database the other process holds.
 * @param options How to join.
 * @returns A client that is not connected yet.
 * @throws {BorrilNotFoundError} The database does not exist.
 *
 * @example
 * ```ts
 * const client = attach("app.db", { readOnly: true });
 * await client.connect();
 * for await (const event of client.watch("support:alice")) console.log(event.type);
 * ```
 */
export function attach(dbPath: string | URL, options: AttachOptions = {}): BorrilClient {
  refuseUnknownOptions("attach", options, ATTACH_NAMES);
  return new BorrilClient({
    socket: attachSocketPath(dbPath),
    hostId: `attach-${process.pid}`,
    role: options.readOnly ? "observer" : "client",
    label: options.label,
    rpcTimeoutMs: options.rpcTimeoutMs,
    logger: options.logger,
  });
}
