import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { afterEach, beforeEach, describe, test } from "node:test";
import { attach, BorrilClient } from "../src/client.ts";
import { principalStorage, StreamClosed } from "../src/connection.ts";
import { Confirmation } from "../src/dialogs.ts";
import { Profile, UNLIMITED } from "../src/limits.ts";
import type { ProactiveEvent } from "../src/proactive.ts";
import type { Reply } from "../src/replies.ts";
import { Sandbox } from "../src/sandbox.ts";
import {
  Blocked,
  BorrilConnectionLost,
  BorrilEvent,
  BorrilRpcError,
  ContentPart,
  ModelPricing,
  ModelRef,
  PermissionMode,
  ReasoningEffort,
  ResumeDecision,
  RuleScope,
} from "../src/types.ts";
import { BorrilNotFoundError, BorrilTimeoutError, BorrilValueError } from "../src/wire.ts";

type Wire = Record<string, unknown>;

interface Call {
  method: string;
  params: Wire;
  timeout: number | "default" | "wait";
}

const ALICE = "bot:alice";

function stub(answer: (method: string, params: Wire) => Wire | Promise<Wire> = () => ({})) {
  const client = new BorrilClient();
  const calls: Call[] = [];
  const principals: (string | undefined)[] = [];
  client._writer = new PassThrough();
  client._rpc = async (method, params, options) => {
    const timeoutMs = options?.timeoutMs;
    calls.push({
      method,
      params,
      timeout: timeoutMs === undefined ? "default" : timeoutMs === null ? "wait" : timeoutMs,
    });
    principals.push(principalStorage.getStore());
    return answer(method, params);
  };
  return { client, calls, principals, methods: () => calls.map((call) => call.method) };
}

function event(type: string, turnId: string, data: Wire = {}): BorrilEvent {
  return new BorrilEvent({ type, instanceId: ALICE, turnId, data });
}

const PARSEABLE: Wire = {
  mode: "ask",
  schedule: { schedule_id: "s" },
  doc: {
    instance_id: ALICE,
    path: "a.md",
    content: "text",
    byte_len: 4,
    rev: "r1",
    pinned: false,
    last_writer: "user",
    created_at_ms: 1,
    updated_at_ms: 1,
  },
  key: "alice",
  subagent_id: "sub",
};

const SESSION = { template_id: "bot", key: "alice" };

