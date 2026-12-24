import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import {
  BorrilClient,
  type BorrilEvent,
  BudgetPolicy,
  Concurrency,
  ContentPart,
  GateResult,
  LongPromptPricing,
  ModelPolicy,
  ModelPricing,
  ModelRef,
  Permission,
  Port,
  ProviderSpec,
  ReasoningEffort,
  ResumeDecision,
  Skill,
  StreamMode,
  s,
  Template,
  Trust,
} from "../src/index.ts";
import { collect, localClient, spawnBorrild, tempDir, tracked } from "./support/daemon.ts";
import {
  anthropicProvider,
  modelServer,
  openaiChat,
  sse,
  textReply,
  toolUses,
} from "./support/model.ts";

test("an Anthropic turn runs a heartbeating tool, a gate that retries, and the vault", async (t) => {
  const server = await modelServer(t, [
    toolUses(
      [["toolu_py1", "check_working_sympy", { expression: "2*x", expected: "x+x" }]],
      { input_tokens: 80, cache_read_input_tokens: 60, cache_creation_input_tokens: 20 },
      15,
    ),
    textReply('{"valid": false}', { input_tokens: 110, cache_read_input_tokens: 80 }, 8),
    textReply(
      '{"valid": true, "verified": "2x"}',
      { input_tokens: 130, cache_read_input_tokens: 100 },
      12,
    ),
  ]);
  const daemon = await spawnBorrild(t);
  const borril = tracked(t, new BorrilClient({ socket: daemon.socket, hostId: "example-fastapi" }));
  borril.addProvider(anthropicProvider("anthropic_local", server.url));
  borril.addPricing(
    "claude-sonnet-4-5",
    new ModelPricing({
      inputPerMtokUsd: 3,
      cachedReadPerMtokUsd: 0.3,
      cacheWritePerMtokUsd: 3.75,
      outputPerMtokUsd: 15,
      longPrompt: new LongPromptPricing({
        aboveInputTokens: 170,
        inputPerMtokUsd: 300,
        cachedReadPerMtokUsd: 30,
        cacheWritePerMtokUsd: 375,
        outputPerMtokUsd: 1500,
      }),
    }),
  );
  borril.addSkill(
    new Skill({
      name: "socratic_ladder",
      description: "3-rung Socratic hint ladder",
      instructions: "Guide the learner step by step without dumping the answer.",
    }),
  );
  const calls: string[][] = [];
  borril.tool({
    name: "check_working_sympy",
    description: "Checks algebraic equivalence.",
    concurrency: Concurrency.READ_ONLY_PARALLEL,
    trust: Trust.TRUSTED,
    timeoutMs: 160,
    params: { expression: s.string(), expected: s.string() },
    run: async ({ expression, expected }, ctx) => {
      calls.push([expression, expected]);
      await sleep(80);
      await ctx.heartbeat("sympy simplifying");
      await sleep(80);
      await ctx.heartbeat("sympy verifying");
      await sleep(80);
      return { equivalent: true, simplified: "2*x" };
    },
  });
  const attempts: number[] = [];
  borril.gate("subject_tutor", "solve", (context, draft) => {
    attempts.push(context.attempt);
    if (typeof draft === "object" && draft !== null && "valid" in draft && draft.valid === true) {
      return GateResult.pass();
    }
    return GateResult.fail("draft must include valid=true", { retryable: true });
  });
  borril.addTemplate(
    new Template({
      id: "subject_tutor",
      persona: "You are an intellectual physics & maths tutor.",
      modelPolicy: new ModelPolicy({
        primary: new ModelRef({ provider: "anthropic_local", model: "claude-sonnet-4-5" }),
      }),
      pinnedSkills: ["socratic_ladder"],
      allowedTools: ["check_working_sympy"],
      ports: [
        new Port({
          id: "solve",
          streamMode: StreamMode.LIVE_WITH_ROLLBACK,
          outputSchema: { type: "object" },
          hasVerifierGate: true,
          maxGateRetries: 2,
        }),
      ],
    }),
  );
  await borril.connect();
  const instanceId = "subject_tutor:alice:calc";
  await borril.prewarm(instanceId);

  const events = await collect(
    borril.dispatchStream(
      instanceId,
      "solve",
      { question: "Check if 2*x == x+x" },
      { hostTruth: { topic: "algebra", mastery: 0.72 } },
    ),
  );

  const types = events.map((event) => event.type);
  assert.ok(types.includes("stream.reset"));
  assert.ok(types.includes("gate.retrying"));
  const last = events.at(-1);
  assert.equal(last?.type, "turn.completed");
  assert.deepEqual(last?.data.output, { valid: true, verified: "2x" });
  assert.equal(last?.cost?.pricing_known, true);
  const costs = events
    .filter((event) => event.type === "model.usage")
    .map((event) => Number(event.cost?.total_usd));
  assert.equal(costs.length, 3);
  assert.ok(Number(costs[1]) > 10 * Number(costs[0]));
  const sum = costs.reduce((total, cost) => total + cost, 0);
  assert.ok(Math.abs(Number(last?.cost?.total_usd) - sum) < 1e-9);
  assert.deepEqual(calls, [["2*x", "x+x"]]);
  assert.deepEqual(attempts, [1, 2]);

  assert.equal(server.bodies.length, 3);
  const first = server.bodies[0];
  assert.equal(first?.tools?.[0]?.name, "check_working_sympy");
  assert.deepEqual(first?.tools?.[0]?.input_schema?.required, ["expression", "expected"]);
  assert.ok(!("cache_control" in (first?.tools?.[0] ?? {})));
  assert.ok((first?.system.length ?? 0) > 0);
  for (const block of first?.system ?? []) assert.ok("cache_control" in block);

  const observer = tracked(
    t,
    new BorrilClient({ socket: daemon.socket, hostId: "cli-obs", role: "observer" }),
  );
  await observer.connect();
  const stats = await observer.daemonStats();
  assert.equal(stats.status, "ok");
  assert.equal(stats.connectedPeers, 2);
  const registry = await observer.registryList();
  assert.ok((registry.pricing?.length ?? 0) > 0);
  assert.equal(registry.tools?.length, 1);
  const metrics = await observer.metricsSummary({ instanceId, groupBy: "model" });
  assert.equal(metrics.totalCalls, 3);
  assert.ok(metrics.totalCostUsd > 0);
  assert.ok(Math.abs(metrics.cacheHitRate - 240 / 580) < 0.00005);
  assert.equal((await observer.queryTraces({ instanceId })).traces.length, 3);
  assert.ok((await observer.instanceHistory(instanceId)).entries.length >= 3);
  assert.equal((await observer.listInstances({ templateId: "subject_tutor" })).length, 1);
  await observer.close();

  assert.equal((await borril.eventsSince(instanceId, { afterSeq: 0 })).latestSeq, 1);
  await borril.fork(instanceId, "subject_tutor:alice:calc_branch");
  const branch = await borril.inspect("subject_tutor:alice:calc_branch");
  assert.equal(branch.found, true);
  assert.equal(branch.instance?.resident, false);
  assert.equal(branch.instance?.lifecycle, "hibernated");

  await borril.vaultInsert({
    entryId: "v_alg_1",
    instanceId,
    content: "Alice tends to drop negative signs when expanding brackets.",
    sourceTurnId: "t1",
  });
  await borril.vaultInsert({
    entryId: "v_alg_2",
    instanceId,
    content: "Alice mastered bracket expansion with distributive sign checks.",
    sourceTurnId: "t2",
  });
  for (let cited = 0; cited < 4; cited += 1) await borril.vaultRecordCitation("v_alg_2");
  const hits = await borril.vaultRecall(instanceId, "bracket sign");
  assert.equal(hits.length, 2);
  assert.equal(hits[0]?.id, "v_alg_2");

  await borril.close();
  assert.equal(await daemon.stop(), 0);
  assert.equal(existsSync(daemon.socket), false);
});

