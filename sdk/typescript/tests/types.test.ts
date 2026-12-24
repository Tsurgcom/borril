import assert from "node:assert/strict";
import { cpSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { inspect } from "node:util";
import { z } from "zod";
import { DialogAnswer } from "../src/dialogs.ts";
import { Suspended, TurnFailed } from "../src/events.ts";
import { UNLIMITED } from "../src/limits.ts";
import { CustomPrompt } from "../src/prompts.ts";
import { s } from "../src/schema.ts";
import { Proactive, TimeSettings } from "../src/timekeeping.ts";
import * as types from "../src/types.ts";
import {
  activeTurnFromWire,
  Blocked,
  BorrilConfirmationRequired,
  BorrilConnectionLost,
  BorrilDailyLimitError,
  BorrilEvent,
  BorrilProtocolError,
  BorrilRpcError,
  BorrilSuspendedError,
  BorrilTurnError,
  BudgetPolicy,
  CancelResult,
  Concurrency,
  ContentPart,
  CoreProfileSchema,
  CoreProfileSlot,
  compactionReportFromWire,
  DailySpend,
  EventPage,
  EventRecord,
  GateContext,
  GateResult,
  HistoryPage,
  InstanceInspection,
  InstanceState,
  LongPromptPricing,
  ModelPolicy,
  ModelPricing,
  ModelRef,
  NotebookConfig,
  NotebookDoc,
  NotebookEntry,
  NotebookUsage,
  OnSteerPolicy,
  Permission,
  PermissionMode,
  Port,
  PROPOSE_PLAN_TOOL,
  ProviderSpec,
  ReasoningEffort,
  ResumeDecision,
  ResumeResult,
  RuleScope,
  rpcError,
  ScopedRule,
  StreamMode,
  SuspendResult,
  Template,
  ToolContext,
  type ToolContextOptions,
  ToolResult,
  Trust,
  usageSummaryFromWire,
  WatchEvent,
} from "../src/types.ts";
import { BorrilError, BorrilNotFoundError, BorrilValueError } from "../src/wire.ts";

const BYTES = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff]);
const BASE64 = "iVBORw0KGgoA/w==";
const SONNET = new ModelRef({ provider: "anthropic", model: "claude-sonnet-5-5" });
const SONNET_WIRE = { provider: "anthropic", model: "claude-sonnet-5-5" };

const BUDGET_WIRE = {
  wrap_up_warning_permille: null,
  wrap_up_allowance_microdollars: null,
  wrap_up_steps: null,
  wrap_up_notice_amounts: null,
  max_steps_per_turn: null,
  max_turn_spend_microdollars: null,
  max_turn_model_calls: null,
  max_model_retries: 3,
  max_context_tokens: 400_000,
  compact_at_tokens: 128_000,
  compact_reserve_tokens: 16_384,
  compact_keep_recent_tokens: 20_000,
  compaction_enabled: true,
  idle_evict_ms: 30_000,
  compact_ahead_percent: 10,
  idle_compaction_min_tokens: 100_000,
};

const TEMPLATE_WIRE = {
  id: "a",
  version: "0.1.0",
  persona: "",
  model_policy: { primary: SONNET_WIRE },
  pinned_skills: [],
  available_skills: [],
  allowed_tools: [],
  allowed_mounts: [],
  allowed_subagents: [],
  max_subagent_depth: null,
  core_profile_schema: { max_total_chars: 3200, slots: [] },
  budget_policy: BUDGET_WIRE,
  ports: [],
  gate_timeout_ms: 30_000,
  auto_recall_vault: false,
  auto_recall_limit: 5,
  background_review: false,
};

describe("constants", () => {
  test("hold the daemon's wire values", () => {
    assert.equal(Concurrency.READ_ONLY_PARALLEL, "read_only_parallel");
    assert.equal(Concurrency.EXCLUSIVE, "exclusive");
    assert.deepEqual(Concurrency.resourceKeyed("db"), { resource_keyed: "db" });
    assert.deepEqual(Trust, { TRUSTED: "trusted", UNTRUSTED_EXTERNAL: "untrusted_external" });
    assert.deepEqual(Permission, {
      ALLOW: "allow",
      ASK_IF_MUTATING: "ask_if_mutating",
      ASK: "ask",
    });
    assert.deepEqual(PermissionMode, {
      ASK: "ask",
      AUTO: "auto",
      ALLOW_ALL: "allow_all",
      PLAN: "plan",
    });
    assert.deepEqual(RuleScope, { CONVERSATION: "conversation", DEVELOPER: "developer" });
    assert.deepEqual(StreamMode, {
      LIVE_TEXT: "LiveText",
      BUFFERED_GATED: "BufferedGated",
      LIVE_WITH_ROLLBACK: "LiveWithRollback",
    });
    assert.deepEqual(OnSteerPolicy, { CANCEL: "Cancel", KEEP: "Keep" });
    assert.deepEqual(ReasoningEffort, {
      NONE: "none",
      LOW: "low",
      MEDIUM: "medium",
      HIGH: "high",
      MAX: "max",
      ADAPTIVE: "adaptive",
    });
    assert.equal(PROPOSE_PLAN_TOOL, "propose_plan");
  });

  test("scoped rules compare by value", () => {
    assert.deepEqual(
      new ScopedRule({ scope: "developer", rule: "erase_notes=deny" }),
      new ScopedRule({ scope: RuleScope.DEVELOPER, rule: "erase_notes=deny" }),
    );
  });
});