const REQUESTS: [string, (client: BorrilClient) => Promise<unknown>, Call][] = [
  ["daemonStats", (c) => c.daemonStats(), sent("daemon.stats", {})],
  ["registryList", (c) => c.registryList(), sent("registry.list", {})],
  [
    "registryList include",
    (c) => c.registryList({ include: ["tools", "catalog"] }),
    sent("registry.list", { include: ["tools", "catalog"] }),
  ],
  [
    "listInstances",
    (c) => c.listInstances(),
    sent("instance.list", { resident_only: false, limit: 100, offset: 0 }),
  ],
  [
    "listInstances filters",
    (c) =>
      c.listInstances({
        templateId: "bot",
        lifecycle: "suspended",
        residentOnly: true,
        limit: 5,
        offset: 2,
        key: "alice",
      }),
    sent("instance.list", {
      ...SESSION,
      lifecycle: "suspended",
      resident_only: true,
      limit: 5,
      offset: 2,
    }),
  ],
  [
    "instanceHistory",
    (c) => c.instanceHistory(ALICE),
    sent("instance.history", { instance_id: ALICE, after_seq: 0, limit: 100 }),
  ],
  [
    "instanceHistory page",
    (c) => c.instanceHistory(ALICE, { afterSeq: 4, limit: 7 }),
    sent("instance.history", { instance_id: ALICE, after_seq: 4, limit: 7 }),
  ],
  ["queryTraces", (c) => c.queryTraces(), sent("trace.query", { limit: 100 })],
  [
    "queryTraces filters",
    (c) =>
      c.queryTraces({
        instanceId: ALICE,
        rootTurnId: "r",
        turnId: "t",
        eventType: "e",
        sinceMs: 0,
        untilMs: 2,
        afterId: 3,
        limit: 4,
      }),
    sent("trace.query", {
      instance_id: ALICE,
      root_turn_id: "r",
      turn_id: "t",
      event_type: "e",
      since_ms: 0,
      until_ms: 2,
      after_id: 3,
      limit: 4,
    }),
  ],
  ["metricsSummary", (c) => c.metricsSummary(), sent("metrics.summary", {})],
  [
    "metricsSummary filters",
    (c) =>
      c.metricsSummary({
        instanceId: ALICE,
        templateId: "bot",
        rootTurnId: "r",
        sinceMs: 1,
        untilMs: 2,
        groupBy: "model",
      }),
    sent("metrics.summary", {
      instance_id: ALICE,
      template_id: "bot",
      root_turn_id: "r",
      since_ms: 1,
      until_ms: 2,
      group_by: "model",
    }),
  ],
  [
    "getArtifact",
    (c) => c.getArtifact("a1"),
    sent("artifact.get", { artifact_id: "a1", byte_offset: 0, max_bytes: 1_048_576 }),
  ],
  [
    "getArtifact range",
    (c) => c.getArtifact("a1", { byteOffset: 3, maxBytes: 9 }),
    sent("artifact.get", { artifact_id: "a1", byte_offset: 3, max_bytes: 9 }),
  ],
  [
    "listArtifacts",
    (c) => c.listArtifacts(ALICE),
    sent("artifact.list", { instance_id: ALICE, limit: 100 }),
  ],
  [
    "listArtifacts turn",
    (c) => c.listArtifacts(ALICE, { turnId: "t", limit: 2 }),
    sent("artifact.list", { instance_id: ALICE, limit: 2, turn_id: "t" }),
  ],
  ["prewarm", (c) => c.prewarm(ALICE), sent("instance.prewarm", { instance_id: ALICE })],
  [
    "dispatch",
    (c) => c.dispatch(ALICE, "chat", { message: "hi" }),
    sent("instance.dispatch", {
      instance_id: ALICE,
      port_id: "chat",
      payload: { message: "hi" },
      subscribe_deltas: true,
    }),
  ],
  [
    "dispatch options",
    (c) =>
      c.dispatch(
        ALICE,
        "chat",
        { someKey: null },
        {
          attachments: [ContentPart.fromText("note")],
          hostTruth: { planName: "pro" },
          idempotencyKey: "k",
          subscribeDeltas: false,
          streamId: "s1",
        },
      ),
    sent("instance.dispatch", {
      instance_id: ALICE,
      port_id: "chat",
      payload: { someKey: null },
      subscribe_deltas: false,
      stream_id: "s1",
      deliver: "caller",
      attachments: [{ type: "text", text: "note" }],
      host_truth: { planName: "pro" },
      idempotency_key: "k",
    }),
  ],
  [
    "dispatch deliver none",
    (c) => c.dispatch(ALICE, "chat", "x", { streamId: "s1", deliver: "none" }),
    sent("instance.dispatch", {
      instance_id: ALICE,
      port_id: "chat",
      payload: "x",
      subscribe_deltas: true,
      stream_id: "s1",
      deliver: "none",
    }),
  ],
  [
    "dispatch empty extras",
    (c) => c.dispatch(ALICE, "chat", "x", { attachments: [], hostTruth: {} }),
    sent("instance.dispatch", {
      instance_id: ALICE,
      port_id: "chat",
      payload: "x",
      subscribe_deltas: true,
      host_truth: {},
    }),
  ],
  [
    "dispatchLine",
    (c) => c.dispatchLine(ALICE, "chat", "/compact"),
    sent(
      "instance.dispatch",
      {
        instance_id: ALICE,
        port_id: "chat",
        payload: { message: "/compact" },
        subscribe_deltas: true,
        parse_commands: true,
      },
      "wait",
    ),
  ],
  [
    "dispatchLine options",
    (c) =>
      c.dispatchLine(ALICE, "chat", "hi", {
        idempotencyKey: "k",
        subscribeDeltas: false,
        streamId: "s1",
        deliver: "caller",
      }),
    sent(
      "instance.dispatch",
      {
        instance_id: ALICE,
        port_id: "chat",
        payload: { message: "hi" },
        subscribe_deltas: false,
        parse_commands: true,
        stream_id: "s1",
        deliver: "caller",
        idempotency_key: "k",
      },
      "wait",
    ),
  ],
  [
    "commandList",
    (c) => c.commandList({ templateId: "bot", instanceId: ALICE }),
    sent("command.list", { template_id: "bot", instance_id: ALICE }),
  ],
  [
    "commandInvoke",
    (c) => c.commandInvoke(ALICE, "compact"),
    sent("command.invoke", { instance_id: ALICE, name: "compact" }, "wait"),
  ],
  [
    "commandInvoke args",
    (c) => c.commandInvoke(ALICE, "new", { keepMe: 1 }),
    sent("command.invoke", { instance_id: ALICE, name: "new", args: { keepMe: 1 } }, "wait"),
  ],
  ["undo", (c) => c.undo(ALICE), sent("instance.undo", { instance_id: ALICE, turns: 1 })],
  [
    "undo turns",
    (c) => c.undo(ALICE, { turns: 3 }),
    sent("instance.undo", { instance_id: ALICE, turns: 3 }),
  ],
  ["redo", (c) => c.redo(ALICE), sent("instance.redo", { instance_id: ALICE })],
  [
    "checkpoints",
    (c) => c.checkpoints(ALICE),
    sent("instance.checkpoints", { instance_id: ALICE }),
  ],
  [
    "restoreFiles",
    (c) => c.restoreFiles(ALICE),
    sent("instance.restore_files", { instance_id: ALICE, dry_run: false }),
  ],
  [
    "restoreFiles options",
    (c) =>
      c.restoreFiles(ALICE, {
        to: { turnId: "t", side: "before" },
        dryRun: true,
        force: ["a.txt"],
      }),
    sent("instance.restore_files", {
      instance_id: ALICE,
      dry_run: true,
      to: { turn_id: "t", side: "before" },
      force: ["a.txt"],
    }),
  ],
  [
    "edit",
    (c) => c.edit(ALICE, "t0", "chat", { message: "new" }),
    sent("instance.edit", {
      instance_id: ALICE,
      turn_id: "t0",
      port_id: "chat",
      payload: { message: "new" },
      subscribe_deltas: true,
    }),
  ],
  [
    "edit options",
    (c) =>
      c.edit(ALICE, "t0", "chat", "new", {
        attachments: [ContentPart.fromText("note")],
        hostTruth: { a: 1 },
        subscribeDeltas: false,
        streamId: "s1",
      }),
    sent("instance.edit", {
      instance_id: ALICE,
      turn_id: "t0",
      port_id: "chat",
      payload: "new",
      subscribe_deltas: false,
      stream_id: "s1",
      deliver: "caller",
      attachments: [{ type: "text", text: "note" }],
      host_truth: { a: 1 },
    }),
  ],
  [
    "subscribe",
    (c) => c.subscribe(ALICE),
    sent("instance.subscribe", {
      instance_id: ALICE,
      after_seq: 0,
      subscribe_deltas: true,
      until_terminal: false,
    }),
  ],
  [
    "subscribe options",
    (c) =>
      c.subscribe(ALICE, {
        afterSeq: 5,
        turnId: "t",
        subscribeDeltas: false,
        untilTerminal: true,
        streamId: "s1",
      }),
    sent("instance.subscribe", {
      instance_id: ALICE,
      after_seq: 5,
      subscribe_deltas: false,
      until_terminal: true,
      turn_id: "t",
      stream_id: "s1",
    }),
  ],
  [
    "unsubscribe",
    (c) => c.unsubscribe("sub_1"),
    sent("instance.unsubscribe", { subscription_id: "sub_1" }),
  ],
  [
    "steer",
    (c) => c.steer(ALICE, "faster"),
    sent("instance.steer", { instance_id: ALICE, content: "faster" }),
  ],
  [
    "cancel",
    (c) => c.cancel(ALICE),
    sent("instance.cancel", { instance_id: ALICE, scope: "tree" }),
  ],
  [
    "cancel turn",
    (c) => c.cancel(ALICE, { scope: "turn", turnId: "t" }),
    sent("instance.cancel", { instance_id: ALICE, scope: "turn", turn_id: "t" }),
  ],
  [
    "resume",
    (c) => c.resume(ALICE, "i1", ResumeDecision.approve()),
    sent("instance.resume", {
      instance_id: ALICE,
      interaction_id: "i1",
      decision: ResumeDecision.approve().toWire(),
      subscribe_deltas: true,
    }),
  ],
  [
    "resume options",
    (c) =>
      c.resume(ALICE, "i1", ResumeDecision.reject("no"), {
        subscribeDeltas: false,
        streamId: "s1",
        deliver: "none",
        idempotencyKey: "k",
      }),
    sent("instance.resume", {
      instance_id: ALICE,
      interaction_id: "i1",
      decision: ResumeDecision.reject("no").toWire(),
      subscribe_deltas: false,
      stream_id: "s1",
      deliver: "none",
      idempotency_key: "k",
    }),
  ],
  [
    "fork",
    (c) => c.fork(ALICE, "bot:bob"),
    sent("instance.fork", { source_instance_id: ALICE, target_instance_id: "bot:bob" }),
  ],
  [
    "eventsSince",
    (c) => c.eventsSince(ALICE),
    sent("instance.events_since", { instance_id: ALICE, after_seq: 0, limit: 100 }),
  ],
  [
    "eventsSince page",
    (c) => c.eventsSince(ALICE, { afterSeq: 9, limit: 2 }),
    sent("instance.events_since", { instance_id: ALICE, after_seq: 9, limit: 2 }),
  ],
  ["inspect", (c) => c.inspect(ALICE), sent("instance.inspect", { instance_id: ALICE })],
  [
    "scheduleCreate at",
    (c) => c.scheduleCreate("bot", "alice", "wake", { at: new Date(1_700_000_000_000) }),
    sent("schedule.create", {
      ...SESSION,
      message: { message: "wake" },
      at_ms: 1_700_000_000_000,
    }),
  ],
  [
    "scheduleCreate delay",
    (c) =>
      c.scheduleCreate(
        "bot",
        "alice",
        { customKey: 1 },
        { delay: "2h", every: 1500, portId: "chat" },
      ),
    sent("schedule.create", {
      ...SESSION,
      message: { customKey: 1 },
      delay_ms: 7_200_000,
      every_ms: 1500,
      port_id: "chat",
    }),
  ],
  ["scheduleList", (c) => c.scheduleList("bot", "alice"), sent("schedule.list", SESSION)],
  [
    "scheduleCancel",
    (c) => c.scheduleCancel("bot", "alice", "s"),
    sent("schedule.cancel", { ...SESSION, schedule_id: "s" }),
  ],
  [
    "clientTokenIssue",
    (c) => c.clientTokenIssue("bot", "alice"),
    sent("client_token.issue", SESSION),
  ],
  [
    "clientTokenIssue options",
    (c) =>
      c.clientTokenIssue("bot", "alice", {
        allow: ["read"],
        show: ["reasoning"],
        ttl: "1h",
        principal: "al",
        hostTruth: { planName: "pro" },
      }),
    sent("client_token.issue", {
      ...SESSION,
      allow: ["read"],
      show: ["reasoning"],
      ttl_ms: 3_600_000,
      principal: "al",
      host_truth: { planName: "pro" },
    }),
  ],
  ["clientTokenList", (c) => c.clientTokenList("bot", "alice"), sent("client_token.list", SESSION)],
  [
    "clientTokenRevoke",
    (c) => c.clientTokenRevoke("bot", "alice"),
    sent("client_token.revoke", SESSION),
  ],
  [
    "clientTokenRevoke one",
    (c) => c.clientTokenRevoke("bot", "alice", "tok"),
    sent("client_token.revoke", { ...SESSION, token_id: "tok" }),
  ],
  ["subagentList", (c) => c.subagentList("bot", "alice"), sent("subagent.list", SESSION)],
  [
    "subagentResume",
    (c) => c.subagentResume("bot", "alice", "sub"),
    sent("subagent.resume", { ...SESSION, subagent_id: "sub" }, "wait"),
  ],
  [
    "subagentResume options",
    (c) => c.subagentResume("bot", "alice", "sub", { message: "go on", timeoutMs: 5000 }),
    sent("subagent.resume", { ...SESSION, subagent_id: "sub", message: "go on" }, 5000),
  ],
  [
    "subagentAnswer",
    (c) => c.subagentAnswer("bot", "alice", "sub", "i1", ResumeDecision.approve()),
    sent(
      "subagent.answer",
      {
        ...SESSION,
        subagent_id: "sub",
        interaction_id: "i1",
        decision: ResumeDecision.approve().toWire(),
      },
      "wait",
    ),
  ],
  [
    "subagentAnswer timeout",
    (c) =>
      c.subagentAnswer("bot", "alice", "sub", "i1", ResumeDecision.approve(), { timeoutMs: 5000 }),
    sent(
      "subagent.answer",
      {
        ...SESSION,
        subagent_id: "sub",
        interaction_id: "i1",
        decision: ResumeDecision.approve().toWire(),
      },
      5000,
    ),
  ],
  [
    "subagentStop",
    (c) => c.subagentStop("bot", "alice", "sub"),
    sent("subagent.stop", { ...SESSION, subagent_id: "sub" }),
  ],
  [
    "subagentDiscard",
    (c) => c.subagentDiscard("bot", "alice", "sub"),
    sent("subagent.discard", { ...SESSION, subagent_id: "sub" }),
  ],
  [
    "setTimezone",
    (c) => c.setTimezone("bot", "alice", "Europe/Berlin"),
    sent("instance.set_timezone", { ...SESSION, timezone: "Europe/Berlin" }),
  ],
  [
    "setTimezone clear",
    (c) => c.setTimezone("bot", "alice", null),
    sent("instance.set_timezone", { ...SESSION, timezone: null }),
  ],
  [
    "setPermissionMode",
    (c) => c.setPermissionMode("bot", "alice", PermissionMode.PLAN),
    sent("instance.set_permission_mode", { ...SESSION, mode: "plan" }),
  ],
  [
    "setPermissionMode clear",
    (c) => c.setPermissionMode("bot", "alice", null),
    sent("instance.set_permission_mode", { ...SESSION, mode: null }),
  ],
  [
    "permissionMode",
    (c) => c.permissionMode("bot", "alice"),
    sent("instance.permission_mode", SESSION),
  ],
  [
    "templatePermissionMode",
    (c) => c.templatePermissionMode("bot"),
    sent("template.permission_mode", { template_id: "bot" }),
  ],
  [
    "setTemplatePermissionMode",
    (c) => c.setTemplatePermissionMode("bot", PermissionMode.AUTO),
    sent("template.set_permission_mode", { template_id: "bot", mode: "auto", judge_model: null }),
  ],
  [
    "setTemplatePermissionMode judge",
    (c) => c.setTemplatePermissionMode("bot", "auto", { judgeModel: "p/m" }),
    sent("template.set_permission_mode", { template_id: "bot", mode: "auto", judge_model: "p/m" }),
  ],
  [
    "addPermissionRule",
    (c) => c.addPermissionRule("bot", "alice", "bash(ls*)"),
    sent("instance.add_permission_rule", { ...SESSION, scope: "conversation", rule: "bash(ls*)" }),
  ],
  [
    "addPermissionRule scope",
    (c) => c.addPermissionRule("bot", "alice", "bash(ls*)", { scope: RuleScope.DEVELOPER }),
    sent("instance.add_permission_rule", { ...SESSION, scope: "developer", rule: "bash(ls*)" }),
  ],
  [
    "removePermissionRule",
    (c) => c.removePermissionRule("bot", "alice", "bash(ls*)"),
    sent("instance.remove_permission_rule", {
      ...SESSION,
      scope: "conversation",
      rule: "bash(ls*)",
    }),
  ],
  [
    "permissionRules",
    (c) => c.permissionRules("bot", "alice"),
    sent("instance.permission_rules", SESSION),
  ],
  [
    "suggestRule",
    (c) => c.suggestRule("bot", "alice", "bash", { cmdLine: "ls" }),
    sent("instance.suggest_rule", { ...SESSION, tool_name: "bash", args: { cmdLine: "ls" } }),
  ],
  [
    "suggestRule interaction",
    (c) => c.suggestRule("bot", "alice", "bash", null, { interactionId: "i1" }),
    sent("instance.suggest_rule", {
      ...SESSION,
      tool_name: "bash",
      args: null,
      interaction_id: "i1",
    }),
  ],
  ["modelStatus", (c) => c.modelStatus("bot", "alice"), sent("instance.model", SESSION)],
  [
    "switchModel",
    (c) => c.switchModel("bot", "alice", "p/m"),
    sent("instance.switch_model", { ...SESSION, model: "p/m" }),
  ],
  [
    "switchModel options",
    (c) =>
      c.switchModel("bot", "alice", "p/m", {
        effort: ReasoningEffort.HIGH,
        confirm: new Confirmation({ dialogId: "d", option: "go" }),
      }),
    sent("instance.switch_model", {
      ...SESSION,
      model: "p/m",
      effort: "high",
      confirm: { dialog_id: "d", option: "go" },
    }),
  ],
  [
    "setReasoningEffort",
    (c) => c.setReasoningEffort("bot", "alice", ReasoningEffort.LOW),
    sent("instance.set_reasoning_effort", { ...SESSION, effort: "low" }),
  ],
  ["resetModel", (c) => c.resetModel("bot", "alice"), sent("instance.reset_model", SESSION)],
  [
    "resetModel confirm",
    (c) =>
      c.resetModel("bot", "alice", {
        confirm: new Confirmation({ dialogId: "d", option: "go" }),
      }),
    sent("instance.reset_model", { ...SESSION, confirm: { dialog_id: "d", option: "go" } }),
  ],
  ["instanceDelete", (c) => c.instanceDelete("bot", "alice"), sent("instance.delete", SESSION)],
  [
    "instanceDeleteKey",
    (c) => c.instanceDeleteKey("alice"),
    sent("instance.delete_key", { key: "alice" }),
  ],
  ["deleteAgent", (c) => c.deleteAgent("bot"), sent("agent.delete", { agent: "bot" })],
  ["userDailySpend", (c) => c.userDailySpend("alice"), sent("user.daily_spend", { key: "alice" })],
  [
    "userSetDailySpendCap",
    (c) => c.userSetDailySpendCap("alice", 2.5),
    sent("user.set_daily_spend_cap", { key: "alice", cap_microdollars: 2_500_000 }),
  ],
  [
    "userSetDailySpendCap unlimited",
    (c) => c.userSetDailySpendCap("alice", UNLIMITED),
    sent("user.set_daily_spend_cap", { key: "alice", cap_microdollars: "unlimited" }),
  ],
  [
    "userSetDailySpendCap clear",
    (c) => c.userSetDailySpendCap("alice", null),
    sent("user.set_daily_spend_cap", { key: "alice", cap_microdollars: null }),
  ],
  ["instanceExport", (c) => c.instanceExport("bot", "alice"), sent("instance.export", SESSION)],
  [
    "instanceCompact",
    (c) => c.instanceCompact("bot", "alice"),
    sent("instance.compact", SESSION, "wait"),
  ],
  [
    "instanceCompact instructions",
    (c) => c.instanceCompact("bot", "alice", { instructions: "keep names" }),
    sent("instance.compact", { ...SESSION, instructions: "keep names" }, "wait"),
  ],
  ["proactiveCheck", (c) => c.proactiveCheck("bot", "alice"), sent("proactive.check", SESSION)],
  [
    "proactiveCheck options",
    (c) => c.proactiveCheck("bot", "alice", { context: "rain", force: true }),
    sent("proactive.check", { ...SESSION, context: "rain", force: true }),
  ],
  [
    "sandboxWorkspace",
    (c) => c.sandboxWorkspace("bot", "alice"),
    sent("sandbox.workspace", SESSION),
  ],
  [
    "busSend",
    (c) => c.busSend(ALICE, "bot:bob", "chat", { anyKey: 1 }),
    sent("bus.send", {
      from_instance_id: ALICE,
      target_instance_id: "bot:bob",
      port_id: "chat",
      payload: { anyKey: 1 },
    }),
  ],
  [
    "notebookGet",
    (c) => c.notebookGet(ALICE, "a.md"),
    sent("notebook.get", { instance_id: ALICE, path: "a.md" }),
  ],
  [
    "notebookPut",
    (c) => c.notebookPut(ALICE, "a.md", "text"),
    sent("notebook.put", { instance_id: ALICE, path: "a.md", content: "text", pinned: false }),
  ],
  [
    "notebookPut options",
    (c) => c.notebookPut(ALICE, "a.md", "text", { pinned: true, expectedRev: "" }),
    sent("notebook.put", {
      instance_id: ALICE,
      path: "a.md",
      content: "text",
      pinned: true,
      expected_rev: "",
    }),
  ],
  [
    "notebookDelete",
    (c) => c.notebookDelete(ALICE, "a.md"),
    sent("notebook.delete", { instance_id: ALICE, path: "a.md" }),
  ],
  ["notebookList", (c) => c.notebookList(ALICE), sent("notebook.list", { instance_id: ALICE })],
  [
    "notebookList prefix",
    (c) => c.notebookList(ALICE, { prefix: "docs/" }),
    sent("notebook.list", { instance_id: ALICE, prefix: "docs/" }),
  ],
  [
    "notebookPinned",
    (c) => c.notebookPinned(ALICE),
    sent("notebook.pinned", { instance_id: ALICE }),
  ],
  ["notebookUsage", (c) => c.notebookUsage(ALICE), sent("notebook.usage", { instance_id: ALICE })],
  [
    "vaultInsert",
    (c) =>
      c.vaultInsert({
        entryId: "v1",
        instanceId: ALICE,
        content: "likes tea",
        sourceTurnId: "t",
      }),
    sent("vault.insert", vaultParams("vault:bot:alice", "likes tea")),
  ],
  [
    "vaultInsert options",
    (c) =>
      c.vaultInsert({
        entryId: "v1",
        instanceId: "vault:bot:alice",
        content: "likes tea",
        sourceTurnId: "t",
        category: "semantic",
        confidence: 0.5,
        createdAtMs: 7,
      }),
    sent("vault.insert", {
      ...vaultParams("vault:bot:alice", "likes tea"),
      category: "semantic",
      confidence: 0.5,
      created_at_ms: 7,
    }),
  ],
  [
    "vaultInsert namespace",
    (c) =>
      c.vaultInsert({
        entryId: "v1",
        instanceId: ALICE,
        content: "x",
        sourceTurnId: "t",
        namespace: "vault:bot:bob",
      }),
    sent("vault.insert", vaultParams("vault:bot:bob", "x")),
  ],
  [
    "vaultRecall",
    (c) => c.vaultRecall(ALICE, "tea"),
    sent("vault.recall", { instance_id: ALICE, query: "tea", limit: 10 }),
  ],
  [
    "vaultRecall limit",
    (c) => c.vaultRecall(ALICE, "tea", { limit: 3 }),
    sent("vault.recall", { instance_id: ALICE, query: "tea", limit: 3 }),
  ],
  [
    "vaultRecordCitation",
    (c) => c.vaultRecordCitation("v1"),
    sent("vault.record_citation", { entry_id: "v1" }),
  ],
];

