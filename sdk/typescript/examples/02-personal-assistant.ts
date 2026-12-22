/**
 * A personal assistant that keeps each user's to-do list and reminds them.
 *
 * Each user has one durable agent, named by `--user`. Conversations, reminders
 * and proactive wakes are stored in `assistant.db` and the to-do lists in
 * `todos.db`, so you can stop the program, start it again with the same user,
 * and the assistant carries on where it left off. It uses Borril's time
 * features:
 *
 * - Each message is stamped with the user's local time, so the model can work
 *   out when "tomorrow at nine" is.
 * - `scheduling: true` gives the model a `schedule_wakeup` tool. "Remind me at
 *   five to call Sam" becomes a durable schedule that fires even after a
 *   restart.
 * - A proactive wake looks at the to-do list every two hours during the day and
 *   speaks up only when something is due. Type /check to run one now.
 *
 * Neither the reminder nor the heads-up answers anything you typed, so both
 * arrive through `agent.onReply`, which receives the reply of every turn the
 * host did not start.
 *
 *     ANTHROPIC_API_KEY=... node sdk/typescript/examples/02-personal-assistant.ts \
 *         --user alice --timezone Europe/Berlin
 *
 * Type a message and press Enter. Ctrl-D quits.
 */

import { createInterface } from "node:readline";
import { DatabaseSync } from "node:sqlite";
import { parseArgs } from "node:util";
import { Agent, Proactive, s, TimeSettings, tool } from "borril";

function withTodos<T>(use: (db: DatabaseSync) => T): T {
  const db = new DatabaseSync("todos.db");
  try {
    db.exec(
      "CREATE TABLE IF NOT EXISTS todos (id INTEGER PRIMARY KEY," +
        " user TEXT, task TEXT, due TEXT, done INTEGER DEFAULT 0)",
    );
    return use(db);
  } finally {
    db.close();
  }
}

export const addTodo = tool({
  name: "add_todo",
  description: "Add a task to the user's to-do list.",
  params: {
    task: s.string("What needs doing, in the user's words."),
    due: s
      .string('When it is due, in local time as "YYYY-MM-DD HH:MM", if the user said.')
      .optional(),
  },
  run: ({ task, due }, ctx) => {
    withTodos((db) =>
      db
        .prepare("INSERT INTO todos (user, task, due) VALUES (?, ?, ?)")
        .run(ctx.sessionKey, task, due ?? null),
    );
    return `Added: ${task}`;
  },
});

export const listTodos = tool({
  name: "list_todos",
  description: "List the user's open to-dos, soonest due first.",
  run: (_args, ctx) =>
    withTodos((db) =>
      db
        .prepare(
          "SELECT id, task, due FROM todos WHERE user = ? AND NOT done ORDER BY due IS NULL, due",
        )
        .all(ctx.sessionKey)
        .map((row) => ({ ...row })),
    ),
});

export const completeTodo = tool({
  name: "complete_todo",
  description: "Mark one of the user's to-dos as done.",
  params: { id: s.integer("The id from list_todos.") },
  run: ({ id }, ctx) => {
    withTodos((db) =>
      db.prepare("UPDATE todos SET done = 1 WHERE id = ? AND user = ?").run(id, ctx.sessionKey),
    );
    return "Done.";
  },
});

export const agent = new Agent({
  name: "assistant",
  model: process.env.BORRIL_MODEL ?? "anthropic/claude-sonnet-5-5",
  instructions:
    "You are the user's personal assistant. Keep their to-do list with your " +
    "tools. When they ask to be reminded of something, schedule a wakeup for " +
    "that time, and when it fires, remind them in one sentence. Be brief.",
  tools: [addTodo, listTodos, completeTodo],
  time: new TimeSettings({
    scheduling: true,
    proactive: new Proactive({
      every: "2h",
      instructions:
        "Act if a to-do the user added is overdue or due within two hours " +
        "and you haven't reminded them of it yet. When you act, check " +
        "list_todos first, since they may have done it already.",
      activeHours: ["08:00", "21:00"],
    }),
  }),
  db: "assistant.db",
});

agent.onReply((reply) => {
  if (reply.text) {
    const label = reply.source === "schedule" ? "reminder" : "heads-up";
    process.stdout.write(`\n[${label}] ${reply.text}\n> `);
  }
});

async function chat(user: string, timezone: string | undefined): Promise<void> {
  const lines = createInterface({ input: process.stdin, output: process.stdout, prompt: "> " });
  const entered = lines[Symbol.asyncIterator]();
  try {
    await agent.start();
    const session = agent.session(user, { timezone });
    process.stdout.write("> ");
    for await (const text of entered) {
      const line = text.trim();
      if (line === "/check") {
        const result = await session.checkProactive();
        console.log(`[check] ${result.outcome} ${result.reason ?? ""}`);
      } else if (line) {
        await session.print(line);
      }
      process.stdout.write("> ");
    }
  } finally {
    lines.close();
    await agent.close();
  }
}

if (process.argv[1] === import.meta.filename) {
  const { values } = parseArgs({
    options: { user: { type: "string", default: "me" }, timezone: { type: "string" } },
  });
  await chat(values.user, values.timezone);
}