describe("ContentPart", () => {
  let directory = "";
  const path = (name: string) => join(directory, name);
  before(() => {
    directory = mkdtempSync(join(tmpdir(), "borril-types-"));
    for (const name of [
      "a.png",
      "a.JPG",
      "a.webp",
      "a.pdf",
      "a.csv",
      "a.mp3",
      "a.wav",
      "a.md",
      "a.unknown",
      "a.docx",
      "a",
      ".png",
      "a.b.json",
      "a.constructor",
      "a.tar.gz",
      "a.TGZ",
      "a.csv.bz2",
      "a.svgz",
      "a.gz",
      ".tar.gz",
    ]) {
      writeFileSync(path(name), BYTES);
    }
  });
  after(() => rmSync(directory, { recursive: true, force: true }));

  test("text and URL parts match Python's wire form", () => {
    assert.deepEqual(ContentPart.fromText("hi").toWire(), { type: "text", text: "hi" });
    assert.deepEqual(new ContentPart({ type: "text" }).toWire(), { type: "text", text: "" });
    assert.deepEqual(ContentPart.imageUrl("https://x/y.png").toWire(), {
      type: "image",
      media_type: "image/png",
      data_or_url: "https://x/y.png",
    });
    assert.deepEqual(
      ContentPart.imageUrl(new URL("https://x/y.jpg"), { mediaType: "image/jpeg" }).toWire(),
      { type: "image", media_type: "image/jpeg", data_or_url: "https://x/y.jpg" },
    );
  });

  test("bytes become base64, whatever view holds them", () => {
    assert.deepEqual(ContentPart.imageBytes(BYTES).toWire(), {
      type: "image",
      media_type: "image/png",
      data_or_url: BASE64,
    });
    const padded = Uint8Array.from([1, 2, ...BYTES, 3]);
    assert.equal(ContentPart.imageBytes(padded.subarray(2, 12)).dataOrUrl, BASE64);
    assert.deepEqual(ContentPart.documentBytes(BYTES).toWire(), {
      type: "document",
      media_type: "application/pdf",
      data_or_url: BASE64,
    });
    assert.deepEqual(
      ContentPart.documentBytes(BYTES, { mediaType: "text/plain", filename: "b.txt" }).toWire(),
      { type: "document", media_type: "text/plain", data_or_url: BASE64, filename: "b.txt" },
    );
    assert.deepEqual(ContentPart.audioBytes(BYTES).toWire(), {
      type: "audio",
      media_type: "audio/wav",
      data_or_url: BASE64,
    });
    assert.equal(
      ContentPart.audioBytes(BYTES, { mediaType: "audio/mpeg" }).mediaType,
      "audio/mpeg",
    );
  });

  test("unset fields fall back on the wire", () => {
    assert.deepEqual(new ContentPart({ type: "image", mediaType: "", filename: "n" }).toWire(), {
      type: "image",
      media_type: "image/png",
      data_or_url: "",
    });
    assert.deepEqual(new ContentPart({ type: "audio" }).toWire(), {
      type: "audio",
      media_type: "audio/wav",
      data_or_url: "",
    });
    assert.deepEqual(new ContentPart({ type: "document" }).toWire(), {
      type: "document",
      media_type: "application/pdf",
      data_or_url: "",
    });
  });

  test("files are embedded with the media type of their extension", () => {
    const guesses = {
      "a.png": "image/png",
      "a.JPG": "image/jpeg",
      "a.webp": "image/webp",
      "a.pdf": "application/pdf",
      "a.csv": "text/csv",
      "a.mp3": "audio/mpeg",
      "a.wav": "audio/wav",
      "a.md": "text/markdown",
      "a.docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
      "a.b.json": "application/json",
      "a.tar.gz": "application/x-tar",
      "a.TGZ": "application/x-tar",
      "a.csv.bz2": "text/csv",
      "a.svgz": "image/svg+xml",
    };
    for (const [name, mediaType] of Object.entries(guesses)) {
      const wire = { media_type: mediaType, data_or_url: BASE64 };
      assert.deepEqual(ContentPart.imageFile(path(name)).toWire(), { type: "image", ...wire });
      assert.deepEqual(ContentPart.audioFile(path(name)).toWire(), { type: "audio", ...wire });
      assert.deepEqual(ContentPart.documentFile(path(name)).toWire(), {
        type: "document",
        ...wire,
        filename: name,
      });
    }
    for (const name of ["a.unknown", "a", ".png", "a.constructor", "a.gz", ".tar.gz"]) {
      assert.equal(ContentPart.imageFile(path(name)).mediaType, "image/png");
      assert.equal(ContentPart.audioFile(path(name)).mediaType, "audio/wav");
      assert.equal(ContentPart.documentFile(path(name)).mediaType, "application/pdf");
    }
  });

  test("file options win over the guesses", () => {
    assert.deepEqual(ContentPart.pdfFile(pathToFileURL(path("a.csv"))).toWire(), {
      type: "document",
      media_type: "application/pdf",
      data_or_url: BASE64,
      filename: "a.csv",
    });
    assert.deepEqual(
      ContentPart.documentFile(path("a.pdf"), {
        mediaType: "text/plain",
        filename: "b.txt",
      }).toWire(),
      { type: "document", media_type: "text/plain", data_or_url: BASE64, filename: "b.txt" },
    );
    assert.equal(ContentPart.documentFile(path("a.pdf"), { filename: "" }).toWire().filename, "");
    assert.equal(
      ContentPart.imageFile(path("a.png"), { mediaType: "image/gif" }).mediaType,
      "image/gif",
    );
  });

  test("a missing file says which", () => {
    assert.throws(
      () => ContentPart.imageFile(path("gone.png")),
      (error) => error instanceof BorrilNotFoundError && error.message.includes("gone.png"),
    );
  });

  test("tool results carry attachments and details only when set", () => {
    const image = ContentPart.imageBytes(BYTES);
    const document = ContentPart.documentBytes(BYTES, { filename: "spec.pdf" });
    const audio = ContentPart.audioBytes(BYTES);
    assert.deepEqual(new ToolResult({ content: "x" }).toWire(), { kind: "ok", content: "x" });
    assert.deepEqual(
      new ToolResult({ content: { ok: true }, attachments: [image, document, audio] }).toWire(),
      {
        kind: "ok",
        content: { ok: true },
        attachments: [image.toWire(), document.toWire(), audio.toWire()],
      },
    );
  });
});