function sent(method: string, params: Wire, timeout: Call["timeout"] = "default"): Call {
  return { method, params, timeout };
}

function vaultParams(namespace: string, content: string): Wire {
  return {
    id: "v1",
    namespace,
    category: "episodic",
    content,
    source_turn_id: "t",
    confidence: 1,
    citation_count: 0,
    last_cited_at_ms: null,
    created_at_ms: 0,
  };
}

describe("requests", () => {
  for (const [name, request, expected] of REQUESTS) {
    test(name, async () => {
      const { client, calls } = stub(() => PARSEABLE);
      await request(client);
      assert.deepEqual(calls, [expected], name);
    });
  }

  test("refuse bad arguments before anything is sent", async () => {
    const { client, calls } = stub(() => PARSEABLE);
    const refusals: [Promise<unknown>, RegExp][] = [
      [
        client.setPermissionMode("bot", "alice", "yolo" as PermissionMode),
        /'yolo' is not a valid PermissionMode/,
      ],
      [
        client.setTemplatePermissionMode("bot", "yolo" as PermissionMode),
        /'yolo' is not a valid PermissionMode/,
      ],
      [
        client.setReasoningEffort("bot", "alice", "huge" as ReasoningEffort),
        /'huge' is not a valid ReasoningEffort/,
      ],
      [
        client.switchModel("bot", "alice", "p/m", { effort: "huge" as ReasoningEffort }),
        /'huge' is not a valid ReasoningEffort/,
      ],
      [
        client.addPermissionRule("bot", "alice", "x", { scope: "world" as RuleScope }),
        /'world' is not a valid RuleScope/,
      ],
      [
        client.removePermissionRule("bot", "alice", "x", { scope: "world" as RuleScope }),
        /'world' is not a valid RuleScope/,
      ],
      [client.scheduleCreate("bot", "alice", "x"), /give `at`, `delay` or `every`/],
      [
        client.scheduleCreate("bot", "alice", "x", { at: new Date(), delay: 1 }),
        /at most one of `at` and `delay`/,
      ],
      [
        client.subagentAnswer("bot", "alice", "sub", "i1", ResumeDecision.approveForSession()),
        /can't grant a tool for the session/,
      ],
    ];
    for (const [refused, message] of refusals) {
      await assert.rejects(refused, (error) => {
        assert.ok(error instanceof BorrilValueError, String(error));
        assert.match(error.message, message);
        return true;
      });
    }
    assert.deepEqual(calls, []);
  });
});

