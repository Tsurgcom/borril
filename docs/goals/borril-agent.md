# The borril agent

## Goal

`borril agent` is a full coding agent in Rust, built on Borril, in the class of Claude Code, OpenCode, Pi and Codex. It runs on the user's own machine with real access to the file system, the shell and the web, and its terminal UI grows out of `borril repl`. It is Borril's flagship: it shows what the harness can do, and every limitation it hits is a gap in Borril itself, so it is fixed in Borril.

The agent is an ordinary host app on the public Rust API, in its own crate. Its tools ship as a Borril plugin, so the plugin system is shown off and other hosts can reuse the tools.

The architecture follows the shape that OpenCode 2, Codex and Hermes converged on:
- **The engine.** One process owns the agent's database and runs the engine.
- **The UI.** It is a client of that process: a second terminal, or the terminal and a running app, attach to it.
- **Fallback.** When nothing is running, the terminal starts the engine in-process and serves it for others to attach to.

The UI is therefore written against one session interface with two implementations, in-process and attached, and any event the UI shows must reach attached clients too.

## Agent features

- **Table stakes,** from the harness survey:
  - read, write and string-replace edit tools; grep and glob;
  - bash with timeouts and background processes;
  - `AGENTS.md`/`CLAUDE.md` project instructions;
  - manual and automatic compaction, with context use shown;
  - model and reasoning-effort switching, and a token and cost display;
  - Esc to interrupt, and Enter to steer versus Alt+Enter to queue;
  - slash and custom commands, `@` file mentions and image paste;
  - MCP, skills, hooks, subagents and plan mode;
  - an ask-user tool, undo with file checkpoints, headless JSON output, themes, keybindings, and an external editor for long prompts.
- **Distinctive features worth having:**
  - two renderers behind one interface: inline scrollback by default with differential redraw and synchronized output (CSI 2026), and a full-screen view;
  - ordered allow/ask/deny rules on action and resource;
  - background processes that notify the agent when they finish;
  - plugins that add their own commands and UI blocks.
- **Rendering stack:** crossterm, pulldown-cmark, syntect and a diff crate, as Codex uses, with ratatui only where the full-screen view needs it.

## Foundations

These gaps are fixed in Borril before the agent is built on top of it. Each fix is its own change, with tests, and is usable by any embedder, not only the agent.

1. **Web and MCP.**
   - Native web search is checked live against each provider that offers it.
   - A `SearchBackend` can be supplied from Python or over the wire, not only in Rust.
   - MCP servers over HTTP can authenticate with OAuth.
   - Stdio MCP speaks the protocol's newer revision.
   - Search cost is counted in `TurnResult.cost`.
   - A failed search releases the spend reservation it held.
2. **The terminal UI.**
   - A full-screen view behind the same renderer interface as the inline one.
   - Pasting images from the clipboard without a native dependency.
   - Themes and keybindings that the user configures.
   - UI blocks that plugins add.

## Agent

What remains of the agent itself after its first slice, beyond the foundations above:
- headless JSON output that streams events, not only the one-turn report;
- subagents for exploration, once measured to help;
- hooks when a prompt is submitted and when a session starts, which the runtime's hook events don't cover yet, and a model a custom command chooses;
- background-process notices, themes, keybindings and a full-screen view in the agent's interface;
- a live comparison run against other coding agents on multi-step tasks.

## Why

A harness is only as good as the best agent built on it. Building the most demanding kind of agent on the public API finds the gaps a developer would otherwise hit first, and fixing them in Borril helps every embedder.

The agent runs on the user's real machine, not in a container. Approvals, permission rules, checkpoints and treating web and file content as untrusted are therefore core features, not extras.

## Done when

- Each foundation above is in Borril with tests, documented for embedders, and recorded in design.md where it changes a decision.
- The agent is built on the public API only. Any private access it needs is first turned into a public API.
- A live comparison run, which is never part of the gate, shows the agent finishing multi-step coding tasks and a general agent, like the fitness coach that gave up, staying on its purpose.