describe("models and providers", () => {
  test("references and policies leave unset models out", () => {
    assert.deepEqual(SONNET.toWire(), SONNET_WIRE);
    assert.deepEqual(new ModelPolicy({ primary: SONNET }).toWire(), { primary: SONNET_WIRE });
    assert.deepEqual(
      new ModelPolicy({
        primary: SONNET,
        utility: new ModelRef({ provider: "a", model: "u" }),
        fallback: new ModelRef({ provider: "a", model: "f", reasoningEffort: "none" }),
      }).toWire(),
      {
        primary: SONNET_WIRE,
        utility: { provider: "a", model: "u" },
        fallback: { provider: "a", model: "f", reasoning_effort: "none" },
      },
    );
  });

  test("pricing sends the reasoning price only when set, zero included", () => {
    const prices = {
      inputPerMtokUsd: 1.5,
      cachedReadPerMtokUsd: 0.1,
      cacheWritePerMtokUsd: 1.25,
      outputPerMtokUsd: 5,
    };
    const wire = {
      input_per_mtok_usd: 1.5,
      cached_read_per_mtok_usd: 0.1,
      cache_write_per_mtok_usd: 1.25,
      output_per_mtok_usd: 5,
    };
    assert.deepEqual(new ModelPricing(prices).toWire(), wire);
    assert.deepEqual(new ModelPricing({ ...prices, reasoningPerMtokUsd: 0 }).toWire(), {
      ...wire,
      reasoning_per_mtok_usd: 0,
    });
    const longPrompt = new LongPromptPricing({
      aboveInputTokens: 100_000,
      inputPerMtokUsd: 3,
      outputPerMtokUsd: 10,
      cachedReadPerMtokUsd: 0,
    });
    const priced = new ModelPricing({ ...prices, cacheWrite1hPerMtokUsd: 2, longPrompt });
    assert.deepEqual(priced.toWire(), {
      ...wire,
      cache_write_1h_per_mtok_usd: 2,
      long_prompt: {
        above_input_tokens: 100_000,
        input_per_mtok_usd: 3,
        output_per_mtok_usd: 10,
        cached_read_per_mtok_usd: 0,
      },
    });
  });

  test("a provider sends what was set and passes user keys through", () => {
    assert.deepEqual(new ProviderSpec({ id: "p", kind: "anthropic" }).toWire(), {
      id: "p",
      kind: "anthropic",
    });
    assert.deepEqual(
      new ProviderSpec({
        id: "p",
        kind: "openai_compat",
        baseUrl: "",
        apiKey: "",
        apiKeyEnv: "K",
        maxTokens: 0,
        extraHeaders: [
          ["X-A", "1"],
          ["X-A", "2"],
        ],
        extraBody: { top_k: 1, nested_key: { a_b: null, camelKey: 1 } },
        pricing: {
          "m*": new ModelPricing({
            inputPerMtokUsd: 1,
            cachedReadPerMtokUsd: 2,
            cacheWritePerMtokUsd: 3,
            outputPerMtokUsd: 4,
            reasoningPerMtokUsd: 5,
          }),
        },
        replies: [{ text: "x" }],
      }).toWire(),
      {
        id: "p",
        kind: "openai_compat",
        replies: [{ text: "x" }],
        base_url: "",
        api_key: "",
        api_key_env: "K",
        max_tokens: 0,
        extra_headers: [
          ["X-A", "1"],
          ["X-A", "2"],
        ],
        extra_body: { top_k: 1, nested_key: { a_b: null, camelKey: 1 } },
        pricing: {
          "m*": {
            input_per_mtok_usd: 1,
            cached_read_per_mtok_usd: 2,
            cache_write_per_mtok_usd: 3,
            output_per_mtok_usd: 4,
            reasoning_per_mtok_usd: 5,
          },
        },
      },
    );
  });

  test("scripted replies are text or tool calls", () => {
    assert.deepEqual(
      ProviderSpec.scripted("s", [
        "hi",
        "",
        [
          ["get_weather", { the_city: "Paris" }],
          ["t", {}],
        ],
      ]).toWire(),
      {
        id: "s",
        kind: "scripted",
        replies: [
          { text: "hi" },
          { text: "" },
          {
            tool_calls: [
              { name: "get_weather", args: { the_city: "Paris" } },
              { name: "t", args: {} },
            ],
          },
        ],
      },
    );
    assert.deepEqual(ProviderSpec.scripted("s", []).toWire(), { id: "s", kind: "scripted" });
    assert.throws(
      () => ProviderSpec.scripted("s", [[]]),
      new BorrilValueError("a scripted reply needs text or tool calls"),
    );
    assert.throws(() => ProviderSpec.scripted("s", "hi" as unknown as string[]), {
      name: "TypeError",
      message: "scripted replies must be an array, got 'hi'",
    });
  });

  test("printing one shows neither its key nor its headers", () => {
    const spec = new ProviderSpec({
      id: "p",
      kind: "openai",
      apiKey: "sk-secret",
      extraHeaders: [["Authorization", "Bearer secret"]],
    });
    assert.equal(inspect(spec), "ProviderSpec('p', 'openai')");
    assert.doesNotMatch(inspect(new Map([["p", { spec }]]), { depth: null }), /secret/);
  });
});

describe("Port", () => {
  const schema = { type: "object", properties: { some_key: { type: "integer" } } };

  test("matches Python's wire form", () => {
    assert.deepEqual(new Port({ id: "chat" }).toWire(), {
      id: "chat",
      output_schema: null,
      stream_mode: "LiveText",
      has_verifier_gate: false,
      max_gate_retries: 0,
    });
    assert.deepEqual(
      new Port({
        id: "solve",
        streamMode: StreamMode.BUFFERED_GATED,
        outputSchema: schema,
        hasVerifierGate: true,
        maxGateRetries: 2,
        reasoningEffort: ReasoningEffort.ADAPTIVE,
      }).toWire(),
      {
        id: "solve",
        output_schema: schema,
        stream_mode: "BufferedGated",
        has_verifier_gate: true,
        max_gate_retries: 2,
        reasoning_effort: "adaptive",
      },
    );
    assert.deepEqual(new Port({ id: "x", outputSchema: {} }).toWire().output_schema, {});
  });

  test("takes s and Standard Schema objects", () => {
    const fromS = new Port({ id: "x", outputSchema: s.object({ answer: s.integer() }) });
    const fromZod = new Port({ id: "x", outputSchema: z.object({ answer: z.number() }) });
    const sWire = fromS.toWire().output_schema as Record<string, unknown>;
    const zodWire = fromZod.toWire().output_schema as Record<string, unknown>;
    assert.equal(sWire.type, "object");
    assert.deepEqual(sWire.required, ["answer"]);
    assert.equal(zodWire.type, "object");
    assert.deepEqual(zodWire.properties, { answer: { type: "number" } });
  });

  test("refuses anything else", () => {
    for (const outputSchema of [42, "schema", [schema], new Map()]) {
      assert.throws(() => new Port({ id: "x", outputSchema }).toWire(), {
        name: "TypeError",
        message: /^Unsupported schema object: /,
      });
    }
  });
});

