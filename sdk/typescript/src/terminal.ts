import { isToolApproval } from "./dialogs.ts";
import type { AgentEvent, Cost, Suspended, Usage } from "./events.ts";
import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import { isObject } from "./wire.ts";

const RESET = "\u001b[0m";

/**
 * ANSI codes for `TerminalPrinter.style`.
 *
 * @internal
 */
export const Style = {
  DIM: "\u001b[2m",
  ITALIC: "\u001b[3m",
  RED: "\u001b[31m",
  GREEN: "\u001b[32m",
  YELLOW: "\u001b[33m",
  CYAN: "\u001b[36m",
  BOLD: "\u001b[1m",
} as const;

const ESC = "\u001b";
const BEL = "\u0007";
const ESCAPE_SEQUENCE = new RegExp(
  `${ESC}(?:\\[[0-?]*[ -/]*[@-~]|\\][^${BEL}${ESC}]*(?:${BEL}|${ESC}\\\\)?|[@-Z\\\\-_])`,
  "g",
);
const CONTROL = /[^\P{Cc}\t\n]|[\u200e\u200f\u202a-\u202e\u2066-\u2069]/gu;
const JSON_TOKEN = /"[^"\\]*(?:\\.[^"\\]*)*"|[,:]/g;

/** Where terminal output goes: `process.stdout`, or anything with a `write` method. */
export interface TextOutput {
  /** Writes text as it is, without adding a newline. */
  write(text: string): unknown;
  /** Whether the output is a terminal; colors are off by default when it is not. */
  readonly isTTY?: boolean | undefined;
}

/** Options of `TerminalPrinter`. */
export interface TerminalPrinterOptions {
  /** Show the model's streamed reasoning. `true` by default. */
  reasoning?: boolean | undefined;
  /** Show tool calls and their results. `true` by default. */
  tools?: boolean | undefined;
  /** Show token usage and cost after each turn. `false` by default. */
  usage?: boolean | undefined;
  /**
   * Use ANSI colors. By default they are off when `NO_COLOR` is set, on when `FORCE_COLOR` is
   * set, and otherwise on only when `out` is a terminal.
   */
  color?: boolean | null | undefined;
}

const OPTION_NAMES: OptionNames<TerminalPrinterOptions> = {
  reasoning: true,
  tools: true,
  usage: true,
  color: true,
};

/**
 * Removes terminal escape sequences and control characters from text.
 *
 * @param text Text to clean before printing or displaying.
 * @returns The text without escape sequences or control characters.
 */
export function stripControls(text: string): string {
  return text.replace(ESCAPE_SEQUENCE, "").replace(CONTROL, "");
}

function useColor(out: TextOutput): boolean {
  if (process.env.NO_COLOR) return false;
  if (process.env.FORCE_COLOR) return true;
  return out.isTTY === true;
}

function toJson(value: unknown): string {
  try {
    const text = JSON.stringify(value, (_key, item: unknown) =>
      typeof item === "bigint" ? String(item) : item,
    );
    if (text === undefined) return String(value);
    return text.replace(JSON_TOKEN, (token) =>
      token === "," || token === ":" ? `${token} ` : token,
    );
  } catch {
    return String(value);
  }
}

function short(value: unknown, limit: number): string {
  if (value === null || value === undefined) return "";
  const raw = typeof value === "string" ? value : toJson(value);
  const text = stripControls(raw).replace(/\s+/g, " ").trim();
  if (text.length <= limit) return text;
  const chars = Array.from(text);
  return chars.length > limit ? `${chars.slice(0, limit - 1).join("")}…` : text;
}

/**
 * Formats a tool call as a short, single-line string for display.
 *
 * @param name Name of the tool.
 * @param args Tool arguments to show as `key=value` pairs.
 * @param limit Maximum length of the returned string before truncation.
 * @returns The formatted call, with long arguments and output shortened by `…` and control
 *   characters removed.
 */
export function formatCall(name: string, args: Record<string, unknown>, limit = 120): string {
  const parts = Object.entries(args).map(([key, value]) => `${key}=${short(toJson(value), 60)}`);
  return short(`${name}(${parts.join(", ")})`, limit);
}

function fullCall(name: string, args: Record<string, unknown>): string {
  const parts = Object.entries(args).map(([key, value]) => `${key}=${toJson(value)}`);
  return stripControls(`${name}(${parts.join(", ")})`);
}

/**
 * Formats token counts and cost as a one-line usage summary.
 *
 * @param usage Token counts to show, or `null` to omit them.
 * @param cost Cost to show when pricing is known, or `null` to omit it.
 * @returns The usage summary, or an empty string when there is nothing to show.
 */
export function formatUsage(
  usage: Usage | null | undefined,
  cost: Cost | null | undefined,
): string {
  const count = (tokens: number) => tokens.toLocaleString("en-US");
  const bits: string[] = [];
  if (usage) {
    bits.push(`${count(usage.inputTokens)} in`);
    if (usage.cachedReadTokens) bits.push(`${count(usage.cachedReadTokens)} cached`);
    bits.push(`${count(usage.outputTokens)} out`);
    if (usage.reasoningTokens) bits.push(`${count(usage.reasoningTokens)} reasoning`);
  }
  if (cost?.pricingKnown) bits.push(`$${cost.totalUsd.toFixed(4)}`);
  return bits.join(" · ");
}

/**
 * Renders agent events to a text output as a terminal-friendly transcript.
 *
 * Pass an `AgentEvent` to `handle` to show streamed reasoning and answer text, tool calls and
 * results, retries, failures and suspensions. Use `startTurn` before each turn and `style` or
 * `line` to print your own lines in the same format.
 *
 * @example
 * ```ts
 * const printer = new TerminalPrinter(process.stdout, { usage: true });
 * printer.startTurn();
 * for await (const event of agent.stream("Best picnic city?")) printer.handle(event);
 * ```
 */
export class TerminalPrinter {
  /** Where the printer writes. */
  readonly out: TextOutput;
  /** Whether the model's streamed reasoning is shown. */
  reasoning: boolean;
  /** Whether tool calls and their results are shown. */
  tools: boolean;
  /** Whether token usage and cost are shown after each turn. */
  usage: boolean;
  /** Whether output uses ANSI colors. */
  color: boolean;
  #mode: "text" | "reasoning" | null = null;
  #atLineStart = true;
  #textSeen = false;

  /**
   * Creates a printer that writes to `out`.
   *
   * @param out Where to write; `process.stdout` by default.
   * @param options What to show.
   */
  constructor(out: TextOutput | null = null, options: TerminalPrinterOptions = {}) {
    refuseUnknownOptions("TerminalPrinter", options, OPTION_NAMES);
    this.out = out ?? process.stdout;
    this.reasoning = options.reasoning ?? true;
    this.tools = options.tools ?? true;
    this.usage = options.usage ?? false;
    this.color = options.color ?? useColor(this.out);
  }

  /**
   * Wraps text in ANSI style codes when color output is enabled.
   *
   * @param text Text to style.
   * @param codes ANSI escape sequences to apply, such as dim or bold.
   * @returns The styled text, or `text` unchanged when color is off or no codes are given.
   */
  style(text: string, ...codes: string[]): string {
    if (!this.color || codes.length === 0) return text;
    return codes.join("") + text + RESET;
  }

  /**
   * Writes text to the output without adding a newline.
   *
   * @param text Text to write; an empty string is ignored.
   */
  write(text: string): void {
    if (!text) return;
    this.out.write(text);
    this.#atLineStart = text.endsWith("\n");
  }

  /**
   * Writes a complete line, finishing any partial line first.
   *
   * @param text Text for the line; omit for a blank line.
   */
  line(text = ""): void {
    this.endLine();
    this.write(`${text}\n`);
    this.#mode = null;
  }

  /** Ends the current line with a newline if text is still open on it. */
  endLine(): void {
    if (!this.#atLineStart) this.write("\n");
  }

  #enter(mode: "text" | "reasoning"): void {
    if (this.#mode === mode) return;
    this.endLine();
    if (mode === "text" && this.#mode === "reasoning") this.write("\n");
    this.#mode = mode;
  }

  /** Resets per-turn display state before a new turn begins. */
  startTurn(): void {
    this.#mode = null;
    this.#textSeen = false;
  }

  /**
   * Prints an agent event according to the printer's options.
   *
   * @param event The event to render. Text and reasoning deltas stream in place; tool calls,
   *   results, retries and terminal events appear as lines. Events the printer does not display
   *   are ignored.
   */
  handle(event: AgentEvent): void {
    switch (event.type) {
      case "reasoning_delta": {
        const text = this.reasoning ? stripControls(event.text) : "";
        if (text) {
          this.#enter("reasoning");
          this.write(this.style(text, Style.DIM, Style.ITALIC));
          this.#atLineStart = text.endsWith("\n");
        }
        break;
      }
      case "text_delta":
        if (event.text) {
          this.#enter("text");
          this.#textSeen = true;
          this.write(stripControls(event.text));
        }
        break;
      case "tool_call":
        if (this.tools) this.line(callLine(this, event.name, event.args));
        break;
      case "tool_result":
        if (this.tools) this.line(resultLine(this, event.content, event.isError));
        break;
      case "retrying": {
        const detail = event.diagnostics ? `: ${short(event.diagnostics, 120)}` : "";
        const reason = event.reason || "retry";
        this.line(
          this.style(`↻ retrying (${reason}, attempt ${event.attempt})${detail}`, Style.DIM),
        );
        break;
      }
      case "turn_completed": {
        if (!this.#textSeen && event.text) {
          this.#enter("text");
          this.write(stripControls(event.text));
        }
        this.endLine();
        const summary = this.usage ? formatUsage(event.usage, event.cost) : "";
        if (summary) this.line(this.style(summary, Style.DIM));
        this.#mode = null;
        break;
      }
      case "turn_failed":
        this.line(
          this.style(`error (${event.code}): ${stripControls(String(event.detail))}`, Style.RED),
        );
        break;
      case "suspended":
        this.line(this.style(`⏸ ${describeSuspension(event)}`, Style.YELLOW));
        break;
    }
  }
}

function callLine(printer: TerminalPrinter, name: string, args: unknown): string {
  const call = formatCall(name, isObject(args) ? args : {});
  return printer.style("→ ", Style.CYAN) + printer.style(call, Style.BOLD);
}

function resultLine(printer: TerminalPrinter, content: unknown, isError: boolean): string {
  const body = short(content, 160);
  return isError
    ? printer.style("  ✗ ", Style.RED) + printer.style(body || "failed", Style.RED)
    : printer.style("  ← ", Style.GREEN) + printer.style(body, Style.DIM);
}

/**
 * Returns a short human-readable prompt for a suspended turn.
 *
 * @param event The suspension to describe, including its kind, prompt and payload.
 * @returns Text such as an approval question, the prompt, or a generic note that the interaction
 *   awaits a decision.
 */
export function describeSuspension(event: Suspended): string {
  const payload = isObject(event.payload) ? event.payload : {};
  const toolName = payload.tool || payload.tool_name;
  const call = fullCall(String(toolName), isObject(payload.args) ? payload.args : {});
  if (toolName && isToolApproval(event.kind)) return `Allow ${call}?`;
  if (toolName && event.prompt) return `${stripControls(event.prompt)}\n  ${call}`;
  if (event.prompt) return stripControls(event.prompt);
  if (toolName) return `approval needed to run ${call}`;
  const empty =
    event.payload === null ||
    event.payload === undefined ||
    (isObject(event.payload) && Object.keys(event.payload).length === 0);
  if (!empty) return `${event.kind}: ${short(event.payload, 160)}`;
  return `${event.kind || "interaction"} awaiting a decision`;
}

function userText(payload: unknown): string {
  if (isObject(payload) && Object.keys(payload).join() === "message") {
    const { message } = payload;
    return stripControls(typeof message === "string" ? message : toJson(message));
  }
  return stripControls(typeof payload === "string" ? payload : toJson(payload));
}

/**
 * Prints stored session history entries through a terminal printer.
 *
 * Renders user messages, assistant text and tool calls, tool results and system notices, marking
 * interrupted turns and separating turns with a blank line.
 *
 * @param printer Printer whose style and line methods format the output.
 * @param entries History entries as returned by `Session.history`, in order.
 */
export function printHistory(printer: TerminalPrinter, entries: readonly unknown[]): void {
  let lastTurn: unknown = null;
  for (const entry of entries) {
    if (!isObject(entry) || !isObject(entry.kind)) continue;
    const tags = Object.entries(entry.kind);
    const [first] = tags;
    if (first === undefined || tags.length !== 1) continue;
    const [tag, content] = first;
    const body = isObject(content) ? content : {};
    const turnId = entry.turn_id ?? null;
    if (lastTurn !== null && turnId !== lastTurn && tag === "UserInput") printer.line();
    lastTurn = turnId;
    const interrupted = isObject(entry.metadata) && entry.metadata.interrupted;
    const suffix = interrupted ? printer.style(" (interrupted)", Style.DIM) : "";
    switch (tag) {
      case "UserInput":
        printer.line(printer.style("> ", Style.BOLD, Style.CYAN) + userText(body.payload));
        break;
      case "AssistantText":
        printer.line(stripControls(String(body.text || "")) + suffix);
        break;
      case "AssistantToolCalls":
        if (body.text) printer.line(stripControls(String(body.text)));
        for (const call of Array.isArray(body.calls) ? body.calls : []) {
          if (!isObject(call)) continue;
          printer.line(callLine(printer, String(call.tool_name ?? ""), call.args) + suffix);
        }
        break;
      case "ToolResult":
        printer.line(resultLine(printer, body.content, Boolean(body.is_error)));
        break;
      case "SystemNotice":
        printer.line(printer.style(`· ${stripControls(String(body.text ?? ""))}`, Style.DIM));
        break;
    }
  }
}
