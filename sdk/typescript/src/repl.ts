import { randomBytes } from "node:crypto";
import { createInterface, type Interface } from "node:readline";
import { _collect, type Agent, Session, type TurnStream } from "./agent.ts";
import type { ModelSwitch } from "./client.ts";
import {
  type Dialog,
  DialogAnswer,
  type DialogQuestion,
  isToolApproval,
  REJECT_OPTION,
} from "./dialogs.ts";
import { Cost, Suspended, type TurnReply, Usage } from "./events.ts";
import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import {
  formatUsage,
  printHistory,
  Style,
  stripControls,
  TerminalPrinter,
  type TextOutput,
} from "./terminal.ts";
import {
  BorrilRpcError,
  BorrilSuspendedError,
  BorrilTurnError,
  type HistoryEntry,
  type ModelRef,
  ReasoningEffort,
  ResumeDecision,
} from "./types.ts";
import { ALREADY_ANSWERED_CODE, BorrilError, INTERACTION_NOT_PENDING_CODE } from "./wire.ts";

const HELP = `\
/new              start a fresh session
/session [key]    show the current session, or switch to <key>
/model [name]     list the allowed models, or switch to one keeping history
/history [n]      show the conversation so far, or its last n entries
/undo [n]         take back the last n turns (1 by default); tool effects stay
/redo             bring back what the last /undo took back
/reasoning        toggle reasoning output
/tools            toggle tool call output
/usage            show tokens and cost for this REPL
/help             show this help
/exit             quit (or Ctrl-D)

End a line with \\ to continue on the next line.
Ctrl-C interrupts a running turn.`;

const HISTORY_PAGE = 100;

/**
 * Reads one line of input for a `Repl`: takes the prompt to show and returns the line without its
 * newline, or `null` at the end of input.
 */
export type InputFunction = (
  prompt: string,
) => string | null | undefined | Promise<string | null | undefined>;

/** Options of `Repl`. */
export interface ReplOptions {
  /** Session key to use. A fresh random key by default, so each REPL is a new conversation. */
  session?: string | null | undefined;
  /** Stream the model's reasoning summaries. `true` by default. */
  reasoning?: boolean | undefined;
  /** Show tool calls and their results. `true` by default. */
  tools?: boolean | undefined;
  /** Show token usage and cost after each turn. `true` by default. */
  usage?: boolean | undefined;
  /** Where to write; `process.stdout` by default. */
  out?: TextOutput | null | undefined;
  /** Reads one input line. By default lines come from standard input. */
  inputFn?: InputFunction | null | undefined;
}

const OPTION_NAMES: OptionNames<ReplOptions> = {
  session: true,
  reasoning: true,
  tools: true,
  usage: true,
  out: true,
  inputFn: true,
};

class StandardInput {
  #lines: string[] = [];
  #partial = "";
  #history: string[] = [];
  #piped: Interface | null = null;
  #ended = false;
  #wake: (() => void) | null = null;

  async read(prompt: string): Promise<string | null> {
    const ready = this.#lines.shift();
    if (process.stdin.isTTY && process.stdout.isTTY) {
      if (ready === undefined) return this.#readTerminal(prompt);
      process.stdout.write(`${prompt}${ready}\n`);
      return ready;
    }
    process.stdout.write(prompt);
    return ready ?? this.#readPiped();
  }

  interrupt(): void {
    this.#wake?.();
  }

  async #readTerminal(prompt: string): Promise<string | null> {
    const line = Promise.withResolvers<string | null>();
    const reader = createInterface({
      input: process.stdin,
      output: process.stdout,
      terminal: true,
      history: this.#history,
      prompt,
    });
    reader.on("history", (history: string[]) => {
      this.#history = [...history];
    });
    reader.on("line", (text) => {
      this.#lines.push(text);
      line.resolve(text);
    });
    reader.on("SIGINT", () => line.resolve(null));
    reader.on("close", () => line.resolve(null));
    reader.prompt();
    reader.write(this.#partial);
    this.#partial = "";
    const answer = await line.promise;
    if (answer !== null) {
      this.#lines.shift();
      this.#partial = reader.line;
    }
    reader.close();
    return answer;
  }

  async #readPiped(): Promise<string | null> {
    if (this.#piped === null) {
      this.#piped = createInterface({ input: process.stdin, crlfDelay: Number.POSITIVE_INFINITY });
      this.#piped.on("line", (text) => {
        this.#lines.push(text);
        this.#wake?.();
      });
      this.#piped.on("close", () => {
        this.#ended = true;
        this.#wake?.();
      });
    }
    if (this.#lines.length === 0 && !this.#ended) {
      this.#piped.resume();
      await new Promise<void>((resolve) => {
        this.#wake = resolve;
      });
      this.#wake = null;
      if (!this.#ended) this.#piped.pause();
    }
    return this.#lines.shift() ?? null;
  }
}

