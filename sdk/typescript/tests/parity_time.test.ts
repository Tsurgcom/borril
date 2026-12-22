import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import {
  type Agent,
  type AgentOptions,
  BorrilRpcError,
  BorrilValueError,
  type EventRecord,
  type Logger,
  Proactive,
  type ProactiveEvent,
  Schedule,
  type Session,
  TimeSettings,
} from "../src/index.ts";
import { eventually, mockedAgent, spawnBorrild, startAgent, within } from "./support/daemon.ts";
import {
  type ModelResponse,
  modelServer,
  textReply,
  toolNames,
  userTexts,
} from "./support/model.ts";

const HOUR_MS = 3_600_000;
const REVOKED: ModelResponse = { status: 401, body: '{"error":{"message":"key revoked"}}' };

function userInputs(entries: readonly Record<string, unknown>[]): unknown[] {
  return entries
    .map((entry) => (entry.kind as { UserInput?: { payload: unknown } }).UserInput)
    .filter((input) => input !== undefined)
    .map((input) => input.payload);
}

function firstOf(events: readonly ProactiveEvent[], kind: string): Promise<ProactiveEvent> {
  return eventually(() => events.find((event) => event.kind === kind), 5_000);
}

async function resident(agent: Agent, instanceId: string): Promise<boolean | undefined> {
  return (await agent.client.inspect(instanceId)).instance?.resident;
}

async function scheduledTurnSeen(
  agent: Agent,
  session: Session,
  message: string,
): Promise<[turnId: string, scheduleId: string]> {
  const { instance } = await agent.client.inspect(session.instanceId);
  const watcher = (async () => {
    for await (const event of agent.client.subscribeStream(session.instanceId, {
      afterSeq: instance?.latestEventSeq ?? 0,
      subscribeDeltas: false,
      untilTerminal: true,
      idleTimeoutMs: 10_000,
    })) {
      if (event.isTerminal) return event.turnId;
    }
    throw new Error("subscription ended without a terminal event");
  })();
  await sleep(200);
  const schedule = await session.schedule(message, { delay: 50 });
  return [await within(watcher, 10_000), schedule.id];
}

test("a session's schedules are created, listed, cancelled and fired", async (t) => {
  const { agent, server } = await mockedAgent(t, [textReply("Followed up.")], {
    instructions: "Follow up when asked.",
    time: new TimeSettings({ scheduling: true }),
  });
  const session = agent.session("planner");
  const hourly = await session.schedule("Send the hourly digest.", { every: "1h" });
  assert.ok(hourly instanceof Schedule);
  assert.equal(hourly.kind, "every");
  assert.equal(hourly.createdBy, "host");
  assert.equal(hourly.intervalMs, HOUR_MS);
  assert.equal(hourly.instanceId, session.instanceId);
  assert.equal(hourly.portId, "chat");
  assert.deepEqual(hourly.message, { message: "Send the hourly digest." });

  const at = new Date(Date.now() + 2 * HOUR_MS);
  const later = await session.schedule("Check the export.", { at });
  assert.equal(later.kind, "once");
  assert.ok(Math.abs((later.nextFireAt?.getTime() ?? 0) - at.getTime()) < 1_000);
  assert.deepEqual(
    (await session.schedules()).map(({ id }) => id),
    [hourly.id, later.id],
  );
  assert.equal(await session.cancelSchedule(later.id), true);
  assert.equal(await session.cancelSchedule(later.id), false);
  assert.equal(await session.cancelSchedule(hourly.id), true);
  assert.deepEqual(await session.schedules(), []);

  await assert.rejects(session.schedule("x", { at, delay: 5_000 }), BorrilValueError);
  await assert.rejects(session.schedule("x"), BorrilValueError);
  await assert.rejects(session.schedule("x", { every: 10 }), BorrilRpcError);

  const soon = await session.schedule("Follow up now.", { delay: 50 });
  const finished = await eventually<EventRecord>(async () => {
    const page = await agent.client.eventsSince(session.instanceId, { afterSeq: 0, limit: 100 });
    return page.events.find(({ type }) =>
      ["turn.completed", "turn.failed", "turn.gate_failed"].includes(type),
    );
  });
  assert.equal(finished.type, "turn.completed");
  assert.deepEqual(await session.schedules(), []);
  assert.deepEqual(userInputs((await session.history()).entries), [{ message: "Follow up now." }]);
  assert.ok(finished.turnId.endsWith(`${soon.id}_1`), finished.turnId);
  const tools = toolNames(server.bodies[0]);
  for (const name of ["schedule_wakeup", "list_schedules", "cancel_schedule"]) {
    assert.ok(tools.includes(name), name);
  }
});