describe("BudgetPolicy", () => {
  test("defaults match Python's", () => {
    assert.deepEqual(new BudgetPolicy().toWire(), BUDGET_WIRE);
    assert.deepEqual(new BudgetPolicy({ compactAtTokens: undefined }).toWire(), BUDGET_WIRE);
  });

  test("null and UNLIMITED mean different things", () => {
    assert.deepEqual(
      new BudgetPolicy({
        maxStepsPerTurn: UNLIMITED,
        maxTurnSpendUsd: UNLIMITED,
        maxTurnModelCalls: UNLIMITED,
        compactAtTokens: null,
        idleCompactionMinTokens: null,
      }).toWire(),
      {
        ...BUDGET_WIRE,
        max_steps_per_turn: "unlimited",
        max_turn_spend_microdollars: "unlimited",
        max_turn_model_calls: "unlimited",
        compact_at_tokens: null,
        idle_compaction_min_tokens: null,
      },
    );
  });

  test("every setting reaches the wire, zero and false included", () => {
    assert.deepEqual(
      new BudgetPolicy({
        maxStepsPerTurn: 1,
        maxTurnSpendUsd: 0.01,
        maxTurnModelCalls: 7,
        wrapUpWarningAt: 0.75,
        wrapUpAllowanceUsd: 0.5,
        wrapUpSteps: 2,
        wrapUpNoticeAmounts: true,
        maxModelRetries: 0,
        maxContextTokens: 1000,
        compactAtTokens: 500,
        idleEvictMs: 0,
        compactReserveTokens: 1,
        compactKeepRecentTokens: 2,
        compactionEnabled: false,
        compactAheadPercent: 0,
        idleCompactionMinTokens: 3,
      }).toWire(),
      {
        wrap_up_warning_permille: 750,
        wrap_up_allowance_microdollars: 500_000,
        wrap_up_steps: 2,
        wrap_up_notice_amounts: true,
        max_steps_per_turn: 1,
        max_turn_spend_microdollars: 10_000,
        max_turn_model_calls: 7,
        max_model_retries: 0,
        max_context_tokens: 1000,
        compact_at_tokens: 500,
        compact_reserve_tokens: 1,
        compact_keep_recent_tokens: 2,
        compaction_enabled: false,
        idle_evict_ms: 0,
        compact_ahead_percent: 0,
        idle_compaction_min_tokens: 3,
      },
    );
    assert.deepEqual(
      new BudgetPolicy({
        maxTurnSpendUsd: 0,
        wrapUpWarningAt: 0,
        wrapUpAllowanceUsd: 0,
        wrapUpSteps: 0,
        wrapUpNoticeAmounts: false,
      }).toWire(),
      {
        ...BUDGET_WIRE,
        wrap_up_warning_permille: 0,
        wrap_up_allowance_microdollars: 0,
        wrap_up_steps: 0,
        wrap_up_notice_amounts: false,
        max_turn_spend_microdollars: 0,
      },
    );
  });

  test("settings are checked before they are sent", () => {
    assert.throws(() => new BudgetPolicy({ wrapUpWarningAt: 1.5 }).toWire(), BorrilValueError);
    assert.throws(() => new BudgetPolicy({ maxStepsPerTurn: 0 }).toWire(), BorrilValueError);
    assert.throws(() => new BudgetPolicy({ maxTurnModelCalls: 0 }).toWire(), BorrilValueError);
    assert.throws(
      () => new BudgetPolicy({ wrapUpAllowanceUsd: UNLIMITED as unknown as number }).toWire(),
      TypeError,
    );
  });
});

describe("core profile and notebook", () => {
  test("configurations match Python's wire form", () => {
    assert.deepEqual(new CoreProfileSlot({ name: "name" }).toWire(), {
      name: "name",
      max_entries: 8,
      max_entry_chars: 240,
    });
    assert.deepEqual(new CoreProfileSchema().toWire(), { max_total_chars: 3200, slots: [] });
    assert.deepEqual(
      new CoreProfileSchema({
        maxTotalChars: 10,
        slots: [new CoreProfileSlot({ name: "a", maxEntries: 0, maxEntryChars: 1 })],
      }).toWire(),
      { max_total_chars: 10, slots: [{ name: "a", max_entries: 0, max_entry_chars: 1 }] },
    );
    assert.deepEqual(new NotebookConfig().toWire(), {});
    assert.deepEqual(
      new NotebookConfig({
        maxFileBytes: 0,
        maxTotalBytes: 1,
        maxFiles: 2,
        maxPinnedBytes: 3,
        routeUploadsOverBytes: 4,
        expandMacros: false,
        sendFile: true,
      }).toWire(),
      {
        max_file_bytes: 0,
        max_total_bytes: 1,
        max_files: 2,
        max_pinned_bytes: 3,
        route_uploads_over_bytes: 4,
        expand_macros: false,
        send_file: true,
      },
    );
  });

  test("documents, entries and usage parse", () => {
    const entry = {
      path: "heartbeat.md",
      byte_len: 14,
      rev: "deadbeef",
      pinned: true,
      last_writer: "user",
      created_at_ms: 1,
      updated_at_ms: 2,
    };
    const parsed = {
      path: "heartbeat.md",
      byteLen: 14,
      rev: "deadbeef",
      pinned: true,
      lastWriter: "user",
      createdAtMs: 1,
      updatedAtMs: 2,
    };
    assert.deepEqual(NotebookEntry.fromWire(entry), new NotebookEntry(parsed));
    assert.deepEqual(
      NotebookDoc.fromWire({ ...entry, instance_id: "a:u", content: "- check inbox\n" }),
      new NotebookDoc({ ...parsed, instanceId: "a:u", content: "- check inbox\n" }),
    );
    assert.throws(() => NotebookDoc.fromWire(entry), BorrilValueError);
    assert.deepEqual(
      NotebookUsage.fromWire({}),
      new NotebookUsage({ fileCount: 0, totalBytes: 0 }),
    );
    assert.equal(NotebookUsage.fromWire({ file_count: 2, total_bytes: 9 }).totalBytes, 9);
  });
});