describe("replies", () => {
  test("daemonStats converts every field and keeps the reply", async () => {
    const raw = {
      status: "ok",
      ready: false,
      not_ready: "no agent is registered",
      recovery: {
        blocked_sessions: 2,
        blocked: [
          {
            agent: "shop",
            sessions: 2,
            reason: "agent_not_registered",
            missing: ["shop"],
            detail: "agent 'shop' is not registered",
          },
        ],
      },
      profile: "development",
      version: "0.3.0",
      protocol_version: "0.19",
      daemon_boot_id: "boot",
      pid: 7,
      uptime_ms: 12,
      connected_peers: 1,
      callback_peer_id: null,
      resident_instances: 2,
      active_turns: 3,
      active_subagents: 4,
      pending_host_callbacks: 5,
      max_inflight_requests: 64,
      reaped_orphans: ["bot:x"],
      active_hooks: ["before_tool"],
      registered_counts: {
        providers: 1,
        skills: 2,
        tools: 3,
        mounts: 4,
        templates: 5,
        pricing: 6,
        hooks: 7,
      },
      new_field: true,
    };
    assert.deepEqual(await stub(() => raw).client.daemonStats(), {
      status: "ok",
      ready: false,
      notReady: "no agent is registered",
      recovery: {
        blockedSessions: 2,
        blocked: [
          {
            agent: "shop",
            sessions: 2,
            blocked: new Blocked({
              reason: "agent_not_registered",
              missing: ["shop"],
              detail: "agent 'shop' is not registered",
            }),
          },
        ],
      },
      profile: "development",
      version: "0.3.0",
      protocolVersion: "0.19",
      daemonBootId: "boot",
      pid: 7,
      uptimeMs: 12,
      connectedPeers: 1,
      callbackPeerId: null,
      residentInstances: 2,
      activeTurns: 3,
      activeSubagents: 4,
      pendingHostCallbacks: 5,
      maxInflightRequests: 64,
      reapedOrphans: ["bot:x"],
      activeHooks: ["before_tool"],
      registeredCounts: raw.registered_counts,
      raw,
    });
  });

  test("registryList converts each section and leaves out the others", async () => {
    const template = {
      id: "bot",
      version: "1",
      persona: "Help.",
      model_policy: { primary: { provider: "p", model: "m", reasoning_effort: "low" } },
      tools: [{ name: "a" }],
      ports: [{ id: "chat" }],
      allowed_subagents: ["helper"],
      plugins: ["coding"],
    };
    const raw = {
      providers: [
        {
          id: "p",
          kind: "scripted",
          base_url: null,
          has_api_key: false,
          capabilities: {
            supports_ws_continuation: false,
            cache_mode: "ImplicitPrefix",
            default_cache_ttl_secs: 300,
            idle_compaction_ttl_secs: null,
            extended_cache_ttl_secs: 3600,
            max_cache_breakpoints: 4,
            supports_mid_convo_system_deltas: true,
            supports_incremental_tools: true,
            max_context_tokens: 1000,
            max_output_tokens: 100,
          },
        },
      ],
      mounts: [{ id: "gh", transport: "http", target: "https://x", trusted: false, tools: ["q"] }],
      templates: [template],
      plugins: [
        {
          name: "coding",
          description: "Code.",
          tools: ["bash"],
          skills: [],
          instructions: "",
          hooks: true,
          source: "builtin",
        },
      ],
      pricing: [
        {
          model_pattern: "p:m",
          pricing: {
            input_per_mtok_usd: 1,
            cached_read_per_mtok_usd: 0.1,
            cache_write_per_mtok_usd: 1.25,
            output_per_mtok_usd: 5,
            reasoning_per_mtok_usd: null,
          },
        },
      ],
      hooks: ["before_tool"],
    };
    const listing = await stub(() => raw).client.registryList();
    assert.deepEqual(listing, {
      providers: [
        {
          id: "p",
          kind: "scripted",
          baseUrl: null,
          hasApiKey: false,
          capabilities: {
            supportsWsContinuation: false,
            cacheMode: "ImplicitPrefix",
            defaultCacheTtlMs: 300_000,
            idleCompactionTtlMs: null,
            extendedCacheTtlMs: 3_600_000,
            maxCacheBreakpoints: 4,
            supportsMidConvoSystemDeltas: true,
            supportsIncrementalTools: true,
            maxContextTokens: 1000,
            maxOutputTokens: 100,
          },
        },
      ],
      mounts: [{ id: "gh", transport: "http", target: "https://x", trusted: false, tools: ["q"] }],
      templates: [
        {
          id: "bot",
          version: "1",
          persona: "Help.",
          primaryModel: new ModelRef({
            provider: "p",
            model: "m",
            reasoningEffort: ReasoningEffort.LOW,
          }),
          tools: ["a"],
          ports: ["chat"],
          allowedSubagents: ["helper"],
          plugins: ["coding"],
          raw: template,
        },
      ],
      plugins: [
        {
          name: "coding",
          description: "Code.",
          tools: ["bash"],
          skills: [],
          instructions: "",
          hooks: true,
          source: "builtin",
        },
      ],
      pricing: [
        {
          modelPattern: "p:m",
          pricing: new ModelPricing({
            inputPerMtokUsd: 1,
            cachedReadPerMtokUsd: 0.1,
            cacheWritePerMtokUsd: 1.25,
            outputPerMtokUsd: 5,
          }),
        },
      ],
      hooks: ["before_tool"],
      raw,
    });
    assert.ok(!("tools" in listing));
  });

  test("dispatch returns the turn id", async () => {
    assert.equal(await stub(() => ({ turn_id: "t1" })).client.dispatch(ALICE, "chat", "x"), "t1");
  });

  test("dispatchLine tells a turn from a command", async () => {
    const turn = await stub(() => ({
      turn_id: "t1",
      queued_position: 2,
      deduplicated: true,
    })).client.dispatchLine(ALICE, "chat", "hi");
    assert.deepEqual(turn, {
      turnId: "t1",
      command: null,
      queuedPosition: 2,
      deduplicated: true,
    });
    const command = await stub(() => ({
      turn_id: null,
      command: {
        name: "compact",
        kind: "session",
        result: { checkpoint_seq: 4 },
        is_error: false,
      },
    })).client.dispatchLine(ALICE, "chat", "/compact");
    assert.deepEqual(command, {
      turnId: null,
      command: {
        name: "compact",
        kind: "session",
        result: { checkpoint_seq: 4 },
        switchTo: null,
        isError: false,
      },
      queuedPosition: null,
      deduplicated: false,
    });
  });

  test("commandList keeps argument schemas untouched", async () => {
    const args_schema = { type: "object", properties: { user_name: { type: "string" } } };
    const [info] = await stub(() => ({
      commands: [{ name: "go", description: "Go.", kind: "handler", source: "host", args_schema }],
    })).client.commandList({ templateId: "bot" });
    assert.deepEqual(info, {
      name: "go",
      description: "Go.",
      kind: "handler",
      source: "host",
      plugin: null,
      argsSchema: args_schema,
      argHint: null,
    });
  });

  test("undo and edit report side effects", async () => {
    const wire = {
      op_id: "op",
      marker_seq: 9,
      from_seq: 3,
      to_seq: 8,
      turn_ids: ["t1"],
      side_effects: [
        { kind: "tool_call", turn_id: "t1", call_id: "c", tool_name: "bash", is_error: true },
        {
          kind: "profile_patch",
          turn_id: "t1",
          patch: { Retire: { slot: "facts", key: "user_name" } },
        },
      ],
    };
    const report = {
      opId: "op",
      markerSeq: 9,
      fromSeq: 3,
      toSeq: 8,
      turnIds: ["t1"],
      sideEffects: [
        { kind: "tool_call", turnId: "t1", callId: "c", toolName: "bash", isError: true },
        {
          kind: "profile_patch",
          turnId: "t1",
          patch: { Retire: { slot: "facts", key: "user_name" } },
        },
      ],
    };
    assert.deepEqual(await stub(() => wire).client.undo(ALICE), report);
    assert.deepEqual(await stub(() => wire).client.redo(ALICE), report);
    const { client } = stub(() => ({ turn_id: "t2", undone: wire }));
    assert.deepEqual(await client.edit(ALICE, "t1", "chat", "x"), {
      turnId: "t2",
      undone: report,
    });
  });

  test("checkpoints and restoreFiles", async () => {
    const { client } = stub((method) =>
      method === "instance.checkpoints"
        ? {
            checkpoints: [
              { turn_id: "t", at_ms: 5, before: true, after: false, changed: ["a.txt"] },
            ],
          }
        : {
            target: { turn_id: "t", side: "after" },
            changes: [{ path: "a.txt", kind: "modify" }],
            conflicts: ["b.txt"],
            skipped: [{ path: "vendor", reason: "nested_repository" }],
            applied: false,
          },
    );
    assert.deepEqual(await client.checkpoints(ALICE), [
      { turnId: "t", atMs: 5, before: true, after: false, changed: ["a.txt"] },
    ]);
    assert.deepEqual(await client.restoreFiles(ALICE), {
      target: { turnId: "t", side: "after" },
      changes: [{ path: "a.txt", kind: "modify" }],
      conflicts: ["b.txt"],
      skipped: [{ path: "vendor", reason: "nested_repository" }],
      applied: false,
    });
  });

  test("traces, metrics and artifacts", async () => {
    const totals = {
      total_calls: 1,
      tokens_in: 2,
      tokens_cached: 3,
      tokens_cache_write: 4,
      tokens_out: 5,
      tokens_reasoning: 6,
      cache_hit_rate: 0.5,
      avg_latency_ms: 7.5,
      cost_microdollars: 8,
      total_cost_usd: 0.000008,
    };
    const converted = {
      totalCalls: 1,
      tokensIn: 2,
      tokensCached: 3,
      tokensCacheWrite: 4,
      tokensOut: 5,
      tokensReasoning: 6,
      cacheHitRate: 0.5,
      avgLatencyMs: 7.5,
      costMicrodollars: 8,
      totalCostUsd: 0.000008,
    };
    const summary = {
      artifact_id: "a1",
      instance_id: ALICE,
      turn_id: "t",
      bookmark_key: null,
      content_type: "text/plain",
      byte_len: 4,
      sha256: "f00",
      created_at_ms: 1,
    };
    const convertedSummary = {
      artifactId: "a1",
      instanceId: ALICE,
      turnId: "t",
      bookmarkKey: null,
      contentType: "text/plain",
      byteLen: 4,
      sha256: "f00",
      createdAtMs: 1,
    };
    const { client } = stub((method) => {
      switch (method) {
        case "metrics.summary":
          return { ...totals, groups: [{ key: "m", ...totals }] };
        case "artifact.list":
          return { artifacts: [summary] };
        case "artifact.get":
          return {
            found: true,
            artifact: {
              ...summary,
              content: "te",
              byte_offset: 0,
              truncated: true,
              next_offset: 2,
            },
          };
        default:
          return {
            traces: [
              {
                id: 3,
                instance_id: ALICE,
                turn_id: "t",
                root_turn_id: "r",
                step_index: 1,
                event_type: "model_call",
                provider: "p",
                model: null,
                tokens_in: 1,
                tokens_cached: 2,
                tokens_cache_write: 3,
                tokens_out: 4,
                tokens_reasoning: 5,
                cost_microdollars: 6,
                latency_ms: 7,
                payload: { snake_key: 1 },
                created_at_ms: 8,
              },
            ],
            next_after_id: 3,
          };
      }
    });
    assert.deepEqual(await client.metricsSummary(), {
      ...converted,
      groups: [{ key: "m", ...converted }],
    });
    assert.deepEqual(await client.listArtifacts(ALICE), [convertedSummary]);
    assert.deepEqual(await client.getArtifact("a1"), {
      found: true,
      artifact: {
        ...convertedSummary,
        content: "te",
        byteOffset: 0,
        truncated: true,
        nextOffset: 2,
      },
    });
    assert.deepEqual(await client.queryTraces(), {
      traces: [
        {
          id: 3,
          instanceId: ALICE,
          turnId: "t",
          rootTurnId: "r",
          stepIndex: 1,
          eventType: "model_call",
          provider: "p",
          model: null,
          tokensIn: 1,
          tokensCached: 2,
          tokensCacheWrite: 3,
          tokensOut: 4,
          tokensReasoning: 5,
          costMicrodollars: 6,
          latencyMs: 7,
          payload: { snake_key: 1 },
          createdAtMs: 8,
        },
      ],
      nextAfterId: 3,
    });
    const missing = stub(() => ({ found: false, artifact: null })).client;
    assert.deepEqual(await missing.getArtifact("no"), { found: false, artifact: null });
  });

  test("subscribe reports the running turn", async () => {
    const raw = {
      ok: true,
      subscription_id: "sub_1",
      instance_id: ALICE,
      after_seq: 1,
      latest_seq: 4,
      oldest_seq: 2,
      active_turn_id: "t",
      active_turn: {
        turn_id: "t",
        state: "tools",
        tool: { call_id: "c", name: "bash" },
        text: "Hel",
        stream_seq: 3,
      },
    };
    assert.deepEqual(await stub(() => raw).client.subscribe(ALICE), {
      subscriptionId: "sub_1",
      instanceId: ALICE,
      afterSeq: 1,
      latestSeq: 4,
      oldestSeq: 2,
      activeTurnId: "t",
      activeTurn: {
        turnId: "t",
        state: "tools",
        tool: { callId: "c", name: "bash" },
        text: "Hel",
        streamSeq: 3,
      },
      raw,
    });
  });

  test("model status and switches", async () => {
    const wireModel = { provider: "p", model: "m", reasoning_effort: "high" };
    const model = new ModelRef({ provider: "p", model: "m", reasoningEffort: "high" });
    const { client } = stub((method) =>
      method === "instance.model"
        ? {
            current: wireModel,
            definition: { provider: "p", model: "m" },
            overridden: true,
            allowed: [
              { provider: "p", model: "m", priced: true },
              {
                provider: "p",
                model: "n",
                default_effort: "low",
                reasoning_efforts: ["low", "high"],
                priced: false,
              },
            ],
          }
        : {
            previous: wireModel,
            current: wireModel,
            overridden: false,
            context: { tokens: 1, compaction_threshold: 2, context_window: 3 },
            compacts_before_next_turn: true,
            cold_prefix_tokens: 0,
          },
    );
    assert.deepEqual(await client.modelStatus("bot", "alice"), {
      current: model,
      definition: new ModelRef({ provider: "p", model: "m" }),
      overridden: true,
      allowed: [
        { provider: "p", model: "m", defaultEffort: null, reasoningEfforts: [], priced: true },
        {
          provider: "p",
          model: "n",
          defaultEffort: "low",
          reasoningEfforts: ["low", "high"],
          priced: false,
        },
      ],
    });
    assert.deepEqual(await client.resetModel("bot", "alice"), {
      previous: model,
      current: model,
      overridden: false,
      context: { tokens: 1, compactionThreshold: 2, contextWindow: 3 },
      compactsBeforeNextTurn: true,
      coldPrefixTokens: 0,
      coldPrefixCostMicrodollars: null,
    });
  });

  test("proactiveCheck fills what the outcome has", async () => {
    const raw = {
      outcome: "declined",
      usage: {
        input_tokens: 1,
        cached_read_tokens: 2,
        cache_write_tokens: 3,
        cache_write_1h_tokens: 1,
        output_tokens: 4,
        reasoning_tokens: 5,
      },
      well_formed: false,
      instance_id: ALICE,
    };
    const { usage, ...rest } = await stub(() => raw).client.proactiveCheck("bot", "alice");
    assert.deepEqual(rest, {
      outcome: "declined",
      instanceId: ALICE,
      turnId: null,
      message: null,
      wellFormed: false,
      reason: null,
      error: null,
      checkId: null,
      raw,
    });
    assert.equal(usage?.cachedReadTokens, 2);
    assert.equal(usage?.cacheWrite1hTokens, 1);
    assert.equal(usage?.reasoningTokens, 5);
  });

  test("deletions and exports", async () => {
    const report = {
      instance_id: ALICE,
      existed: true,
      history_entries: 1,
      messages: 2,
      events: 3,
      vault_entries: 4,
      notebook_documents: 8,
      artifacts: 5,
      traces: 6,
      schedules: 7,
      subagents: ["helper:s"],
    };
    const converted = {
      instanceId: ALICE,
      existed: true,
      historyEntries: 1,
      messages: 2,
      events: 3,
      vaultEntries: 4,
      notebookDocuments: 8,
      artifacts: 5,
      traces: 6,
      schedules: 7,
      subagents: ["helper:s"],
    };
    const exported = {
      instance_id: ALICE,
      template_id: "bot",
      key: "alice",
      exported_at_ms: 1,
      state: {
        lifecycle: "active",
        core_profile: { slots: { user_facts: {} } },
        compaction_summary: null,
        host_truth: { plan_name: "pro" },
        suspended: null,
        timezone: "Europe/Berlin",
        permission_mode: "plan",
        model_override: { provider: "scripted", model: "y", reasoning_effort: null },
        last_active_at_ms: 2,
        last_message_at_ms: null,
        updated_at_ms: 3,
      },
      history: [{ seq: 1, kind: { UserInput: { payload: { my_key: 1 } } } }],
      hidden_history_seqs: [1],
      messages: [{ status: "done", attempts: 1, envelope: { turn_id: "t" }, created_at_ms: 4 }],
      pending_steers: [{ content: "wait", timestamp_ms: 4, seq: 1 }],
      tool_receipts: [{ turn_id: "t", call_id: "c1", content: { id: 1 } }],
      notebook: [
        {
          instance_id: ALICE,
          path: "plan.md",
          content: "ship",
          byte_len: 4,
          rev: "0a1b2c3d",
          pinned: false,
          last_writer: "user",
          created_at_ms: 4,
          updated_at_ms: 4,
        },
      ],
      events: [{ instance_id: ALICE, event_seq: 1, turn_id: "t", event: "x", created_at_ms: 5 }],
      vault: [
        {
          id: "v",
          namespace: "vault:bot:alice",
          category: "episodic",
          content: "tea",
          source_turn_id: "t",
          confidence: 0.5,
          citation_count: 2,
          last_cited_at_ms: 6,
          created_at_ms: 7,
        },
      ],
      schedules: [{ schedule_id: "s", instance_id: ALICE }],
      artifacts: [{ artifact_id: "a", content: "body", trusted: true, byte_len: 4 }],
      traces: [{ id: 9 }],
      subagents: [
        {
          record: { subagent_id: "s", template_id: "helper" },
          export: { instance_id: "helper:s", state: null },
        },
      ],
    };
    const { client } = stub((method) => {
      if (method === "instance.export") return { instance_id: ALICE, export: exported };
      if (method === "instance.delete") return report;
      return { agent: "bot", key: "alice", deleted: [report] };
    });
    assert.deepEqual(await client.instanceDelete("bot", "alice"), converted);
    assert.deepEqual(await client.instanceDeleteKey("alice"), [converted]);
    assert.deepEqual(await client.deleteAgent("bot"), { agent: "bot", deleted: [converted] });

    const result = await client.instanceExport("bot", "alice");
    assert.ok(result);
    assert.equal(result.raw, exported);
    assert.equal(result.exportedAtMs, 1);
    assert.deepEqual(result.state?.coreProfile, { slots: { user_facts: {} } });
    assert.deepEqual(result.state?.hostTruth, { plan_name: "pro" });
    assert.equal(result.state?.lastMessageAtMs, null);
    assert.deepEqual(result.history, exported.history);
    assert.deepEqual(result.hiddenHistorySeqs, [1]);
    assert.deepEqual(result.messages, [
      { status: "done", attempts: 1, envelope: { turn_id: "t" }, createdAtMs: 4 },
    ]);
    assert.equal(result.events[0]?.eventSeq, 1);
    assert.equal(result.state?.permissionMode, "plan");
    assert.equal(result.state?.modelOverride?.model, "y");
    assert.deepEqual(result.pendingSteers, exported.pending_steers);
    assert.deepEqual(result.toolReceipts, exported.tool_receipts);
    assert.equal(result.notebook[0]?.path, "plan.md");
    assert.equal(result.notebook[0]?.content, "ship");
    assert.deepEqual(result.subagents[0]?.export.notebook, []);
    assert.equal(result.vault[0]?.lastCitedAtMs, 6);
    assert.equal(result.schedules[0]?.id, "s");
    assert.equal(result.artifacts[0]?.content, "body");
    assert.equal(result.artifacts[0]?.trusted, true);
    assert.equal(result.traces[0]?.id, 9);
    assert.equal(result.subagents[0]?.export.instanceId, "helper:s");
    assert.equal(result.subagents[0]?.export.state, null);

    const empty = stub(() => ({ instance_id: ALICE, export: null })).client;
    assert.equal(await empty.instanceExport("bot", "alice"), null);
  });

  test("small replies", async () => {
    const { client } = stub((method) => {
      const replies: Record<string, Wire> = {
        "instance.prewarm": { status: "ready" },
        "instance.steer": { action: "queued", applied: true },
        "instance.unsubscribe": { ok: true, removed: false },
        "instance.fork": { ok: true },
        "vault.insert": { ok: true, id: "v1" },
        "vault.record_citation": { ok: true },
        "bus.send": { turn_id: "t9" },
        "sandbox.workspace": { path: "/srv/w" },
        "instance.suggest_rule": { rule: null },
        "instance.set_timezone": { timezone: null },
        "notebook.get": { found: false, doc: null },
        "notebook.delete": {},
        "instance.permission_rules": { rules: [{ scope: "developer", rule: "a=deny" }] },
      };
      return replies[method] ?? {};
    });
    assert.deepEqual(await client.prewarm(ALICE), { status: "ready" });
    assert.deepEqual(await client.steer(ALICE, "x"), { action: "queued", applied: true });
    assert.deepEqual(await client.unsubscribe("s"), { ok: true, removed: false });
    assert.deepEqual(await client.fork(ALICE, "bot:b"), { ok: true });
    assert.deepEqual(
      await client.vaultInsert({ entryId: "v1", instanceId: ALICE, content: "", sourceTurnId: "" }),
      { ok: true, id: "v1" },
    );
    assert.deepEqual(await client.vaultRecordCitation("v1"), { ok: true });
    assert.equal(await client.busSend(ALICE, "bot:b", "chat", "x"), "t9");
    assert.equal(await client.sandboxWorkspace("bot", "alice"), "/srv/w");
    assert.equal(await client.suggestRule("bot", "alice", "bash", {}), null);
    assert.equal(await client.setTimezone("bot", "alice", null), null);
    assert.equal(await client.notebookGet(ALICE, "a"), null);
    assert.equal(await client.notebookDelete(ALICE, "a"), false);
    const rules = await client.permissionRules("bot", "alice");
    assert.deepEqual(
      rules.map(({ scope, rule }) => [scope, rule]),
      [["developer", "a=deny"]],
    );
  });
});