test("a subscription sees scheduled turns while resident and after hibernating", async (t) => {
  const { agent } = await mockedAgent(
    t,
    [textReply("Hello."), textReply("First check."), textReply("Second check.")],
    { idleEvictMs: 2_500 },
  );
  const session = agent.session("watched");
  await session.run("Hello.");
  assert.equal(await resident(agent, session.instanceId), true);
  const [awake, first] = await scheduledTurnSeen(agent, session, "Check while awake.");
  assert.ok(awake.endsWith(`${first}_1`), awake);

  await eventually(async () =>
    (await resident(agent, session.instanceId)) === false ? true : undefined,
  );
  const { instance } = await agent.client.inspect(session.instanceId);
  assert.equal(instance?.lifecycle, "hibernated");
  const [woken, second] = await scheduledTurnSeen(agent, session, "Check after hibernating.");
  assert.ok(woken.endsWith(`${second}_1`), woken);
});

test("time stamps follow session zones and leave the history alone", async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [textReply("One."), textReply("Two."), textReply("Three.")],
    { time: new TimeSettings({ timezone: "europe/berlin" }) },
  );
  const session = agent.session("u1", { timezone: "asia/tokyo" });
  await session.run("Hi");
  const first = userTexts(server.bodies[0]);
  assert.equal(first.length, 1);
  assert.match(first[0] ?? "", /^\[20.* \+09:00 Asia\/Tokyo\]\nHi$/);
  assert.equal(await session.setTimezone("America/New_York"), "America/New_York");
  await assert.rejects(session.setTimezone("New York"), BorrilRpcError);
  await session.run("Again");
  const second = userTexts(server.bodies[1]);
  assert.equal(second[0], first[0]);
  assert.ok(
    second[1]?.endsWith(
      " America/New_York · time zone or offset changed; no action needed]\nAgain",
    ),
    second[1],
  );
  await agent.session("u2").run("Hallo");
  assert.match(userTexts(server.bodies[2])[0] ?? "", / Europe\/Berlin\]\nHallo$/);
  assert.deepEqual(userInputs((await session.history()).entries), [
    { message: "Hi" },
    { message: "Again" },
  ]);
});