describe("Template", () => {
  const minimal = {
    id: "a",
    persona: "",
    modelPolicy: new ModelPolicy({ primary: SONNET }),
    ports: [],
  };

  test("defaults match Python's", () => {
    assert.deepEqual(new Template(minimal).toWire(), TEMPLATE_WIRE);
  });

  test("every setting reaches the wire", () => {
    const template = new Template({
      id: "a",
      persona: "Be kind.",
      modelPolicy: new ModelPolicy({ primary: SONNET }),
      ports: [new Port({ id: "chat" })],
      version: "2",
      pinnedSkills: ["p"],
      availableSkills: ["q"],
      allowedTools: ["x", "y"],
      allowedMounts: ["m"],
      allowedSubagents: ["b"],
      maxSubagentDepth: 2,
      manageSubagents: true,
      coreProfileSchema: new CoreProfileSchema({ maxTotalChars: 5 }),
      budgetPolicy: new BudgetPolicy({ maxStepsPerTurn: 4 }),
      gateTimeoutMs: 5,
      autoRecallVault: true,
      autoRecallLimit: 0,
      backgroundReview: true,
      time: new TimeSettings({
        scheduling: true,
        timezone: "Europe/Berlin",
        turnBudget: "10m",
        proactive: new Proactive({
          instructions: "check",
          every: "1h",
          activeHours: ["08:00", "21:00"],
        }),
      }),
      plugins: ["plug"],
      purpose: "To help",
      basePrompt: new CustomPrompt("base"),
      projectInstructions: { "AGENTS.md": "rules", b_c: "d" },
      environment: "none",
      surface: "cli",
      notebook: new NotebookConfig({ sendFile: true }),
    });
    assert.deepEqual(template.toWire(), {
      id: "a",
      version: "2",
      persona: "Be kind.",
      model_policy: { primary: SONNET_WIRE },
      pinned_skills: ["p"],
      available_skills: ["q"],
      allowed_tools: ["x", "y"],
      allowed_mounts: ["m"],
      allowed_subagents: ["b"],
      max_subagent_depth: 2,
      core_profile_schema: { max_total_chars: 5, slots: [] },
      budget_policy: { ...BUDGET_WIRE, max_steps_per_turn: 4 },
      ports: [new Port({ id: "chat" }).toWire()],
      gate_timeout_ms: 5,
      auto_recall_vault: true,
      auto_recall_limit: 0,
      background_review: true,
      time: {
        scheduling: true,
        timestamps: true,
        timezone: "Europe/Berlin",
        turn_budget_ms: 600_000,
        proactive: {
          instructions: "check",
          max_per_day: 4,
          every_ms: 3_600_000,
          active_hours: { start: "08:00", end: "21:00" },
        },
      },
      plugins: ["plug"],
      notebook: { send_file: true },
      manage_subagents: true,
      base_prompt: { custom: "base" },
      environment: "none",
      purpose: "To help",
      project_instructions: [
        { source: "AGENTS.md", text: "rules" },
        { source: "b_c", text: "d" },
      ],
      surface: "cli",
    });
  });

  test("resolved tools replace the template's own", () => {
    const template = new Template({
      ...minimal,
      allowedTools: ["x"],
      notebook: false,
      purpose: "",
      surface: "",
      maxSubagentDepth: UNLIMITED,
      projectInstructions: {},
    });
    assert.deepEqual(template.toWire(["z"]), {
      ...TEMPLATE_WIRE,
      allowed_tools: ["z"],
      max_subagent_depth: "unlimited",
      notebook: false,
      purpose: "",
      surface: "",
    });
    assert.deepEqual(template.toWire([]).allowed_tools, []);
    assert.equal(new Template({ ...minimal, notebook: true }).toWire().notebook, true);
  });

  test("tools and groups are sent by name", () => {
    const template = new Template({
      ...minimal,
      allowedTools: ["x", { name: "y" }, { toolNames: ["g_a", "g_b"] }],
    });
    assert.deepEqual(template.toWire().allowed_tools, ["x", "y", "g_a", "g_b"]);
  });
});

describe("decisions and verdicts", () => {
  test("resume decisions match Python's wire form", () => {
    assert.deepEqual(ResumeDecision.approve().toWire(), { kind: "approve" });
    assert.deepEqual(ResumeDecision.approveForSession().toWire(), {
      kind: "approve",
      for_session: true,
    });
    assert.deepEqual(ResumeDecision.edit({ some_key: 1 }).toWire(), {
      kind: "edit",
      edited_args: { some_key: 1 },
    });
    assert.deepEqual(ResumeDecision.edit(null).toWire(), { kind: "edit", edited_args: null });
    assert.deepEqual(ResumeDecision.approvePlan().toWire(), { kind: "approve_plan" });
    assert.deepEqual(ResumeDecision.approvePlan(PermissionMode.ALLOW_ALL).toWire(), {
      kind: "approve_plan",
      mode: "allow_all",
    });
    assert.throws(() => ResumeDecision.approvePlan("everything" as PermissionMode).toWire(), {
      name: "BorrilValueError",
      message: /^'everything' is not a valid PermissionMode; use one /,
    });
    assert.deepEqual(
      ResumeDecision.answer([
        DialogAnswer.choose("q", "a", "b"),
        new DialogAnswer({ questionId: "r", text: "own" }),
      ]).toWire(),
      {
        kind: "answer",
        answers: [
          { question_id: "q", selected: ["a", "b"] },
          { question_id: "r", selected: [], text: "own" },
        ],
      },
    );
    assert.deepEqual(ResumeDecision.reject("no").toWire(), {
      kind: "reject",
      source: "user",
      reason: "no",
    });
    assert.deepEqual(ResumeDecision.reject("", { source: "policy" }).toWire(), {
      kind: "reject",
      source: "policy",
      reason: "",
    });
  });

  test("gate results keep falsy output and drop null", () => {
    assert.deepEqual(GateResult.pass().toWire(), { verdict: "pass" });
    for (const output of [0, "", false, [], { some_key: 0 }]) {
      assert.deepEqual(GateResult.pass(output).toWire(), {
        verdict: "pass",
        normalized_output: output,
      });
    }
    assert.deepEqual(GateResult.fail("no").toWire(), {
      verdict: "fail",
      diagnostics: "no",
      retryable: true,
    });
    assert.deepEqual(GateResult.fail("no", { retryable: false }).toWire(), {
      verdict: "fail",
      diagnostics: "no",
      retryable: false,
    });
    assert.deepEqual(new GateResult({ passed: false }).toWire(), {
      verdict: "fail",
      diagnostics: "",
      retryable: true,
    });
  });

  test("suspensions default to an empty payload that steering keeps", () => {
    const base = { interactionId: "i", kind: "k", prompt: "p" };
    assert.deepEqual(new SuspendResult(base).toWire(), {
      kind: "suspend",
      interaction: {
        interaction_id: "i",
        kind: "k",
        prompt: "p",
        payload: {},
        on_steer: "Keep",
      },
    });
    assert.deepEqual(
      new SuspendResult({ ...base, payload: null, onSteer: OnSteerPolicy.CANCEL }).toWire(),
      {
        kind: "suspend",
        interaction: {
          interaction_id: "i",
          kind: "k",
          prompt: "p",
          payload: null,
          on_steer: "Cancel",
        },
      },
    );
  });
});

