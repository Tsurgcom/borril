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

1. **Project tools.** Today the file tools write only a private per-agent workspace, and there is no glob or grep.
   - A `coding` plugin is bound to a project root and provides read, write, edit, multi-edit, glob, grep, list and bash, with background processes and timeouts.
   - Its path policy covers the root, `.gitignore` and outside-root access, and the permission mode applies to it.
   - The OS sandbox stays optional for shell commands, with the project mounted writable.
2. **Model and effort switching.** The model is fixed by the agent definition, and `/model` only reports it.
   - An instance can switch model and reasoning effort mid-conversation; the choice persists and survives restarts.
   - The context budget is recomputed for the new model, and the cache cost of the switch is visible to the host.
3. **Tool details for the UI.** `ToolOutput::details` is set by tools and then dropped.
   - Details travel on `ToolCallFinished` and the wire, and are stored with the history entry, so diffs and structured results survive a reload.
   - They are never sent to the model.
4. **Permission rules.** "Always allow" is per tool name only.
   - Rules match arguments and paths, such as `bash(git status*)` or `edit(src/**)`, and deny rules win.
   - Scopes are this conversation, this project (persisted) and the config file.
   - Rules can only be changed by the host and the user, never by the model.
5. **File checkpoints.** Undo rewinds the conversation but leaves file edits.
   - The working tree is snapshotted per turn without touching the user's git history, and undo, redo and edit restore files to match the conversation.
   - Plugins learn about head moves through a hook, so the coding plugin owns its snapshots.
6. **Web and MCP.**
   - A web fetch tool turns pages into text marked as untrusted. Web search uses provider-native search where the model has it, with a pluggable backend otherwise.
   - MCP gains the streamable HTTP transport and loading from `borril.toml`.
   - The daemon's MCP mounts, which are stored and validated but never connected, are either wired up or removed.
7. **Events a rich client needs.** Tool-call arguments stream as they are generated. Tool progress, per-call usage and cost, compaction and provider retries reach the wire as well as the in-process event stream.
8. **Built-in prompts.**
   - Every agent gets a layered system prompt:
     - a harness base covering identity, purpose first, persistence, tool errors, parallel calls, when to ask, and untrusted data;
     - the developer's role and purpose;
     - tools and skills;
     - project instructions (`AGENTS.md`, `CLAUDE.md`), ranked below safety rules;
     - environment (date, cwd, OS, git state), placed for the prompt cache;
     - fixed, unforgeable notices.
   - Developers can choose default, minimal, none or their own text for each layer.
   - The text is original, written from patterns in harnesses whose licences we checked. Leaked prompts are never used.
9. **One agent, many terminals.**
   - A coding agent's database lives with the project, giving one conversation per user per project.
   - A second terminal, or the terminal and a running app, can attach to the process that holds the database instead of failing on its lock. Roles are defined for who answers approvals.
   - This reverses the rule that the host is the daemon's only peer, so design.md records the new rule and why.
10. **Plan mode and the terminal UI.**
    - A read-only plan mode lets the agent read and propose without changing anything.
    - The UI gains:
      - Markdown and syntax highlighting;
      - collapsible tool output and diffs;
      - a multi-line editor;
      - `@` file mentions and image paste;
      - a status line with model, context use and spend;
      - smooth streaming.
    - The pure parts are unit-tested, as `editor.rs` and `screen.rs` are today.

## Why

A harness is only as good as the best agent built on it. Building the most demanding kind of agent on the public API finds the gaps a developer would otherwise hit first, and fixing them in Borril helps every embedder.

The agent runs on the user's real machine, not in a container. Approvals, permission rules, checkpoints and treating web and file content as untrusted are therefore core features, not extras.

## Done when

- Each foundation above is in Borril with tests, documented for embedders, and recorded in design.md where it changes a decision.
- The agent is built on the public API only. Any private access it needs is first turned into a public API.
- A scripted eval case pins the harness side of persistence: a turn continues after a tool result or error, and the first request carries the base prompt and the agent's purpose.
- A live comparison run, which is never part of the gate, shows the agent finishing multi-step coding tasks and a general agent, like the fitness coach that gave up, staying on its purpose.