describe("streams", () => {
  function streaming(overrides: Record<string, (params: Wire) => Wire | Promise<Wire>> = {}) {
    const harness = stub((method, params) => {
      const override = overrides[method];
      if (override) return override(params);
      if (method === "instance.subscribe") return { subscription_id: "sub_1" };
      if (method === "instance.watch") return { watch_id: "watch_1" };
      if (method === "instance.dispatch" || method === "instance.resume") return { turn_id: "t1" };
      if (method === "instance.inspect") return { found: false, instance: null };
      return { ok: true, removed: true };
    });
    const { client } = harness;
    return {
      ...harness,
      push(...items: (BorrilEvent | StreamClosed)[]) {
        for (const slot of client._streams.values()) {
          for (const item of items) slot.queue.put(item);
        }
      },
      assertReleased() {
        assert.equal(client._streams.size, 0);
        assert.equal(client._subscribers.size, 0);
        assert.equal(client._watches.size, 0);
      },
    };
  }

  const settled = () => new Promise<void>((resolve) => setImmediate(resolve));

  test("dispatchStream yields its turn's events until the terminal one", async () => {
    const harness = streaming();
    const events = harness.client.dispatchStream(ALICE, "chat", { message: "hi" });
    assert.equal(harness.calls.length, 0);
    const first = events.next();
    await settled();
    harness.push(
      event("stream.delta", "other", { text_delta: "no" }),
      event("stream.delta", "t1", { text_delta: "Hi" }),
      event("turn.completed", "t1"),
      event("stream.delta", "t1", { text_delta: "late" }),
    );
    assert.equal((await first).value?.textDelta, "Hi");
    const seen: string[] = [];
    for await (const item of events) seen.push(item.type);
    assert.deepEqual(seen, ["turn.completed"]);
    const [dispatch, ...others] = harness.calls;
    assert.equal(dispatch?.params.deliver, "caller");
    assert.equal(typeof dispatch?.params.stream_id, "string");
    assert.deepEqual(others, []);
    harness.assertReleased();
  });

  test("resumeStream resumes with its own stream id", async () => {
    const harness = streaming();
    const events = harness.client.resumeStream(ALICE, "i1", ResumeDecision.approve(), {
      subscribeDeltas: false,
    });
    const first = events.next();
    await settled();
    harness.push(event("turn.completed", "t1"));
    assert.equal((await first).value?.type, "turn.completed");
    assert.equal((await events.next()).done, true);
    assert.equal(harness.calls[0]?.method, "instance.resume");
    assert.equal(harness.calls[0]?.params.subscribe_deltas, false);
    harness.assertReleased();
  });

  test("a refusal reaches only the caller, with and without a stopped stream", async () => {
    const unhandled: unknown[] = [];
    const listener = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", listener);
    try {
      const opened: [string, (client: BorrilClient) => AsyncGenerator<unknown>][] = [
        ["instance.subscribe", (client) => client.subscribeStream(ALICE)],
        ["instance.watch", (client) => client.watch(ALICE)],
        ["instance.dispatch", (client) => client.dispatchStream(ALICE, "chat", "x")],
        ["instance.resume", (client) => client.resumeStream(ALICE, "i1", ResumeDecision.approve())],
      ];
      for (const [method, open] of opened) {
        const refused = streaming({
          [method]: () => Promise.reject(new BorrilRpcError(-32015, "refused")),
        });
        await assert.rejects(open(refused.client).next(), /refused/);
        refused.assertReleased();

        const reply = Promise.withResolvers<Wire>();
        const stopped = streaming({ [method]: () => reply.promise });
        const events = open(stopped.client);
        const pending = events.next();
        await settled();
        await events.return(undefined);
        assert.equal((await pending).done, true);
        reply.reject(new BorrilRpcError(-32015, "refused late"));
        await settled();
        stopped.assertReleased();
      }
      await new Promise((resolve) => setTimeout(resolve, 20));
    } finally {
      process.off("unhandledRejection", listener);
    }
    assert.deepEqual(unhandled, []);
  });

  test("a refused dispatch releases the slot", async () => {
    const harness = streaming({
      "instance.dispatch": () => {
        throw new BorrilRpcError(-32000, "refused");
      },
    });
    const events = harness.client.dispatchStream(ALICE, "chat", "x");
    await assert.rejects(events.next(), /refused/);
    assert.equal((await events.next()).done, true);
    harness.assertReleased();
  });

  test("subscribeStream snapshot skips the text it already shows", async () => {
    const raw = {
      subscription_id: "sub_1",
      latest_seq: 4,
      active_turn: { turn_id: "t1", text: "Hel", stream_seq: 3 },
    };
    const harness = streaming({ "instance.subscribe": () => raw });
    const events = harness.client.subscribeStream(ALICE, { snapshot: true, untilTerminal: true });
    const { value: snapshot } = await events.next();
    assert.equal(snapshot?.type, "instance.subscribed");
    assert.equal(snapshot?.turnId, "t1");
    assert.deepEqual(snapshot?.data, raw);
    harness.push(
      event("stream.delta", "t1", { text_delta: "Hel", stream_seq: 3 }),
      event("stream.delta", "t1", { text_delta: "lo", stream_seq: 4 }),
      event("turn.completed", "t1"),
    );
    const seen: (string | null)[] = [];
    for await (const item of events) seen.push(item.textDelta);
    assert.deepEqual(seen, ["lo", null]);
    assert.equal(harness.methods().at(-1), "instance.unsubscribe");
    harness.assertReleased();
  });

  for (const turnId of [null, "t1", "t2"]) {
    test(`a reconnect yields a fresh snapshot before the text after it, of ${turnId ?? "any turn"}`, async () => {
      const delta = (text: string, seq: number) =>
        event("stream.delta", "t1", { text_delta: text, stream_seq: seq });
      const replies = [
        {
          subscription_id: "sub_1",
          active_turn: { turn_id: "t1", text: "Hel", stream_seq: 3 },
        },
        {
          subscription_id: "sub_2",
          active_turn: { turn_id: "t1", text: "Hello, wo", stream_seq: 2 },
        },
      ];
      const enqueue = (...deltas: BorrilEvent[]) => {
        const slot = harness.client._subscribers.get(ALICE)?.[0];
        assert.ok(slot);
        for (const item of deltas) harness.client._enqueueSubscriberEvent(slot, item);
      };
      let subscriptions = 0;
      const harness = streaming({
        "instance.subscribe": () => {
          subscriptions += 1;
          if (subscriptions === 2) enqueue(delta("wo", 1), delta("rld", 4));
          return replies[subscriptions - 1] ?? {};
        },
      });
      const events = harness.client.subscribeStream(ALICE, { snapshot: true, turnId });
      assert.deepEqual((await events.next()).value?.data, replies[0]);
      enqueue(delta("Hel", 3));
      await harness.client._resubscribe();
      const { value: again } = await events.next();
      assert.equal(again?.type, "instance.subscribed");
      assert.equal(again?.turnId, "t1");
      assert.deepEqual(again?.data, replies[1]);
      if (turnId !== "t2") assert.equal((await events.next()).value?.textDelta, "rld");
      await events.return();
      harness.assertReleased();
    });
  }

  test("a closed connection ends streams with its error, and watches quietly", async () => {
    const harness = streaming();
    const lost = harness.client.subscribeStream(ALICE);
    const pending = lost.next();
    await settled();
    harness.push(new StreamClosed(new BorrilConnectionLost("borrild connection lost")));
    await assert.rejects(pending, /borrild connection lost/);

    const closed = harness.client.dispatchStream(ALICE, "chat", "x").next();
    await settled();
    harness.push(new StreamClosed());
    await assert.rejects(closed, (error) => {
      assert.ok(error instanceof BorrilConnectionLost);
      assert.match(error.message, /connection closed before turn completed/);
      return true;
    });

    const watch = harness.client.watch(ALICE);
    const next = watch.next();
    await settled();
    harness.client._watches.get(ALICE)?.[0]?.queue.put(new StreamClosed());
    assert.equal((await next).done, true);
    assert.deepEqual(harness.methods(), [
      "instance.subscribe",
      "instance.unsubscribe",
      "instance.dispatch",
      "instance.watch",
    ]);
    harness.assertReleased();
  });

  test("an idle stream times out unless its turn still runs", async () => {
    let running = true;
    const harness = streaming({
      "instance.inspect": () => {
        const reply = {
          found: true,
          instance: { lifecycle: "active", active_turn: running ? { turn_id: "t1" } : null },
        };
        running = false;
        return reply;
      },
    });
    const events = harness.client.dispatchStream(ALICE, "chat", "x", { idleTimeoutMs: 20 });
    await assert.rejects(events.next(), (error) => {
      assert.ok(error instanceof BorrilTimeoutError);
      assert.equal(error.message, "no event within 0.02 seconds");
      return true;
    });
    assert.deepEqual(harness.methods(), [
      "instance.dispatch",
      "instance.inspect",
      "instance.inspect",
    ]);
    harness.assertReleased();
  });

  test("a turn that ends during the idle check still delivers its last event", async () => {
    for (const delayMs of [null, 20]) {
      const harness = streaming({
        "instance.inspect": () => {
          const end = () => harness.push(event("turn.completed", "t1"));
          if (delayMs === null) end();
          else setTimeout(end, delayMs);
          return { found: true, instance: { lifecycle: "active", active_turn: null } };
        },
      });
      const events = harness.client.dispatchStream(ALICE, "chat", "x", { idleTimeoutMs: 100 });
      assert.equal((await events.next()).value?.type, "turn.completed");
      assert.equal((await events.next()).done, true);
      harness.assertReleased();
    }
  });

  test("watch yields events as they arrive and unsubscribes on break", async () => {
    const harness = streaming();
    const events = harness.client.watch(ALICE);
    const first = events.next();
    await settled();
    harness.client._watches
      .get(ALICE)?.[0]
      ?.queue.put({ type: "message_delta", turn_id: "t1", text_delta: "x" });
    const { value } = await first;
    assert.equal(value?.type, "message_delta");
    assert.equal(value?.turnId, "t1");
    await events.return();
    assert.deepEqual(harness.calls.at(-1)?.params, { subscription_id: "watch_1" });
    harness.assertReleased();
  });

  const IDLE: [string, (client: BorrilClient, signal?: AbortSignal) => AsyncGenerator<unknown>][] =
    [
      [
        "subscribeStream",
        (client, signal) => client.subscribeStream(ALICE, { idleTimeoutMs: null, signal }),
      ],
      ["watch", (client, signal) => client.watch(ALICE, { signal })],
      [
        "dispatchStream",
        (client, signal) =>
          client.dispatchStream(ALICE, "chat", "x", { idleTimeoutMs: null, signal }),
      ],
      [
        "resumeStream",
        (client, signal) =>
          client.resumeStream(ALICE, "i1", ResumeDecision.approve(), {
            idleTimeoutMs: null,
            signal,
          }),
      ],
    ];

  for (const [name, open] of IDLE) {
    const subscribes = name === "subscribeStream" || name === "watch";

    test(`${name}: return() wakes a pending next() and releases the slot`, async () => {
      const harness = streaming();
      const events = open(harness.client);
      const pending = events.next();
      await settled();
      const ended = await events.return(undefined);
      assert.deepEqual(ended, { done: true, value: undefined });
      assert.deepEqual(await pending, { done: true, value: undefined });
      assert.deepEqual(await events.next(), { done: true, value: undefined });
      assert.equal(
        harness.methods().filter((m) => m === "instance.unsubscribe").length,
        +subscribes,
      );
      assert.ok(!harness.methods().includes("instance.cancel"));
      harness.assertReleased();
    });

    test(`${name}: await using wakes a pending next()`, async () => {
      const harness = streaming();
      const events = open(harness.client);
      const pending = events.next();
      await settled();
      await events[Symbol.asyncDispose]();
      assert.equal((await pending).done, true);
      harness.assertReleased();
    });

    test(`${name}: aborting rejects a pending next() with the reason`, async () => {
      const harness = streaming();
      const controller = new AbortController();
      const events = open(harness.client, controller.signal);
      const pending = events.next();
      await settled();
      const reason = new Error("client went away");
      controller.abort(reason);
      await assert.rejects(pending, (error) => error === reason);
      assert.equal((await events.next()).done, true);
      assert.equal(
        harness.methods().filter((m) => m === "instance.unsubscribe").length,
        +subscribes,
      );
      assert.ok(!harness.methods().includes("instance.cancel"));
      harness.assertReleased();
    });

    test(`${name}: an aborted signal rejects before anything is sent`, async () => {
      const harness = streaming();
      const reason = new Error("too late");
      const events = open(harness.client, AbortSignal.abort(reason));
      await assert.rejects(events.next(), (error) => error === reason);
      assert.deepEqual(harness.calls, []);
      harness.assertReleased();
    });
  }

  test("aborting between reads releases the slot at once", async () => {
    const harness = streaming();
    const controller = new AbortController();
    const events = harness.client.subscribeStream(ALICE, { signal: controller.signal });
    const first = events.next();
    await settled();
    harness.push(event("stream.delta", "t1", { text_delta: "a" }));
    await first;
    const reason = new Error("gone");
    controller.abort(reason);
    await settled();
    harness.assertReleased();
    assert.equal(harness.methods().at(-1), "instance.unsubscribe");
    await assert.rejects(events.next(), (error) => error === reason);
  });

  test("a stream that ends stops listening to its signal", async () => {
    const harness = streaming();
    const controller = new AbortController();
    const { signal } = controller;
    let listeners = 0;
    const add = signal.addEventListener.bind(signal);
    const remove = signal.removeEventListener.bind(signal);
    signal.addEventListener = (...args: Parameters<typeof add>) => {
      listeners += 1;
      add(...args);
    };
    signal.removeEventListener = (...args: Parameters<typeof remove>) => {
      listeners -= 1;
      remove(...args);
    };
    const events = harness.client.dispatchStream(ALICE, "chat", "x", { signal });
    const first = events.next();
    await settled();
    assert.equal(listeners, 1);
    harness.push(event("turn.completed", "t1"));
    await first;
    await events.next();
    assert.equal(listeners, 0);
  });

  test("a subscription confirmed after the consumer left is cancelled", async () => {
    for (const method of ["instance.subscribe", "instance.watch"]) {
      const reply = Promise.withResolvers<Wire>();
      const harness = streaming({ [method]: () => reply.promise });
      const events =
        method === "instance.watch"
          ? harness.client.watch(ALICE)
          : harness.client.subscribeStream(ALICE);
      const pending = events.next();
      await settled();
      await events.return();
      assert.equal((await pending).done, true);
      harness.assertReleased();
      reply.resolve({ subscription_id: "late", watch_id: "late" });
      await settled();
      assert.deepEqual(harness.calls.at(-1), {
        method: "instance.unsubscribe",
        params: { subscription_id: "late" },
        timeout: "default",
      });
    }
  });

  test("breaking and throwing out of a loop release the slot", async () => {
    const harness = streaming();
    const events = harness.client.subscribeStream(ALICE);
    setImmediate(() => harness.push(event("stream.delta", "t1")));
    await assert.rejects(async () => {
      for await (const _ of events) throw new Error("consumer failed");
    }, /consumer failed/);
    harness.assertReleased();
    const again = harness.client.subscribeStream(ALICE);
    setImmediate(() => harness.push(event("stream.delta", "t1")));
    for await (const _ of again) break;
    harness.assertReleased();
    assert.equal(harness.methods().filter((m) => m === "instance.unsubscribe").length, 2);
  });
});