describe("ToolContext", () => {
  const options: ToolContextOptions = {
    callId: "c1",
    instanceId: "helper:x",
    sessionId: "shop:user:7",
    turnId: "t2",
    rootTurnId: "t1",
    depth: 1,
    approved: true,
    timeoutMs: 60_000,
    heartbeat: async () => {},
  };

  test("the session key keeps later colons", () => {
    assert.equal(new ToolContext(options).sessionKey, "user:7");
    assert.equal(new ToolContext({ ...options, sessionId: "bare" }).sessionKey, "bare");
  });

  test("heartbeat names the call and passes failures on", async () => {
    const beats: unknown[] = [];
    const ctx = new ToolContext({
      ...options,
      heartbeat: async (...beat) => {
        beats.push(beat);
      },
    });
    await ctx.heartbeat("50%");
    await ctx.heartbeat();
    assert.deepEqual(beats, [
      ["c1", "50%"],
      ["c1", null],
    ]);
    const failing = new ToolContext({
      ...options,
      heartbeat: () => Promise.reject(new BorrilError("gone")),
    });
    await assert.rejects(failing.heartbeat(), /gone/);
  });

  test("a receipt names the call, and needs no function in a test", async () => {
    const sent: unknown[] = [];
    const ctx = new ToolContext({
      ...options,
      receipt: async (...receipt) => {
        sent.push(receipt);
      },
    });
    await ctx.receipt({ id: 1 });
    await ctx.receipt(undefined);
    assert.deepEqual(sent, [
      ["c1", { id: 1 }],
      ["c1", null],
    ]);
    await new ToolContext(options).receipt("done");
  });

  test("suspend fills in what is left out", () => {
    const ctx = new ToolContext(options);
    const bare = ctx.suspend({ kind: "payment" });
    assert.match(bare.interactionId, /^int_[0-9a-f]{32}$/);
    assert.notEqual(bare.interactionId, ctx.suspend({ kind: "payment" }).interactionId);
    assert.deepEqual([bare.prompt, bare.payload, bare.onSteer], ["", {}, "Keep"]);
    assert.deepEqual(ctx.suspend({ kind: "k", payload: null }).payload, {});
    assert.equal(ctx.suspend({ kind: "k", payload: 0 }).payload, 0);
    assert.equal(ctx.suspend({ kind: "k", interactionId: "mine" }).interactionId, "mine");
  });

  test("the signal is the caller's, or one that never aborts", () => {
    const controller = new AbortController();
    const ctx = new ToolContext({ ...options, signal: controller.signal });
    controller.abort();
    assert.equal(ctx.signal.aborted, true);
    assert.equal(new ToolContext(options).signal.aborted, false);
  });

  test("a gate context holds its call", () => {
    const fields = { gateId: "g", instanceId: "a:u", turnId: "t", portId: "solve", attempt: 2 };
    assert.deepEqual({ ...new GateContext(fields) }, fields);
  });
});

describe("daemon replies", () => {
  const usage = {
    total_calls: 2,
    tokens_in: 10,
    tokens_cached: 5,
    tokens_cache_write: 1,
    tokens_out: 3,
    tokens_reasoning: 0,
    cache_hit_rate: 0.5,
    avg_latency_ms: 12.5,
    cost_microdollars: 7,
    total_cost_usd: 0.000007,
  };
  const parsedUsage = {
    totalCalls: 2,
    tokensIn: 10,
    tokensCached: 5,
    tokensCacheWrite: 1,
    tokensOut: 3,
    tokensReasoning: 0,
    cacheHitRate: 0.5,
    avgLatencyMs: 12.5,
    costMicrodollars: 7,
    totalCostUsd: 0.000007,
  };

  test("an empty instance object parses to Python's defaults", () => {
    assert.deepEqual(
      InstanceState.fromWire({}),
      new InstanceState({
        instanceId: "",
        templateId: "",
        lifecycle: "",
        resident: false,
        checkpointSeq: 0,
        latestEventSeq: 0,
        activeTurn: null,
        suspendedInteraction: null,
        usageSummary: null,
        chatUsage: null,
        lastTurnUsage: null,
        lastTurnId: null,
        context: null,
        idleCompactionDueAtMs: null,
        lastModelCallAtMs: null,
        promptCacheExpiresAtMs: null,
        raw: {},
      }),
    );
  });

  test("a full instance object parses and keeps raw untouched", () => {
    const raw = {
      instance_id: "a:u",
      template_id: "a",
      lifecycle: "suspended",
      resident: true,
      checkpoint_seq: 4,
      latest_event_seq: 9,
      active_turn: {
        turn_id: "t1",
        port_id: "chat",
        phase: "calling_model",
        step_index: 2,
        model_retries: 1,
        gate_retries: 0,
        started_at_ms: 100,
        spend: {
          spent_microdollars: 1,
          reserved_microdollars: 2,
          cap_microdollars: null,
          allowance_microdollars: 3,
          ceiling_microdollars: 4,
          wrapping_up: true,
        },
        tool: { call_id: "c1", name: "bash" },
        text: "Hel",
        text_stream_seq: 6,
      },
      suspended_interaction: {
        interaction_id: "int_1",
        kind: "tool_approval",
        prompt: "Run?",
        payload: { tool_name: "bash", args: { some_key: 1 } },
        on_steer: "Keep",
      },
      usage_summary: usage,
      chat_usage: { tokens_in: 2 },
      last_turn_usage: { tokens_in: 1 },
      last_turn_id: "turn_1",
      context: { tokens: 1, compaction_threshold: 2, context_window: 3 },
      idle_compaction_due_at_ms: 0,
      last_model_call_at_ms: 5,
      prompt_cache_expires_at_ms: 6,
      mailbox_queued: 1,
    };
    const state = InstanceState.fromWire(raw);
    assert.deepEqual(state.activeTurn, {
      turnId: "t1",
      portId: "chat",
      phase: "calling_model",
      stepIndex: 2,
      modelRetries: 1,
      gateRetries: 0,
      startedAtMs: 100,
      spend: {
        spentMicrodollars: 1,
        reservedMicrodollars: 2,
        capMicrodollars: null,
        allowanceMicrodollars: 3,
        ceilingMicrodollars: 4,
        wrappingUp: true,
      },
      tool: { callId: "c1", name: "bash" },
      text: "Hel",
      textStreamSeq: 6,
      raw: raw.active_turn,
    });
    assert.deepEqual(state.suspendedInteraction, {
      interactionId: "int_1",
      kind: "tool_approval",
      prompt: "Run?",
      payload: { tool_name: "bash", args: { some_key: 1 } },
      onSteer: "Keep",
    });
    assert.deepEqual(state.usageSummary, parsedUsage);
    assert.deepEqual(state.chatUsage, { tokensIn: 2 });
    assert.deepEqual(state.lastTurnUsage, { tokensIn: 1 });
    assert.equal(state.lastTurnId, "turn_1");
    assert.deepEqual(state.context, { tokens: 1, compactionThreshold: 2, contextWindow: 3 });
    assert.equal(state.idleCompactionDueAtMs, 0);
    assert.equal(state.promptCacheExpiresAtMs, 6);
    assert.deepEqual(state.raw, raw);
  });

  test("usage keeps its groups", () => {
    assert.deepEqual(usageSummaryFromWire({ ...usage, groups: [{ key: "opus", ...usage }] }), {
      ...parsedUsage,
      groups: [{ key: "opus", ...parsedUsage }],
    });
    assert.equal(usageSummaryFromWire(null), null);
    assert.equal(activeTurnFromWire(null), null);
  });

  test("an inspection of an unknown session has no instance", () => {
    assert.deepEqual(
      InstanceInspection.fromWire({ found: false, instance: null }),
      new InstanceInspection({
        found: false,
        instance: null,
        activeSubagents: 0,
        raw: { found: false, instance: null },
      }),
    );
    const found = InstanceInspection.fromWire({
      found: true,
      instance: { instance_id: "a:u" },
      active_subagents: 2,
    });
    assert.equal(found.instance?.instanceId, "a:u");
    assert.equal(found.activeSubagents, 2);
    assert.equal(found.pendingMessages, 0);
    assert.equal(found.blocked, null);
    const waiting = InstanceInspection.fromWire({
      found: false,
      instance: null,
      pending_messages: 3,
      blocked: { reason: "tools_missing", missing: ["lookup"], detail: "no lookup" },
    });
    assert.equal(waiting.pendingMessages, 3);
    assert.deepEqual(
      waiting.blocked,
      new Blocked({ reason: "tools_missing", missing: ["lookup"], detail: "no lookup" }),
    );
  });

  test("event records and pages parse", () => {
    const page = EventPage.fromWire({
      events: [
        { type: "user.message", event_seq: 3, turn_id: "t", data: { some_key: 1 } },
        { type: "turn.completed", event_seq: 4, turn_id: "t", durable: true, created_at_ms: 8 },
      ],
      latest_seq: 9,
      oldest_seq: 2,
    });
    assert.deepEqual(
      page.events[0],
      new EventRecord({
        type: "user.message",
        eventSeq: 3,
        turnId: "t",
        durable: true,
        createdAtMs: null,
        data: { some_key: 1 },
      }),
    );
    assert.deepEqual(
      page.events.map((event) => event.endsTurn),
      [false, true],
    );
    assert.deepEqual([page.nextCursor, page.latestSeq, page.oldestSeq], [4, 9, 2]);
    assert.equal(EventRecord.fromWire({ durable: null }).durable, false);
    const empty = EventPage.fromWire({ latest_seq: 9 });
    assert.deepEqual([empty.nextCursor, empty.oldestSeq], [null, 10]);
  });

  test("the smaller replies parse", () => {
    const entry = { seq: 1, kind: { UserInput: { payload: "hi" } }, principal: "ada" };
    assert.deepEqual(
      HistoryPage.fromWire({ entries: [entry], latest_seq: 1 }),
      new HistoryPage({ entries: [entry], latestSeq: 1 }),
    );
    assert.deepEqual(HistoryPage.fromWire({}), new HistoryPage({ entries: [], latestSeq: 0 }));
    assert.deepEqual(
      ResumeResult.fromWire({ turn_id: "t", replayed: true }),
      new ResumeResult({ turnId: "t", replayed: true }),
    );
    assert.deepEqual(
      CancelResult.fromWire({ cancelled: true }),
      new CancelResult({ cancelled: true, turnId: null }),
    );
    assert.equal(CancelResult.fromWire({ cancelled: true, turn_id: "t" }).turnId, "t");
    assert.deepEqual(
      WatchEvent.fromWire({ type: "message_delta", text: "x" }),
      new WatchEvent({
        type: "message_delta",
        turnId: null,
        data: { type: "message_delta", text: "x" },
      }),
    );
    assert.deepEqual(
      compactionReportFromWire({ status: "compacted", joined: false, checkpoint_seq: 3 }),
      { status: "compacted", joined: false, checkpointSeq: 3 },
    );
    assert.deepEqual(compactionReportFromWire({ status: "failed", detail: "no model" }), {
      status: "failed",
      detail: "no model",
    });
  });

  test("daily spend reads its cap", () => {
    assert.deepEqual(
      DailySpend.fromWire({
        key: "alice",
        spent_microdollars: 5_200_000,
        cap_microdollars: 5_000_000,
        cap_source: "host",
        limit_reached: true,
        resets_in_ms: 1500,
      }),
      new DailySpend({
        key: "alice",
        spentUsd: 5.2,
        capUsd: 5,
        capSource: "host",
        limitReached: true,
        resetsInMs: 1500,
      }),
    );
    assert.equal(
      DailySpend.fromWire({ key: "a", cap_microdollars: "unlimited" }).capUsd,
      UNLIMITED,
    );
    assert.equal(DailySpend.fromWire({ key: "a" }).capUsd, UNLIMITED);
    assert.equal(DailySpend.fromWire({ key: "a", cap_microdollars: 0 }).capUsd, 0);
    assert.throws(() => DailySpend.fromWire({}), BorrilValueError);
  });
});