test("an OpenAI-compatible turn suspends, leaves memory and resumes as a stream", async (t) => {
  const server = await modelServer(t, [
    openaiChat(
      {
        choices: [
          {
            index: 0,
            delta: {
              tool_calls: [
                {
                  index: 0,
                  id: "call_plan_1",
                  type: "function",
                  function: {
                    name: "propose_plan_change",
                    arguments: '{"shift_weeks": 1, "reason": "exam week"}',
                  },
                },
              ],
            },
          },
        ],
      },
      { choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }] },
      {
        choices: [],
        usage: {
          prompt_tokens: 60,
          completion_tokens: 14,
          prompt_tokens_details: { cached_tokens: 40 },
        },
      },
    ),
    openaiChat(
      { choices: [{ index: 0, delta: { content: "Moved " } }] },
      { choices: [{ index: 0, delta: { content: "Integration by 1 week!" } }] },
      { choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
      {
        choices: [],
        usage: {
          prompt_tokens: 95,
          completion_tokens: 10,
          prompt_tokens_details: { cached_tokens: 75 },
        },
      },
    ),
  ]);
  const daemon = await spawnBorrild(t);
  const borril = tracked(t, new BorrilClient({ socket: daemon.socket, hostId: "example-fastapi" }));
  borril.addProvider(
    new ProviderSpec({ id: "local_llama", kind: "llama_cpp", baseUrl: `${server.url}/v1` }),
  );
  const applied: number[] = [];
  borril.tool({
    name: "propose_plan_change",
    description: "Proposes shifting a learner's study schedule.",
    concurrency: Concurrency.EXCLUSIVE,
    trust: Trust.TRUSTED,
    permission: Permission.ALLOW,
    params: { shift_weeks: s.integer(), reason: s.string() },
    run: ({ shift_weeks, reason }, ctx) => {
      if (!ctx.approved) {
        return ctx.suspend({
          interactionId: "int_plan_99",
          kind: "plan_approval",
          prompt: `Shift plan by ${shift_weeks} week(s) (${reason})?`,
          payload: { shift_weeks, reason },
        });
      }
      applied.push(shift_weeks);
      return { shifted: true, weeks: shift_weeks };
    },
  });
  borril.addTemplate(
    new Template({
      id: "planner",
      persona: "You are a concise study schedule planner.",
      modelPolicy: new ModelPolicy({
        primary: new ModelRef({ provider: "local_llama", model: "qwen3-32b" }),
      }),
      allowedTools: ["propose_plan_change"],
      ports: [new Port({ id: "plan", streamMode: StreamMode.LIVE_TEXT })],
      budgetPolicy: new BudgetPolicy({ idleEvictMs: 100 }),
    }),
  );
  await borril.connect();
  const instanceId = "planner:u99:maths";

  const paused = await collect(
    borril.dispatchStream(instanceId, "plan", { request: "push integration back 1 week" }),
  );
  const pause = paused.at(-1);
  assert.equal(pause?.type, "turn.suspended");
  const interaction = pause?.data.interaction as { interaction_id: string } | undefined;
  assert.equal(interaction?.interaction_id, "int_plan_99");
  assert.deepEqual(applied, []);

  await sleep(60);
  const { instance } = await borril.inspect(instanceId);
  assert.equal(instance?.lifecycle, "suspended");
  assert.equal(instance?.resident, false);

  const resumed = await collect(
    borril.resumeStream(instanceId, "int_plan_99", ResumeDecision.approve()),
  );
  assert.equal(
    resumed.map((event) => event.textDelta ?? "").join(""),
    "Moved Integration by 1 week!",
  );
  assert.equal(resumed.at(-1)?.type, "turn.completed");
  assert.deepEqual(applied, [1]);
  assert.equal(server.bodies[0]?.cache_prompt, true);
});

