/**
 * Release notes for a git repository: typed tools plus a skill.
 *
 * Two read-only tools let the agent read the real history of the repository you
 * run it in. The house style lives in `skills/release-notes/SKILL.md`. The model
 * sees only the skill's name and description until it loads the skill, so an
 * agent can carry many skills without paying for them on every turn.
 *
 * Run it from inside any git repository, with the ref to start after:
 *
 *     ANTHROPIC_API_KEY=... node sdk/typescript/examples/01-release-notes.ts v0.1.0
 */

import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { Agent, s, tool } from "borril";

function git(...args: string[]): string {
  const done = spawnSync("git", args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
  if (done.error) throw done.error;
  if (done.status !== 0) throw new Error(done.stderr.trim());
  return done.stdout;
}

function ref(name: string, value: string): string {
  if (value.trim() === "" || value.trimStart().startsWith("-")) {
    throw new Error(`${name} must be a git ref, not an option: ${JSON.stringify(value)}`);
  }
  return value;
}

export const listCommits = tool({
  name: "list_commits",
  description: "List the commits after one git ref up to another, oldest first.",
  params: {
    since: s.string('Tag, branch or commit to start after, such as "v1.2.0".'),
    until: s.string("Tag, branch or commit to stop at.").default("HEAD"),
  },
  run: ({ since, until }) => {
    const range = `${ref("since", since)}..${ref("until", until)}`;
    return git("log", "--reverse", "--format=%h %s", "--end-of-options", range) || "None.";
  },
});

export const showCommit = tool({
  name: "show_commit",
  description: "Show a commit's full message and the files it changed.",
  params: { commit: s.string("Commit hash, as listed by list_commits.") },
  run: ({ commit }) =>
    git("show", "--stat", "--format=%B", "--end-of-options", ref("commit", commit)),
});

export const agent = new Agent({
  model: process.env.BORRIL_MODEL ?? "anthropic/claude-sonnet-5-5",
  instructions: "You write release notes for the git repository your tools read.",
  tools: [listCommits, showCommit],
  skills: [join(import.meta.dirname, "skills")],
});

if (process.argv[1] === import.meta.filename) {
  const since = process.argv[2] ?? "HEAD~20";
  await agent.ask(`Write the release notes for everything after ${since}.`, { stream: true });
  await agent.close();
}