describe("BorrilEvent", () => {
  const event = (type: string, data: Record<string, unknown>) =>
    new BorrilEvent({ type, instanceId: "a:u", turnId: "t", data });

  test("reads deltas only from their own notifications", () => {
    assert.equal(event("stream.delta", { text_delta: "x" }).textDelta, "x");
    assert.equal(event("stream.delta", { text_delta: 1 }).textDelta, null);
    assert.equal(event("turn.completed", { text_delta: "x" }).textDelta, null);
    assert.equal(event("stream.reasoning_delta", { reasoning_delta: "y" }).reasoningDelta, "y");
    assert.equal(event("stream.delta", { reasoning_delta: "y" }).reasoningDelta, null);
  });

  test("tells stored events from live ones", () => {
    const stored = event("turn.completed", { event_seq: 4, durable: true, cost: { total_usd: 1 } });
    assert.deepEqual([stored.eventSeq, stored.durable, stored.isTerminal], [4, true, true]);
    assert.deepEqual(stored.cost, { total_usd: 1 });
    assert.equal(stored.usage, null);
    const live = event("stream.delta", {});
    assert.deepEqual([live.eventSeq, live.durable, live.isTerminal], [null, false, false]);
    for (const type of ["turn.suspended", "turn.gate_failed", "turn.failed"]) {
      assert.equal(event(type, {}).isTerminal, true);
    }
  });
});