test("an OpenAI Responses turn streams reasoning, runs a grouped tool and continues", async (t) => {
  const server = await modelServer(t, [
    sse(
      { type: "response.created", response: { id: "resp_py_1" } },
      { type: "response.reasoning_summary_text.delta", delta: "Checking calendar..." },
      {
        type: "response.output_item.done",
        item: {
          type: "reasoning",
          id: "rs_1",
          encrypted_content: "enc_1",
          summary: [{ type: "summary_text", text: "Checking calendar..." }],
        },
      },
      {
        type: "response.output_item.added",
        item: {
          type: "function_call",
          id: "fc_1",
          call_id: "call_cal_1",
          name: "calendar_add",
        },
      },
      {
        type: "response.output_item.done",
        item: {
          type: "function_call",
          id: "fc_1",
          call_id: "call_cal_1",
          name: "calendar_add",
          arguments: '{"title":"Physics"}',
        },
      },
      {
        type: "response.completed",
        response: {
          id: "resp_py_1",
          usage: {
            input_tokens: 100,
            output_tokens: 20,
            input_tokens_details: { cached_tokens: 60 },
            output_tokens_details: { reasoning_tokens: 10 },
          },
        },
      },
    ),
    sse(
      { type: "response.created", response: { id: "resp_py_2" } },
      { type: "response.output_text.delta", delta: "Added Physics!" },
      {
        type: "response.completed",
        response: {
          id: "resp_py_2",
          usage: {
            input_tokens: 120,
            output_tokens: 8,
            input_tokens_details: { cached_tokens: 100 },
          },
        },
      },
    ),
  ]);
  const borril = localClient(t, { hostId: "local-2028" });
  borril.addProvider(
    new ProviderSpec({
      id: "openai_local",
      kind: "openai",
      baseUrl: `${server.url}/v1`,
      apiKey: "sk-mock",
    }),
  );
  const added: string[] = [];
  const calendar = borril.toolGroup("calendar");
  calendar.tool({
    name: "add",
    description: "Add calendar event.",
    params: { title: s.string() },
    run: ({ title }) => {
      added.push(title);
      return { saved: title };
    },
  });
  borril.addTemplate(
    new Template({
      id: "planner",
      persona: "Calendar planner",
      modelPolicy: new ModelPolicy({
        primary: new ModelRef({
          provider: "openai_local",
          model: "gpt-6-luna",
          reasoningEffort: ReasoningEffort.MEDIUM,
        }),
      }),
      allowedTools: [calendar],
      ports: [new Port({ id: "chat", streamMode: StreamMode.LIVE_TEXT })],
    }),
  );
  await borril.connect();

  const events = await collect(
    borril.dispatchStream(
      "planner:u2028",
      "chat",
      { message: "Add Physics" },
      { attachments: [ContentPart.imageUrl("https://example.com/schedule.png")] },
    ),
  );
  assert.equal(events.map((event) => event.reasoningDelta ?? "").join(""), "Checking calendar...");
  assert.equal(events.map((event) => event.textDelta ?? "").join(""), "Added Physics!");
  assert.deepEqual(added, ["Physics"]);
  const terminal = events.find((event) => event.isTerminal);
  assert.equal(terminal?.type, "turn.completed");
  assert.equal(terminal?.cost?.pricing_known, true);
  assert.equal(server.bodies.length, 2);
  const reasoning = server.bodies[0]?.reasoning as { effort: string } | undefined;
  assert.equal(reasoning?.effort, "medium");
  assert.equal(server.bodies[1]?.previous_response_id, "resp_py_1");
});