const standardInput = new StandardInput();

function onInterrupt(handler: () => void): () => void {
  process.on("SIGINT", handler);
  return () => process.off("SIGINT", handler);
}

function addUsage(total: Usage, extra: Usage | null): Usage {
  if (extra === null) return total;
  return new Usage({
    inputTokens: total.inputTokens + extra.inputTokens,
    cachedReadTokens: total.cachedReadTokens + extra.cachedReadTokens,
    cacheWriteTokens: total.cacheWriteTokens + extra.cacheWriteTokens,
    outputTokens: total.outputTokens + extra.outputTokens,
    reasoningTokens: total.reasoningTokens + extra.reasoningTokens,
    cacheWrite1hTokens: total.cacheWrite1hTokens + extra.cacheWrite1hTokens,
  });
}

function addCost(total: Cost, extra: Cost | null): Cost {
  if (extra === null) return total;
  return new Cost({
    totalUsd: total.totalUsd + extra.totalUsd,
    inputUsd: total.inputUsd + extra.inputUsd,
    cachedReadUsd: total.cachedReadUsd + extra.cachedReadUsd,
    cacheWriteUsd: total.cacheWriteUsd + extra.cacheWriteUsd,
    outputUsd: total.outputUsd + extra.outputUsd,
    cacheSavingsUsd: total.cacheSavingsUsd + extra.cacheSavingsUsd,
    pricingKnown: total.pricingKnown || extra.pricingKnown,
  });
}

function isNumber(text: string): boolean {
  return /^[0-9]+$/.test(text);
}

function modelName(model: ModelRef | null | undefined): string {
  if (!model) return "unknown";
  const name = `${model.provider}/${model.model}`;
  return model.reasoningEffort ? `${name} ${model.reasoningEffort}` : name;
}

/**
 * An interactive terminal loop that talks to an `Agent` in one session.
 *
 * `run` prints a banner, reads messages, streams each reply with `TerminalPrinter`, and handles
 * slash commands such as `/model`, `/history`, `/undo` and `/redo`. When a turn suspends for
 * approval, the REPL asks on the terminal whether to approve, reject or edit the tool arguments.
 * It tracks cumulative usage, cost and turn count across the session.
 *
 * `agent.repl()` is the short form, which uses the native terminal interface when it can.
 *
 * @example
 * ```ts
 * const agent = await new Agent({ model: "anthropic/claude-sonnet-5-5" }).start();
 * await new Repl(agent, { session: "ada" }).run();
 * await agent.close();
 * ```
 */
export class Repl {
  /** The agent turns are sent to. */
  readonly agent: Agent;
  /** The session the REPL talks in; commands such as `/new` replace it. */
  session: Session;
  /** Renders replies. */
  readonly printer: TerminalPrinter;
  /** Reads one input line; replace it to feed the REPL from somewhere other than stdin. */
  inputFn: InputFunction;
  /** Token usage summed over the REPL's turns. */
  totalUsage: Usage = new Usage();
  /** Cost summed over the REPL's turns. */
  totalCost: Cost = new Cost();
  /** How many turns the REPL has run. */
  turns = 0;

  /**
   * Creates a REPL for an agent and opens its session.
   *
   * @param agent The agent to send turns to.
   * @param options The session, what to show, and where input and output go.
   */
  constructor(agent: Agent, options: ReplOptions = {}) {
    refuseUnknownOptions("Repl", options, OPTION_NAMES);
    this.agent = agent;
    this.session = agent.session(options.session || freshKey());
    this.printer = new TerminalPrinter(options.out, {
      reasoning: options.reasoning,
      tools: options.tools,
      usage: options.usage ?? true,
    });
    this.inputFn = options.inputFn ?? ((prompt) => standardInput.read(prompt));
  }