describe("a second copy of the package", () => {
  const root = mkdtempSync(join(tmpdir(), "borril-types-copy-"));
  after(() => rmSync(root, { recursive: true, force: true }));

  const samples = (copy: typeof types) => ({
    ContentPart: copy.ContentPart.documentBytes(BYTES, { filename: "b.pdf" }),
    NotebookConfig: new copy.NotebookConfig({ sendFile: true }),
    SuspendResult: new copy.SuspendResult({ interactionId: "i", kind: "k", prompt: "p" }),
    GateResult: copy.GateResult.fail("no"),
    ResumeDecision: copy.ResumeDecision.approveForSession(),
  });
  type Name = keyof ReturnType<typeof samples>;
  const checks: Record<Name, (value: unknown) => boolean> = {
    ContentPart: types.isContentPart,
    NotebookConfig: types.isNotebookConfig,
    SuspendResult: types.isSuspendResult,
    GateResult: types.isGateResult,
    ResumeDecision: types.isResumeDecision,
  };
  const names = Object.keys(checks) as Name[];
  const own = samples(types);
  let copy: typeof types;
  let foreign: ReturnType<typeof samples>;

  before(async () => {
    const source = fileURLToPath(new URL("..", import.meta.url));
    cpSync(join(source, "src"), join(root, "src"), { recursive: true });
    cpSync(join(source, "package.json"), join(root, "package.json"));
    copy = await import(pathToFileURL(join(root, "src", "types.ts")).href);
    foreign = samples(copy);
  });

  test("makes values this copy recognises, and only as themselves", () => {
    assert.equal(foreign.ContentPart instanceof ContentPart, false);
    for (const name of names) {
      for (const other of names) {
        assert.equal(checks[name](own[other]), name === other, `${name} on ${other}`);
        assert.equal(checks[name](foreign[other]), name === other, `${name} on ${other}`);
      }
      for (const value of [null, undefined, true, "x", {}, { ...own[name] }, own[name].toWire()]) {
        assert.equal(checks[name](value), false, name);
      }
    }
  });

  test("a template sends the notebook of either copy in full", () => {
    const fields = {
      id: "a",
      persona: "",
      modelPolicy: new copy.ModelPolicy({ primary: new copy.ModelRef(SONNET) }),
      ports: [],
    };
    const wire = { ...TEMPLATE_WIRE, notebook: { send_file: true } };
    const mixed = new Template({ ...fields, notebook: foreign.NotebookConfig });
    const reversed = new copy.Template({ ...fields, notebook: own.NotebookConfig });
    assert.deepEqual(mixed.toWire(), wire);
    assert.deepEqual(reversed.toWire(), wire);
  });

  test("the brand stays out of fields and wire forms", () => {
    for (const name of names) {
      const wire = foreign[name].toWire();
      assert.deepEqual(wire, own[name].toWire());
      for (const value of [foreign[name], wire]) {
        assert.deepEqual(Object.getOwnPropertySymbols(value), []);
      }
    }
  });

  test("a brand version this copy does not know is an error", () => {
    for (const name of names) {
      const newer = Object.create(foreign[name], {
        [Symbol.for(`borril.${name}`)]: { value: 2 },
      }) as unknown;
      assert.throws(() => checks[name](newer), {
        name: "BorrilError",
        message: new RegExp(`two incompatible copies of the borril package .* this ${name} `),
      });
    }
  });
});

describe("errors", () => {
  test("rpcError picks the class for the code", () => {
    const plain = rpcError(-32000, "boom", { retry_after_ms: 5 });
    assert.equal(plain.constructor, BorrilRpcError);
    assert.ok(plain instanceof BorrilError);
    assert.deepEqual(
      [plain.code, plain.message, plain.data],
      [-32000, "boom", { retry_after_ms: 5 }],
    );
    assert.equal(String(plain), "Borril RPC error -32000: boom");
    assert.equal(rpcError(-32000, "boom").data, null);
    assert.equal(rpcError(-32007, "daily").constructor, BorrilRpcError);
    assert.equal(rpcError(-32008, "confirm", "text").constructor, BorrilRpcError);
  });

  test("a daily limit error carries the amounts", () => {
    const error = rpcError(-32007, "daily limit reached for user 'alice'", {
      key: "alice",
      spent_microdollars: 5_200_000,
      cap_microdollars: 5_000_000,
      resets_in_ms: 1500,
    });
    assert.ok(error instanceof BorrilDailyLimitError);
    assert.deepEqual(
      [error.key, error.spentUsd, error.capUsd, error.resetsInMs, error.code],
      ["alice", 5.2, 5, 1500, -32007],
    );
    assert.equal(String(error), "daily limit reached for user 'alice'");
    const bare = new BorrilDailyLimitError("m", {});
    assert.deepEqual([bare.key, bare.spentUsd, bare.capUsd, bare.resetsInMs], ["", 0, 0, 0]);
  });

  test("a confirmation error builds the confirmation to send", () => {
    const error = rpcError(-32008, "confirm", {
      dialog: { id: "d1", title: "Switch?", questions: [] },
      confirm_option: "switch",
    });
    assert.ok(error instanceof BorrilConfirmationRequired);
    assert.equal(error.dialog.title, "Switch?");
    assert.deepEqual(error.confirm().toWire(), { dialog_id: "d1", option: "switch" });
    assert.deepEqual(error.confirm("keep").toWire(), { dialog_id: "d1", option: "keep" });
    assert.deepEqual(error.confirm("").toWire(), { dialog_id: "d1", option: "" });
    assert.equal(String(error), "confirm");
    const bare = new BorrilConfirmationRequired("m", {});
    assert.deepEqual([bare.dialog.id, bare.confirmOption], ["", ""]);
  });

  test("a protocol error names both versions", () => {
    const error = new BorrilProtocolError("utilityModel", "0.17", "0.16");
    assert.equal(
      error.message,
      "utilityModel needs borrild protocol 0.17; this connection negotiated 0.16",
    );
    assert.deepEqual(
      [error.feature, error.required, error.negotiated],
      ["utilityModel", "0.17", "0.16"],
    );
  });

  test("turn errors carry their event", () => {
    const failed = new TurnFailed({ code: "ModelFatal", detail: "down", turnId: "t" });
    const turnError = new BorrilTurnError(failed);
    assert.equal(turnError.message, "Turn failed (ModelFatal): down");
    assert.equal(turnError.failed, failed);
    assert.deepEqual(
      [turnError.code, turnError.detail, turnError.turnId],
      ["ModelFatal", "down", "t"],
    );

    const suspended = new Suspended({
      interactionId: "i",
      kind: "k",
      prompt: "p",
      payload: { a_b: 1 },
      turnId: "t",
    });
    const waiting = new BorrilSuspendedError(suspended);
    assert.equal(waiting.message, "Turn suspended on interaction 'i' (k): p");
    assert.equal(waiting.suspended, suspended);
    assert.deepEqual(
      [waiting.interactionId, waiting.kind, waiting.prompt, waiting.payload, waiting.turnId],
      ["i", "k", "p", { a_b: 1 }, "t"],
    );
  });

  test("every error is named after its class and keeps its cause", () => {
    const cause = new Error("reset");
    const lost = new BorrilConnectionLost("borrild connection lost", { cause });
    assert.equal(lost.cause, cause);
    assert.ok(lost instanceof BorrilError);
    const suspended = new Suspended({ interactionId: "i", kind: "k" });
    const failed = new TurnFailed({ code: "c", detail: "d" });
    for (const error of [
      lost,
      new BorrilProtocolError("f", "1", "0"),
      new BorrilRpcError(1, "m"),
      new BorrilDailyLimitError("m", {}),
      new BorrilConfirmationRequired("m", {}),
      new BorrilTurnError(failed),
      new BorrilSuspendedError(suspended),
    ]) {
      assert.equal(error.name, error.constructor.name);
    }
  });
});