test("an acting check reaches every proactive callback", async (t) => {
  const errors: string[] = [];
  const quiet = () => undefined;
  const logger: Logger = {
    debug: quiet,
    info: quiet,
    warn: quiet,
    error: (message) => errors.push(message),
  };
  const { agent, server } = await mockedAgent(
    t,
    [
      textReply("Noted: the report is due today."),
      textReply('{"act": false}'),
      textReply('{"act": true, "message": "Remind them the report is due."}'),
      textReply("Reminder: your report is due today."),
      REVOKED,
    ],
    {
      instructions: "You are a helpful assistant.",
      logger,
      time: new TimeSettings({
        timezone: "Europe/Berlin",
        proactive: new Proactive({
          every: "2h",
          instructions: "Remind the user about deadlines due today.",
        }),
      }),
    },
  );
  const asyncEvents: ProactiveEvent[] = [];
  const syncEvents: ProactiveEvent[] = [];
  agent.onProactive(async (event) => {
    await Promise.resolve();
    asyncEvents.push(event);
  });
  agent.onProactive((event) => syncEvents.push(event));
  agent.onProactive(() => {
    throw new Error("broken callback");
  });
  const session = agent.session("ana");
  await session.run("My report is due today.");

  const declined = await session.checkProactive();
  assert.equal(declined.outcome, "declined");
  assert.equal(declined.wellFormed, true);
  assert.equal(userInputs((await session.history()).entries).length, 1);

  const acted = await session.checkProactive();
  assert.equal(acted.outcome, "acted");
  assert.equal(acted.message, "Remind them the report is due.");
  const started = await firstOf(asyncEvents, "turn_started");
  assert.equal(started.key, "ana");
  assert.equal(started.templateId, agent.templateId);
  assert.equal(started.instanceId, session.instanceId);
  assert.equal(started.turnId, acted.turnId);
  const finished = await firstOf(asyncEvents, "turn_finished");
  assert.equal(finished.outcome, "completed");
  assert.equal(finished.text, "Reminder: your report is due today.");
  assert.equal(finished.data.proactive, true);
  assert.equal((await firstOf(syncEvents, "turn_finished")).turnId, acted.turnId);

  const check = server.bodies[1];
  assert.equal(check?.max_tokens, 512);
  assert.ok(JSON.stringify(check).includes("cache_control"));
  const lastUser = JSON.stringify(check?.messages.at(-1));
  assert.ok(lastUser.includes("Proactive check"));
  assert.match(lastUser, /\+0[12]:00 Europe\/Berlin[ \]]/);
  assert.ok(lastUser.includes("Remind the user about deadlines due today."));

  const failed = await session.checkProactive();
  assert.equal(failed.outcome, "failed");
  const failure = await firstOf(asyncEvents, "check_failed");
  assert.equal(failure.key, "ana");
  assert.ok(failure.error);
  assert.equal(asyncEvents.length, 3);
  await agent.close();
  assert.equal(errors.length, 3, errors.join("\n"));
  assert.match(errors[0] ?? "", /proactive callback failed/);
});

test("event checks carry context and force past the limits", async (t) => {
  const hour = new Date().getUTCHours();
  const clock = (offset: number) => `${String((hour + offset) % 24).padStart(2, "0")}:00`;
  const server = await modelServer(t, [
    textReply('{"act": true, "message": "Warn them about the delay."}'),
    textReply("Your flight is 40 minutes late."),
    textReply('{"act": true, "message": "Tell them it landed."}'),
    textReply("Your flight has landed."),
    textReply('{"act": true, "message": "Tell them the gate."}'),
    textReply("Your flight leaves from gate B12."),
  ]);
  const onDemand = (activeHours: [string, string] | null) => {
    const options: Partial<AgentOptions> = {
      instructions: "You are a helpful assistant.",
      provider: server.provider,
      time: new TimeSettings({
        proactive: new Proactive({
          instructions: "Tell the user about delays to their trips.",
          maxPerDay: 1,
          activeHours,
        }),
      }),
    };
    return startAgent(t, options);
  };

  const closed = await onDemand([clock(2), clock(3)]);
  const events: ProactiveEvent[] = [];
  closed.onProactive((event) => events.push(event));
  const session = closed.session("pia");
  const context = "Flight LH 454 is delayed by 40 minutes.";
  const skipped = await session.checkProactive(context);
  assert.equal(skipped.outcome, "skipped");
  assert.equal(skipped.reason, "outside_active_hours");
  assert.equal(server.bodies.length, 0);

  assert.equal((await session.checkProactive(context, { force: true })).outcome, "acted");
  assert.equal((await firstOf(events, "turn_finished")).text, "Your flight is 40 minutes late.");
  const cold = server.bodies[0];
  assert.equal(cold?.max_tokens, 512);
  assert.ok(!JSON.stringify(cold).includes("cache_control"));
  assert.ok(JSON.stringify(server.bodies[1]).includes("cache_control"));
  const asked = JSON.stringify(cold?.messages.at(-1));
  assert.ok(asked.includes(context));
  assert.ok(asked.includes("Tell the user about delays to their trips."));
  const turn = JSON.stringify(server.bodies[1]?.messages.at(-1));
  assert.ok(turn.includes(context));
  assert.ok(turn.includes("Warn them about the delay."));
  await assert.rejects(session.checkProactive("x".repeat(4001), { force: true }), BorrilRpcError);

  const open = await onDemand(null);
  const later: ProactiveEvent[] = [];
  open.onProactive((event) => later.push(event));
  const pia = open.session("pia");
  assert.equal((await pia.checkProactive("LH 454 landed.")).outcome, "acted");
  await firstOf(later, "turn_finished");
  const capped = await pia.checkProactive("Gate B12 assigned.");
  assert.equal(capped.outcome, "skipped");
  assert.equal(capped.reason, "daily_limit");
  later.length = 0;
  assert.equal((await pia.checkProactive("Gate B12 assigned.", { force: true })).outcome, "acted");
  assert.equal((await firstOf(later, "turn_finished")).text, "Your flight leaves from gate B12.");
  assert.equal(server.bodies.length, 6);
});