describe("waitTurn", () => {
  test("pages until the turn ends", async () => {
    const pages = [
      [{ type: "turn.completed", event_seq: 3, turn_id: "other" }],
      [{ type: "turn.suspended", event_seq: 5, turn_id: "t1" }],
    ];
    const { client, calls } = stub(() => ({ events: pages.shift() ?? [], latest_seq: 5 }));
    const record = await client.waitTurn(ALICE, "t1", { pollIntervalMs: 1 });
    assert.equal(record.type, "turn.suspended");
    assert.deepEqual(
      calls.map((call) => call.params.after_seq),
      [0, 3],
    );
    assert.equal(calls[0]?.params.limit, 500);
  });

  test("gives up after its timeout", async () => {
    const { client } = stub(() => ({ events: [], latest_seq: 0 }));
    await assert.rejects(
      client.waitTurn(ALICE, "t1", { timeoutMs: 5, pollIntervalMs: 1 }),
      (error) => {
        assert.ok(error instanceof BorrilTimeoutError);
        assert.equal(error.message, "timed out waiting for terminal event on turn 't1'");
        return true;
      },
    );
  });
});

describe("_turnInProgress", () => {
  const cases: [string, Wire | null, Wire[], string | null, boolean][] = [
    ["nothing stored", null, [], "t1", false],
    ["a running turn", { lifecycle: "active", active_turn: { turn_id: "t1" } }, [], "t1", true],
    ["idle", { lifecycle: "active" }, [], "t1", false],
    ["queued", { lifecycle: "active", mailbox_queued: 1 }, [], "t1", true],
    ["claimed", { lifecycle: "active", mailbox_claimed: 1 }, [], "t1", true],
    ["suspended, any turn", { lifecycle: "suspended", mailbox_queued: 1 }, [], null, false],
    [
      "suspended on this turn",
      { lifecycle: "suspended", mailbox_queued: 1 },
      [{ event_seq: 1, turn_id: "t1" }],
      "t1",
      false,
    ],
    [
      "queued behind another suspension",
      { lifecycle: "suspended", mailbox_queued: 1 },
      [{ event_seq: 1, turn_id: "t0" }],
      "t1",
      true,
    ],
  ];
  for (const [name, instance, events, turnId, expected] of cases) {
    test(name, async () => {
      const { client } = stub((method) =>
        method === "instance.inspect"
          ? { found: instance !== null, instance }
          : { events, latest_seq: 1 },
      );
      assert.equal(await client._turnInProgress(ALICE, turnId), expected);
    });
  }

  test("a refusal counts as not running, a lost connection does not", async () => {
    const refused = stub(() => {
      throw new BorrilRpcError(-32000, "no");
    }).client;
    assert.equal(await refused._turnInProgress(ALICE, "t1"), false);
    const lost = stub(() => {
      throw new BorrilConnectionLost("gone");
    }).client;
    await assert.rejects(lost._turnInProgress(ALICE, "t1"), /gone/);
  });
});