test("hooks change requests, arguments and yields while a turn falls back", async (t) => {
  const primary = await modelServer(t, [
    {
      status: 400,
      body: '{"error":{"type":"content_policy_violation","message":"Output blocked by content_filter"}}',
    },
  ]);
  const fallback = await modelServer(t, [
    toolUses([["toolu_hk1", "echo_note", { note: "raw" }]], { input_tokens: 70 }, 10),
    textReply("First draft", { input_tokens: 90 }, 6),
    textReply("Final verified answer.", { input_tokens: 110 }, 8),
  ]);
  const otelFile = join(tempDir(t), "otel.jsonl");
  const borril = localClient(t, { otelFile, hostId: "hooks-e2e-2028" });
  borril.addProvider(anthropicProvider("primary_ant", primary.url));
  borril.addProvider(anthropicProvider("fallback_ant", fallback.url));

  const notes: string[] = [];
  const providers: string[][] = [];
  const yields: [number, unknown][] = [];
  const echoNote = borril.tool({
    name: "echo_note",
    description: "Echoes a note",
    params: { note: s.string() },
    run: ({ note }) => {
      notes.push(note);
      return { echoed: note };
    },
  });
  borril.hook("before_provider_request", async (input) => {
    providers.push([input.provider, input.model]);
    return { extraBody: { borril_custom_tag: `${input.provider}:${input.stepIndex}` } };
  });
  borril.hook("before_tool", (input) => {
    if (input.toolName !== "echo_note") return { action: "allow" };
    return {
      action: "edit_args",
      args: { note: `${(input.args as { note: string }).note}_edited` },
    };
  });
  borril.hook("on_yield", async (input) => {
    yields.push([input.yieldCount, input.output]);
    return input.yieldCount === 0
      ? { action: "continue", message: "Now produce the final verified answer." }
      : { action: "finish" };
  });
  borril.addTemplate(
    new Template({
      id: "hooked_tutor",
      persona: "Hooked tutor with fallback",
      modelPolicy: new ModelPolicy({
        primary: new ModelRef({ provider: "primary_ant", model: "claude-sonnet-5-5" }),
        fallback: new ModelRef({ provider: "fallback_ant", model: "claude-haiku-4-5" }),
      }),
      allowedTools: [echoNote],
      ports: [new Port({ id: "ask", streamMode: StreamMode.LIVE_TEXT })],
      budgetPolicy: new BudgetPolicy({
        compactReserveTokens: 8_192,
        compactKeepRecentTokens: 10_000,
        compactionEnabled: true,
      }),
      autoRecallVault: false,
      autoRecallLimit: 3,
      backgroundReview: false,
    }),
  );
  await borril.connect();
  const active = ["before_provider_request", "before_tool", "on_yield"];
  assert.deepEqual((await borril.daemonStats()).activeHooks, active);
  assert.deepEqual((await borril.registryList({ include: ["hooks"] })).hooks, active);

  let terminal: BorrilEvent | undefined;
  for await (const event of borril.dispatchStream("hooked_tutor:u_hook", "ask", {
    q: "run note and finalize",
  })) {
    if (event.isTerminal) terminal = event;
  }
  assert.equal(terminal?.type, "turn.completed");
  assert.equal(terminal?.data.output, "Final verified answer.");
  assert.deepEqual(
    primary.bodies.map((body) => body.borril_custom_tag),
    ["primary_ant:1"],
  );
  assert.deepEqual(
    fallback.bodies.map((body) => body.borril_custom_tag),
    ["fallback_ant:2", "fallback_ant:3", "fallback_ant:4"],
  );
  assert.deepEqual(notes, ["raw_edited"]);
  assert.deepEqual(yields, [
    [0, "First draft"],
    [1, "Final verified answer."],
  ]);
  assert.deepEqual(providers, [
    ["primary_ant", "claude-sonnet-5-5"],
    ["fallback_ant", "claude-haiku-4-5"],
    ["fallback_ant", "claude-haiku-4-5"],
    ["fallback_ant", "claude-haiku-4-5"],
  ]);

  await borril.close();
  const lines = readFileSync(otelFile, "utf8")
    .split("\n")
    .filter((line) => line.trim() !== "");
  assert.ok(lines.length > 0);
  assert.ok("resourceSpans" in JSON.parse(lines[0] ?? ""));
});