function nudger(t: TestContext, name: string, socket: string, provider: AgentOptions["provider"]) {
  return startAgent(t, {
    name,
    socket,
    provider: provider ?? null,
    time: new TimeSettings({ proactive: new Proactive({ instructions: "Check in." }) }),
  });
}

test("a reconnect to the daemon delivers each stored event once", async (t) => {
  const server = await modelServer(t, [REVOKED, REVOKED]);
  const { socket } = await spawnBorrild(t);
  const agent = await nudger(t, "nudger", socket, server.provider);
  const { client } = agent;
  const session = agent.session("ana");
  assert.equal((await session.checkProactive()).outcome, "failed");
  await eventually(() => client._unclaimedProactive.get(agent.templateId)?.length || undefined);
  const events: ProactiveEvent[] = [];
  agent.onProactive((event) => events.push(event));
  const first = await firstOf(events, "check_failed");
  assert.equal(first.key, "ana");
  assert.match(first.error ?? "", /key revoked/);
  assert.notEqual(first.cursor, null);

  const connection = client.connId;
  client._writer?.destroy();
  await eventually(() => (client.connId === connection ? undefined : true));
  assert.equal((await session.checkProactive()).outcome, "failed");
  await eventually(() => events[1]);
  await sleep(200);
  assert.deepEqual(
    events.map(({ kind }) => kind),
    ["check_failed", "check_failed"],
  );
  assert.ok((events[1]?.cursor ?? 0) > (first.cursor ?? 0));

  client._dispatchProactive("proactive.check_failed", first.data);
  await sleep(50);
  assert.equal(events.length, 2);
});

test("a daemon with a new store resets the proactive cursors", async (t) => {
  const server = await modelServer(t, [REVOKED, REVOKED, REVOKED]);
  const daemon = await spawnBorrild(t);
  const agent = await nudger(t, "restarted", daemon.socket, server.provider);
  const events: ProactiveEvent[] = [];
  agent.onProactive((event) => events.push(event));
  const { client } = agent;
  const session = agent.session("ana");
  assert.equal((await session.checkProactive()).outcome, "failed");
  assert.equal((await session.checkProactive()).outcome, "failed");
  await eventually(() => events[1]);
  assert.deepEqual(
    events.map(({ kind }) => kind),
    ["check_failed", "check_failed"],
  );
  const boot = client.daemonBootId;
  client.maxReconnectAttempts = 30;
  await daemon.stop();
  await spawnBorrild(t, { socket: daemon.socket });
  await eventually(() => (client.daemonBootId === boot ? undefined : true));

  const again = await session.checkProactive();
  assert.equal(again.outcome, "failed");
  const fresh = await eventually(() => events[2]);
  assert.notEqual(fresh.cursor, null);
  assert.ok((fresh.cursor ?? 0) <= (events[1]?.cursor ?? 0));
  assert.notEqual(fresh.data.event_log, events[1]?.data.event_log);
  assert.equal(fresh.data.check_id, again.checkId);
});