  #say(text: string, ...codes: string[]): void {
    this.printer.line(this.printer.style(text, ...codes));
  }

  async #read(prompt: string): Promise<string | null> {
    this.printer.endLine();
    const interrupted = Promise.withResolvers<null>();
    const release = onInterrupt(() => {
      interrupted.resolve(null);
      standardInput.interrupt();
    });
    try {
      const styled = this.printer.style(prompt, Style.BOLD, Style.CYAN);
      return (await Promise.race([this.inputFn(styled), interrupted.promise])) ?? null;
    } finally {
      release();
    }
  }

  async #readMessage(): Promise<string | null> {
    const lines: string[] = [];
    while (true) {
      const line = await this.#read(lines.length === 0 ? "> " : "… ");
      if (line === null) return null;
      if (!line.endsWith("\\")) return [...lines, line].join("\n");
      lines.push(line.slice(0, -1));
    }
  }

  /**
   * Writes the startup banner to the REPL's output.
   *
   * The banner shows the agent's model, the session key, the names of the agent's tools, and the
   * keyboard shortcuts for help, interrupting and exiting.
   */
  banner(): void {
    const tools = this.agent.tools.map((tool) => tool.name).join(", ") || "none";
    this.#say(`borril · ${this.agent.model} · session ${this.session.key}`, Style.BOLD);
    this.#say(`tools: ${tools}`, Style.DIM);
    this.#say("/help for commands · Ctrl-C interrupts · Ctrl-D exits", Style.DIM);
  }

  /**
   * Runs the interactive loop until the user exits.
   *
   * Prints the banner, then reads messages and runs them through `send`. Lines starting with `/`
   * run REPL commands instead. A line ending in `\` continues on the next line. The loop ends on
   * `/exit`, `/quit`, Ctrl-D or end of input. Ctrl-C during a running turn interrupts it.
   *
   * @throws {BorrilRpcError} A command's daemon request failed, such as fetching history.
   */
  async run(): Promise<void> {
    this.banner();
    while (true) {
      const message = await this.#readMessage();
      if (message === null) {
        this.printer.endLine();
        this.printer.write("\n");
        return;
      }
      const text = message.trim();
      if (!text) continue;
      if (!text.startsWith("/")) await this.send(message);
      else if (!(await this.#command(text))) return;
    }
  }

  async #command(text: string): Promise<boolean> {
    const space = text.indexOf(" ");
    const name = space < 0 ? text : text.slice(0, space);
    const arg = space < 0 ? "" : text.slice(space + 1).trim();
    switch (name) {
      case "/exit":
      case "/quit":
        return false;
      case "/help":
        this.#say(HELP, Style.DIM);
        break;
      case "/new":
        this.session = this.#sameModel(freshKey());
        this.#say(`new session ${this.session.key}`, Style.DIM);
        break;
      case "/session":
        if (arg) this.session = this.#sameModel(arg);
        this.#say(`session ${this.session.key}`, Style.DIM);
        break;
      case "/model":
        await this.#switchModel(arg);
        break;
      case "/history":
        await this.#history(arg);
        break;
      case "/undo":
      case "/redo":
        await this.#headMove(name, arg);
        break;
      case "/reasoning":
        this.printer.reasoning = !this.printer.reasoning;
        this.#say(`reasoning ${this.printer.reasoning ? "on" : "off"}`, Style.DIM);
        break;
      case "/tools":
        this.printer.tools = !this.printer.tools;
        this.#say(`tool output ${this.printer.tools ? "on" : "off"}`, Style.DIM);
        break;
      case "/usage":
        this.#say(
          `${this.turns} turn(s) · ${formatUsage(this.totalUsage, this.totalCost)}`,
          Style.DIM,
        );
        break;
      default:
        this.#say(`unknown command ${name}; try /help`, Style.YELLOW);
    }
    return true;
  }

  #sameModel(key: string): Session {
    return new Session(this.agent, key, { templateId: this.session.templateId });
  }

  async #listModels(): Promise<void> {
    const { current, allowed } = await this.session.modelStatus();
    this.#say(`model ${modelName(current)}`, Style.DIM);
    for (const choice of allowed) {
      const chosen = choice.provider === current.provider && choice.model === current.model;
      const efforts = choice.reasoningEfforts.join(", ");
      const suffix = efforts ? `  efforts: ${efforts}` : "";
      this.#say(`  ${chosen ? "▸" : " "} ${choice.provider}/${choice.model}${suffix}`, Style.DIM);
    }
    this.#say(
      allowed.length < 2
        ? "this agent allows no other models; list them in " +
            "new Agent({ switchableModels: [...] }) to switch"
        : "switch with /model NAME [effort]",
      Style.DIM,
    );
  }

  async #switchModel(arg: string): Promise<void> {
    const [name, effort, ...rest] = arg.split(/\s+/).filter(Boolean);
    if (rest.length > 0) {
      this.#say("usage: /model [NAME [effort]]", Style.YELLOW);
      return;
    }
    let change: ModelSwitch;
    try {
      if (name === undefined) {
        await this.#listModels();
        return;
      }
      if (name === "default") {
        change = await this.session.resetModel();
      } else {
        const efforts = Object.values(ReasoningEffort);
        const known = efforts.find((value) => value === effort);
        if (effort !== undefined && known === undefined) {
          this.#say(
            `unknown reasoning effort '${effort}'; expected one of ${efforts.join(", ")}`,
            Style.YELLOW,
          );
          return;
        }
        change = await this.session.switchModel(name, known ?? null);
      }
    } catch (error) {
      if (!(error instanceof BorrilRpcError)) throw error;
      this.#say(`cannot switch to ${arg}: ${error.message}`, Style.YELLOW);
      return;
    }
    this.#say(`model ${modelName(change.current)} from the next turn`, Style.DIM);
  }

  async #headMove(name: "/undo" | "/redo", arg: string): Promise<void> {
    const undo = name === "/undo";
    if (arg && !(undo && isNumber(arg) && Number(arg) > 0)) {
      this.#say(`usage: ${undo ? "/undo [n]" : "/redo"}`, Style.YELLOW);
      return;
    }
    let report: Awaited<ReturnType<Session["undo"]>>;
    try {
      report = undo ? await this.session.undo(arg ? Number(arg) : 1) : await this.session.redo();
    } catch (error) {
      if (!(error instanceof BorrilRpcError)) throw error;
      this.#say(`cannot ${name.slice(1)}: ${error.message}`, Style.YELLOW);
      return;
    }
    const turns = report.turnIds.length;
    this.#say(`${undo ? "undid" : "redid"} ${turns} turn${turns === 1 ? "" : "s"}`, Style.DIM);
    if (!undo) return;
    for (const effect of report.sideEffects) {
      switch (effect.kind) {
        case "tool_call": {
          const tool = stripControls(effect.toolName || "a tool");
          const failed = effect.isError ? " (with an error)" : "";
          this.#say(`  ${tool} ran${failed} and is not undone`, Style.YELLOW);
          break;
        }
        case "profile_patch":
          this.#say("  a profile change stays in the profile", Style.YELLOW);
          break;
        default:
          this.#say("  a side effect stays done", Style.YELLOW);
      }
    }
  }

  async #history(arg: string): Promise<void> {
    if (arg && !isNumber(arg)) {
      this.#say("usage: /history [n]", Style.YELLOW);
      return;
    }
    const entries: HistoryEntry[] = [];
    let afterSeq = 0;
    while (true) {
      const page = await this.session.history({ afterSeq, limit: HISTORY_PAGE });
      entries.push(...page.entries);
      if (page.entries.length < HISTORY_PAGE || page.latestSeq <= afterSeq) break;
      afterSeq = page.latestSeq;
    }
    if (entries.length === 0) {
      this.#say("no history yet", Style.DIM);
      return;
    }
    const last = arg ? Number(arg) : entries.length;
    printHistory(this.printer, last > 0 ? entries.slice(-last) : []);
  }

  /**
   * Sends a message in the current session and streams the turn.
   *
   * If the turn suspends for a tool approval, prompts on the terminal for a decision; for a
   * question or a plan approval, shows its options and sends the chosen answer. Resumes the turn
   * until it finishes, fails or the user rejects it. When the daemon refuses an answer, prints why
   * and asks again, unless the interaction was already answered or is no longer pending.
   *
   * Any error that is not a turn failure, interruption, suspension or refused answer is thrown,
   * such as a `BorrilRpcError` from starting the turn.
   *
   * @param message Message content passed to `Session.stream`, such as text.
   * @returns The completed turn's reply, or `null` when the turn failed, was interrupted, was
   *   rejected at an approval prompt, or its interaction was already answered elsewhere. Failed
   *   turns still count toward the REPL's usage totals.
   */
  async send(message: string | object): Promise<TurnReply | null> {
    const { session } = this;
    let outcome = await this.#turn((signal) => session.stream(message, { signal }));
    while (outcome instanceof Suspended) {
      const { interactionId } = outcome;
      const decision = await this._decide(outcome);
      try {
        outcome = await this.#turn((signal) =>
          session.resumeStream(interactionId, decision, { signal }),
        );
      } catch (error) {
        if (!(error instanceof BorrilRpcError)) throw error;
        this.#say(stripControls(error.message), Style.YELLOW);
        if (error.code === ALREADY_ANSWERED_CODE || error.code === INTERACTION_NOT_PENDING_CODE) {
          return null;
        }
      }
    }
    return outcome;
  }

  async #turn(
    makeStream: (signal: AbortSignal) => TurnStream,
  ): Promise<TurnReply | Suspended | null> {
    this.printer.startTurn();
    const interrupt = new AbortController();
    const release = onInterrupt(() => interrupt.abort(new BorrilError("interrupted")));
    try {
      const reply = await _collect(
        makeStream(interrupt.signal),
        async (finished) => finished,
        (event) => this.printer.handle(event),
      );
      this.#record(reply.usage, reply.cost);
      return reply;
    } catch (error) {
      if (interrupt.signal.aborted) {
        this.#say("interrupted", Style.YELLOW);
        await this.session.cancel().catch(() => undefined);
        return null;
      }
      if (error instanceof BorrilSuspendedError) return error.suspended;
      if (error instanceof BorrilTurnError) {
        this.#record(error.failed.usage, error.failed.cost);
        return null;
      }
      throw error;
    } finally {
      release();
    }
  }

  #record(usage: Usage | null, cost: Cost | null): void {
    this.turns += 1;
    this.totalUsage = addUsage(this.totalUsage, usage);
    this.totalCost = addCost(this.totalCost, cost);
  }

  /** @internal */
  async _decide(suspended: Suspended): Promise<ResumeDecision> {
    const { dialog } = suspended;
    if (dialog !== null && !isToolApproval(suspended.kind)) return this.#answerDialog(dialog);
    while (true) {
      const answer = await this.#read("approve? [y]es / [n]o / [e]dit args: ");
      if (answer === null) {
        this.#say("rejected", Style.YELLOW);
        return ResumeDecision.reject("interrupted by user");
      }
      switch (answer.trim().toLowerCase()) {
        case "y":
        case "yes":
          return ResumeDecision.approve();
        case "n":
        case "no": {
          const reason = await this.#read("reason (optional): ");
          return ResumeDecision.reject((reason ?? "").trim() || "denied by user");
        }
        case "e":
        case "edit": {
          const raw = await this.#read("new args as JSON: ");
          if (raw === null) break;
          try {
            return ResumeDecision.edit(JSON.parse(raw));
          } catch (error) {
            if (!(error instanceof SyntaxError)) throw error;
            this.#say(`invalid JSON: ${error.message}`, Style.YELLOW);
          }
          break;
        }
        default:
          this.#say("answer y, n or e", Style.DIM);
      }
    }
  }

  async #answerDialog(dialog: Dialog): Promise<ResumeDecision> {
    if (dialog.body) this.#say(stripControls(dialog.body), Style.DIM);
    const answers: DialogAnswer[] = [];
    for (const question of dialog.questions) {
      const answer = await this.#answerQuestion(question);
      if (answer === null) {
        this.#say("declined", Style.YELLOW);
        return ResumeDecision.reject("declined by user");
      }
      answers.push(answer);
    }
    return ResumeDecision.answer(answers);
  }

  async #answerQuestion(question: DialogQuestion): Promise<DialogAnswer | null> {
    const { id, options, multiSelect, allowFreeText } = question;
    this.#say(`  ${stripControls(question.text)}`);
    for (const [index, option] of options.entries()) {
      const description = option.description ? ` - ${stripControls(option.description)}` : "";
      this.#say(`    ${index + 1}. ${stripControls(option.label)}${description}`);
    }
    let hint = options.length > 0 ? `choose 1-${options.length}` : "";
    if (multiSelect && options.length > 0) hint += ", several separated by commas";
    if (allowFreeText) hint += hint ? ", or type an answer" : "type an answer";
    hint += "; empty to decline: ";
    while (true) {
      const raw = await this.#read(hint);
      if (raw === null || !raw.trim()) return null;
      const picks = raw.split(",").map((pick) => pick.trim());
      const selected = picks.flatMap((pick) => (isNumber(pick) && options[Number(pick) - 1]) || []);
      if (selected.length === picks.length) {
        if (picks.length === 1 || multiSelect) {
          const chosen = selected.map((option) => option.id);
          let text: string | null = null;
          if (allowFreeText && chosen.includes(REJECT_OPTION)) {
            text = ((await this.#read("reason (optional): ")) ?? "").trim() || null;
          }
          return new DialogAnswer({ questionId: id, selected: chosen, text });
        }
      } else if (allowFreeText) {
        return new DialogAnswer({ questionId: id, text: raw.trim() });
      }
      this.#say("choose one of the numbers shown", Style.DIM);
    }
  }
}

function freshKey(): string {
  return `repl-${randomBytes(4).toString("hex")}`;
}