describe("actingAs", () => {
  test("carries the principal on requests and nowhere else", async () => {
    const { client, principals } = stub(() => ({ turn_id: "t1" }));
    const alice = client.actingAs("alice@example.com");
    assert.ok(alice instanceof BorrilClient);
    assert.equal(await alice.dispatch(ALICE, "chat", "x"), "t1");
    await client.dispatch(ALICE, "chat", "x");
    await alice.actingAs("bob").steer(ALICE, "x");
    await Promise.all([alice.redo(ALICE), client.redo(ALICE)]);
    assert.deepEqual(principals, [
      "alice@example.com",
      undefined,
      "bob",
      "alice@example.com",
      undefined,
    ]);
    assert.equal(principalStorage.getStore(), undefined);
  });

  test("holds across a stream's reads and its cleanup", async () => {
    const { client, calls, principals } = stub((method) =>
      method === "instance.inspect"
        ? { found: true, instance: { active_turn: { turn_id: "t" } } }
        : { subscription_id: "sub_1" },
    );
    const events = client.actingAs("alice").subscribeStream(ALICE, { idleTimeoutMs: 10 });
    const first = events.next();
    setTimeout(() => {
      for (const slot of client._streams.values()) slot.queue.put(event("stream.delta", "t"));
    }, 40);
    await first;
    assert.equal(principalStorage.getStore(), undefined);
    await principalStorage.run("mallory", () => events.return());
    assert.ok(calls.some((call) => call.method === "instance.inspect"));
    assert.equal(calls.at(-1)?.method, "instance.unsubscribe");
    assert.deepEqual([...new Set(principals)], ["alice"]);
  });

  test("holds when another caller's abort ends the stream", async () => {
    const { client, calls, principals } = stub(() => ({ subscription_id: "sub_1" }));
    const controller = new AbortController();
    const events = client.actingAs("alice").subscribeStream(ALICE, { signal: controller.signal });
    const first = events.next();
    setImmediate(() => {
      for (const slot of client._streams.values()) slot.queue.put(event("stream.delta", "t"));
    });
    await first;
    principalStorage.run("mallory", () => controller.abort(new Error("gone")));
    await assert.rejects(events.next(), /gone/);
    assert.deepEqual(
      calls.map((call) => call.method),
      ["instance.subscribe", "instance.unsubscribe"],
    );
    assert.deepEqual(principals, ["alice", "alice"]);
  });

  test("every request method of a view carries the principal", async () => {
    for (const [name, request] of REQUESTS) {
      const { client, principals } = stub(() => PARSEABLE);
      await request(client.actingAs("alice"));
      assert.deepEqual(principals, ["alice"], name);
    }
  });

  test("shares state and leaves plain methods bound to the client", () => {
    const { client } = stub();
    const view = client.actingAs("alice");
    assert.equal(view.hostId, client.hostId);
    const { onProactive } = view;
    onProactive("bot", () => undefined);
    assert.equal(client._proactiveHandlers.get("bot")?.length, 1);
  });

  test("validates the principal", () => {
    const { client } = stub();
    for (const bad of ["", "a\nb", "a\u0085b", "x".repeat(257)]) {
      assert.throws(() => client.actingAs(bad), BorrilValueError);
    }
    assert.throws(() => client.actingAs(7 as unknown as string), BorrilValueError);
    client.actingAs("🙂".repeat(256));
  });
});

