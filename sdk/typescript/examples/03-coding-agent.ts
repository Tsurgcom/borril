/**
 * A coding agent with a private Linux workspace for each project.
 *
 * The built-in `sandbox` plugin gives the agent `bash`, `read_file`,
 * `write_file`, `edit_file` and `list_files`, all confined to a bubblewrap
 * sandbox with no network and limits on CPU, memory and disk. Each session has
 * its own workspace under `coder.db.sandbox/`, kept between runs, so the
 * project name you pass picks up an earlier piece of work. A turn budget stops
 * the agent from grinding: every tool result shows the time left, and when it
 * runs out the agent answers with what it has.
 *
 * Needs bubblewrap (`bwrap`); `borril doctor` checks for it.
 *
 *     ANTHROPIC_API_KEY=... node sdk/typescript/examples/03-coding-agent.ts todo-cli
 *
 * Then ask for something, such as "Write a command-line to-do app in Python
 * that stores tasks in a JSON file, with tests".
 */

import { Agent, Sandbox, TimeSettings } from "borril";

export const agent = new Agent({
  name: "coder",
  model: process.env.BORRIL_MODEL ?? "anthropic/claude-sonnet-5-5",
  instructions:
    "You are a careful software engineer working in your own Linux workspace. " +
    "Read what is already there before you change it. Run your code and its " +
    "tests before you call a task done, then say in a few lines what you " +
    "built and how to run it.",
  plugins: ["sandbox"],
  sandbox: new Sandbox({ cpuSecs: 60, memoryMib: 1024, quotaMib: 500 }),
  time: new TimeSettings({ turnBudget: "10m" }),
  maxStepsPerTurn: 60,
  db: "coder.db",
});

if (process.argv[1] === import.meta.filename) {
  await agent.repl({ session: process.argv[2] ?? "scratch" });
  await agent.close();
}