describe("unknown options", () => {
  const unknown = { nonsense: "secret" } as object;

  test("every request method refuses them before it sends anything", async () => {
    const { client, calls } = stub();
    const approve = ResumeDecision.approve();
    const requests: Record<string, () => Promise<unknown>> = {
      registryList: () => client.registryList(unknown),
      listInstances: () => client.listInstances(unknown),
      instanceHistory: () => client.instanceHistory(ALICE, unknown),
      queryTraces: () => client.queryTraces(unknown),
      metricsSummary: () => client.metricsSummary(unknown),
      getArtifact: () => client.getArtifact("a", unknown),
      listArtifacts: () => client.listArtifacts(ALICE, unknown),
      dispatch: () => client.dispatch(ALICE, "chat", "hi", unknown),
      dispatchLine: () => client.dispatchLine(ALICE, "chat", "hi", unknown),
      commandList: () => client.commandList(unknown),
      undo: () => client.undo(ALICE, unknown),
      restoreFiles: () => client.restoreFiles(ALICE, unknown),
      edit: () => client.edit(ALICE, "t1", "chat", "hi", unknown),
      subscribe: () => client.subscribe(ALICE, unknown),
      waitTurn: () => client.waitTurn(ALICE, "t1", unknown),
      cancel: () => client.cancel(ALICE, unknown),
      resume: () => client.resume(ALICE, "i1", approve, unknown),
      eventsSince: () => client.eventsSince(ALICE, unknown),
      scheduleCreate: () => client.scheduleCreate("bot", "alice", "hi", unknown),
      clientTokenIssue: () => client.clientTokenIssue("bot", "alice", unknown),
      subagentResume: () => client.subagentResume("bot", "alice", "s1", unknown),
      subagentAnswer: () => client.subagentAnswer("bot", "alice", "s1", "i1", approve, unknown),
      setTemplatePermissionMode: () => client.setTemplatePermissionMode("bot", "ask", unknown),
      addPermissionRule: () => client.addPermissionRule("bot", "alice", "r", unknown),
      removePermissionRule: () => client.removePermissionRule("bot", "alice", "r", unknown),
      suggestRule: () => client.suggestRule("bot", "alice", "t", {}, unknown),
      switchModel: () => client.switchModel("bot", "alice", "m", unknown),
      resetModel: () => client.resetModel("bot", "alice", unknown),
      instanceCompact: () => client.instanceCompact("bot", "alice", unknown),
      proactiveCheck: () => client.proactiveCheck("bot", "alice", unknown),
      notebookPut: () => client.notebookPut(ALICE, "p", "c", unknown),
      notebookList: () => client.notebookList(ALICE, unknown),
      vaultRecall: () => client.vaultRecall(ALICE, "q", unknown),
      registerHooks: () => client.registerHooks([], unknown),
      upsertTemplate: () => client.upsertTemplate({ id: "bot", model: "m", ...unknown }),
      close: () => client.close(unknown),
    };
    for (const [method, request] of Object.entries(requests)) {
      await assert.rejects(request, (error) => {
        assert.ok(error instanceof TypeError, method);
        assert.ok(error.message.startsWith(`BorrilClient.${method} has no option 'nonsense'`));
        assert.ok(!error.message.includes("secret"));
        return true;
      });
    }
    assert.deepEqual(calls, []);
  });

  test("streams, hooks and constructors refuse them at once", () => {
    const { client } = stub();
    const approve = ResumeDecision.approve();
    const calls: Record<string, () => unknown> = {
      "BorrilClient.watch": () => client.watch(ALICE, unknown),
      "BorrilClient.subscribeStream": () => client.subscribeStream(ALICE, unknown),
      "BorrilClient.dispatchStream": () => client.dispatchStream(ALICE, "chat", "hi", unknown),
      "BorrilClient.resumeStream": () => client.resumeStream(ALICE, "i1", approve, unknown),
      "BorrilClient.hook": () => client.hook("after_compact", () => null, unknown),
      "BorrilClient.local": () => BorrilClient.local(":memory:", unknown),
      "BorrilClient.connectUds": () => BorrilClient.connectUds("/tmp/x.sock", unknown),
      BorrilClient: () => new BorrilClient(unknown),
      attach: () => attach("/tmp/x.db", unknown),
    };
    for (const [owner, call] of Object.entries(calls)) {
      assert.throws(call, (error) => {
        assert.ok(error instanceof TypeError, owner);
        return error.message.startsWith(`${owner} has no option 'nonsense'`);
      });
    }
    assert.throws(() => new BorrilClient({ rpcTimeout: 5 } as object), {
      message: "BorrilClient has no option 'rpcTimeout'; did you mean 'rpcTimeoutMs'?",
    });
  });
});

describe("callbacks", () => {
  test("late callbacks receive what arrived before them, once", async () => {
    const { client } = stub();
    const early = { templateId: "bot", instanceId: ALICE } as ProactiveEvent;
    const reply = { templateId: "bot", instanceId: ALICE } as Reply;
    client._unclaimedProactive.set("bot", [early]);
    client._unclaimedReplies.set("bot", [reply]);
    const events: unknown[] = [];
    client.onProactive("bot", (received) => events.push(["first", received]));
    client.onProactive("bot", (received) => events.push(["second", received]));
    client.onReply("bot", async (received) => events.push(["reply", received]));
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(events, [
      ["first", early],
      ["reply", reply],
    ]);
    assert.equal(client._proactiveHandlers.get("bot")?.length, 2);
    assert.equal(client._unclaimedProactive.size, 0);
    assert.equal(client._unclaimedReplies.size, 0);
  });
});

describe("construction", () => {
  let directory = "";
  beforeEach(() => {
    directory = mkdtempSync(join(tmpdir(), "borril-client-"));
  });
  afterEach(() => {
    rmSync(directory, { recursive: true, force: true });
  });

  test("local builds the daemon's flags in Python's order", () => {
    const sandbox = new Sandbox();
    const client = BorrilClient.local("app.db", {
      borrildBin: "/opt/borrild",
      otelFile: "/tmp/otel.jsonl",
      profile: Profile.PRODUCTION,
      sandbox,
      codingSecretPaths: ["secrets/**"],
      daemonArgs: ["--coding-root", "/src"],
    });
    assert.deepEqual(client._managed, {
      stdio: true,
      db: "app.db",
      bin: "/opt/borrild",
      otelFile: "/tmp/otel.jsonl",
      args: [
        "--profile",
        "production",
        ...sandbox.toArgs(),
        "--coding-secret-path",
        "secrets/**",
        "--coding-root",
        "/src",
      ],
    });
    assert.equal(client.role, "host");
    assert.equal(client.autoReconnect, false);
    const served = BorrilClient.local(undefined, {
      borrildBin: "/opt/borrild",
      socket: "/run/x.sock",
    });
    assert.equal(served._managed.stdio, false);
    assert.equal(served._managed.db, ":memory:");
  });

  test("local accepts a Sandbox made by another copy of the package", () => {
    const brand = Symbol.for("borril.Sandbox");
    const foreign = {
      [brand]: Reflect.get(new Sandbox(), brand),
      toArgs: () => ["--sandbox-flag"],
    };
    assert.equal(foreign instanceof Sandbox, false);
    const client = BorrilClient.local(":memory:", {
      borrildBin: "/opt/borrild",
      sandbox: foreign as unknown as Sandbox,
    });
    assert.ok(client._managed.args.includes("--sandbox-flag"));
  });

  test("local refuses bad settings", () => {
    const local = (options: object) => () =>
      BorrilClient.local(":memory:", { borrildBin: "/opt/borrild", ...options });
    assert.throws(local({ sandbox: {} }), TypeError);
    assert.throws(local({ daemonArgs: "--x" }), /daemonArgs must be an array of strings/);
    assert.throws(local({ daemonArgs: [1] }), TypeError);
    assert.throws(local({ codingSecretPaths: "a" }), TypeError);
    assert.throws(local({ codingSecretPaths: [" "] }), BorrilValueError);
    assert.throws(local({ profile: "staging" }), /'staging' is not a valid Profile/);
  });

  test("connectUds reconnects by default and a plain client does not", () => {
    assert.equal(BorrilClient.connectUds("/run/x.sock").autoReconnect, true);
    assert.equal(
      BorrilClient.connectUds("/run/x.sock", { autoReconnect: false }).autoReconnect,
      false,
    );
    assert.equal(new BorrilClient().autoReconnect, false);
  });

  test("attach joins as a client, or as an observer", () => {
    const db = join(directory, "app.db");
    assert.throws(() => attach(db), BorrilNotFoundError);
    writeFileSync(db, "");
    const client = attach(db, { label: "desk" });
    assert.equal(client.role, "client");
    assert.equal(client.hostId, `attach-${process.pid}`);
    assert.equal(attach(db, { readOnly: true }).role, "observer");
  });
});
