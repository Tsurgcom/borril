import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import { brand, hasBrand, type JsonSchema, repr, shown } from "./schema.ts";
import {
  type AnyTool,
  type RawToolDefinition,
  Tool,
  type ToolDefinition,
  type ToolParams,
} from "./tools.ts";
import { BorrilValueError, isObject } from "./wire.ts";

const NAME_RE = /^[a-z0-9][a-z0-9_.:-]{0,63}$/;

function requireName(name: unknown): void {
  if (typeof name !== "string") {
    throw new TypeError(`a command needs a name, got ${shown(name)}`);
  }
  if (!NAME_RE.test(name)) {
    throw new BorrilValueError(
      `invalid command name ${repr(name)}: use lowercase letters, digits, '-', '_', '.' and ':'`,
    );
  }
}

/** Prefix of the hidden tools that run handler commands. */
export const HANDLER_TOOL_PREFIX = "command__";

/** What running a command does. A newer daemon may report other kinds. */
export type CommandKind =
  "ui" | "session" | "prompt" | "skill" | "handler" | (string & Record<never, never>);

/** A slash command as `Session.commands` lists it. */
export interface CommandInfo {
  /** The name typed after `/`. */
  readonly name: string;
  /** One line for a menu. */
  readonly description: string;
  /** What running it does. */
  readonly kind: CommandKind;
  /** Who registered it: `"builtin"`, `"skill"`, `"plugin"` or `"host"`. */
  readonly source: "builtin" | "skill" | "plugin" | "host" | (string & Record<never, never>);
  /** The plugin that registered it, or `null`. */
  readonly plugin: string | null;
  /** JSON Schema of the arguments. */
  readonly argsSchema: JsonSchema;
  /** Placeholder a menu shows after the name, or `null`. */
  readonly argHint: string | null;
}

/** What a command returned, when a line ran a command instead of a turn. */
export interface CommandResult {
  /** The command's name. */
  readonly name: string;
  /** The command's kind. A `"ui"` command is left to the interface. */
  readonly kind: CommandKind;
  /** The command's result, such as a compaction report or a handler's return value. */
  readonly result: unknown;
  /** Session key to continue in after `/new` or `/fork`, otherwise `null`. */
  readonly switchTo: string | null;
  /** Whether a handler reported an error. */
  readonly isError: boolean;
}

/** The settings of a `Command` other than its name. */
export interface CommandOptions {
  /** What running it does. */
  readonly kind: "prompt" | "skill" | "ui" | "handler";
  /** One line for a menu. */
  readonly description?: string | null;
  /** For `"prompt"`, the instructions the model reads before the rest of the line. */
  readonly prompt?: string | null;
  /** For `"skill"`, the name of the skill to load. */
  readonly skill?: string | null;
  /**
   * For `"handler"`, the tool that runs when the user types the command; its
   * parameters are the command's arguments.
   */
  readonly handler?: AnyTool | null;
  /** Placeholder a menu shows after the name. */
  readonly argHint?: string | null;
}

const OPTION_NAMES: OptionNames<CommandOptions> = {
  kind: true,
  description: true,
  prompt: true,
  skill: true,
  handler: true,
  argHint: true,
};
const PROMPT_NAMES: OptionNames<Parameters<typeof Command.prompt>[2] & object> = {
  description: true,
  argHint: true,
};
const SKILL_NAMES: OptionNames<Parameters<typeof Command.skill>[2] & object> = {
  description: true,
};
const UI_NAMES: OptionNames<Parameters<typeof Command.ui>[1] & object> = { description: true };

/**
 * A slash command users can type in a chat interface.
 *
 * Build one with `Command.prompt`, `Command.skill`, `Command.ui` or `command`,
 * and pass it to `new Agent({ commands })`. A command the host registers
 * overrides a built-in, skill or plugin command of the same name.
 */
export class Command {
  static {
    brand(Command, "Command");
  }

  /** The name typed after `/`. */
  readonly name: string;
  /** `"prompt"`, `"skill"`, `"ui"` or `"handler"`. */
  readonly kind: CommandOptions["kind"];
  /** One line for a menu. */
  readonly description: string;
  /** For a `"prompt"` command, the instructions the model reads before the rest of the line. */
  readonly promptText: string | null;
  /** For a `"skill"` command, the skill it loads. */
  readonly skillId: string | null;
  /** For a `"handler"` command, the tool that runs it. */
  readonly handler: AnyTool | null;
  /** Placeholder a menu shows after the name. */
  readonly argHint: string | null;

  /**
   * Creates a command; prefer `Command.prompt`, `Command.skill`, `Command.ui` or
   * `command`.
   *
   * @param name - The name typed after `/`: lowercase letters, digits, `-`, `_`,
   *   `.` and `:`.
   * @param options - The command's kind and settings.
   * @throws {BorrilValueError} `name` has characters outside the allowed set.
   * @throws {TypeError} The name or the options are missing.
   */
  constructor(name: string, options: CommandOptions) {
    requireName(name);
    if (!isObject(options)) {
      throw new TypeError(
        `command '${name}' needs options with a kind; ` +
          "Command.prompt, Command.skill, Command.ui and command() set it",
      );
    }
    refuseUnknownOptions(`command '${name}'`, options, OPTION_NAMES);
    this.name = name;
    this.kind = options.kind;
    this.description = options.description ?? "";
    this.promptText = options.prompt ?? null;
    this.skillId = options.skill ?? null;
    this.handler = options.handler ?? null;
    this.argHint = options.argHint ?? null;
  }

  /**
   * Adds instructions ahead of the rest of the line, then sends it.
   *
   * @param name - The name typed after `/`.
   * @param instructions - Text the model reads before the message.
   * @param options.description - One line for a menu.
   * @param options.argHint - Placeholder a menu shows after the name. Defaults to
   *   `"[message]"`; `null` shows none.
   * @returns The command.
   */
  static prompt(
    name: string,
    instructions: string,
    options: { readonly description?: string | null; readonly argHint?: string | null } = {},
  ): Command {
    refuseUnknownOptions("Command.prompt", options, PROMPT_NAMES);
    const { description, argHint = "[message]" } = options;
    return new Command(name, { kind: "prompt", description, prompt: instructions, argHint });
  }

  /**
   * Loads one of the agent's skills under another name.
   *
   * Every skill already appears as `/skill-name`; use this for an alias.
   *
   * @param name - The name typed after `/`.
   * @param skill - Name of the skill to load.
   * @param options.description - One line for a menu.
   * @returns The command.
   */
  static skill(
    name: string,
    skill: string,
    options: { readonly description?: string | null } = {},
  ): Command {
    refuseUnknownOptions("Command.skill", options, SKILL_NAMES);
    return new Command(name, { kind: "skill", description: options.description, skill });
  }

  /**
   * Lists a command that only the user interface handles.
   *
   * @param name - The name typed after `/`.
   * @param options.description - One line for a menu.
   * @returns The command.
   */
  static ui(name: string, options: { readonly description?: string | null } = {}): Command {
    refuseUnknownOptions("Command.ui", options, UI_NAMES);
    return new Command(name, { kind: "ui", description: options.description });
  }

  /**
   * Returns the command as the daemon's template registration takes it.
   *
   * @returns The wire parameters.
   */
  toWire(): Record<string, unknown> {
    const wire: Record<string, unknown> = {
      name: this.name,
      kind: this.kind,
      description: this.description,
    };
    if (this.promptText !== null) {
      wire.prompt = this.promptText;
    }
    if (this.skillId !== null) {
      wire.skill = this.skillId;
    }
    if (this.handler !== null) {
      wire.tool = this.handler.name;
      wire.args_schema = this.handler.paramsSchema;
    }
    if (this.argHint !== null) {
      wire.arg_hint = this.argHint;
    }
    return wire;
  }
}

/**
 * Returns whether a value is a `Command`, from any copy of this package.
 *
 * @internal
 */
export function isCommand(value: unknown): value is Command {
  return hasBrand(value, "Command");
}

/** What `command` takes to make a handler command. */
export interface CommandDefinition<P extends ToolParams, Result>
  extends Pick<ToolDefinition<P, Result>, "name" | "params" | "paramsSchema" | "run"> {
  /** One line for a menu. */
  readonly description?: string | null;
  /** Placeholder a menu shows after the name. */
  readonly argHint?: string | null;
}

/** What `command` takes to make a handler command whose arguments are a raw JSON Schema. */
export interface RawCommandDefinition<Result>
  extends Pick<RawToolDefinition<Result>, "name" | "params" | "paramsSchema" | "run"> {
  /** One line for a menu. */
  readonly description?: string | null;
  /** Placeholder a menu shows after the name. */
  readonly argHint?: string | null;
}

const DEFINITION_NAMES: OptionNames<CommandDefinition<ToolParams, unknown>> = {
  name: true,
  description: true,
  params: true,
  paramsSchema: true,
  argHint: true,
  run: true,
};

/**
 * Makes a slash command that runs a function when the user types it.
 *
 * The parameters are the command's typed arguments, stated as a tool's are, and
 * the return value is the command's result. The model never sees it.
 *
 * @param definition - The command's `name` as typed after `/`, its menu
 *   `description`, `params`, `argHint` and `run`.
 * @param definition.name - The name typed after `/`: lowercase letters, digits, `-`,
 *   `_`, `.` and `:`.
 * @param definition.params - The command's arguments: an object of `s` schemas, an
 *   `s.object(...)`, or a Standard Schema such as `z.object(...)`. Leave it out for a
 *   command that takes none.
 * @param definition.paramsSchema - Listed as the command's arguments instead of the
 *   schema made from `params`. Without `params`, the arguments reach `run`
 *   unchecked, apart from being an object.
 * @param definition.run - Runs the command with its checked arguments and returns its
 *   result. It may be async.
 * @returns The command.
 * @throws {BorrilValueError} The name has characters outside the allowed set.
 * @throws {TypeError} The name or function is missing, or `params` is not a schema of
 *   an object.
 *
 * @example
 * ```ts
 * const status = command({
 *   name: "status",
 *   description: "Shows an order's status.",
 *   params: { order: s.string("Order number.") },
 *   argHint: "[order]",
 *   run: async ({ order }) => lookUp(order),
 * });
 * const agent = new Agent({ model, commands: [status] });
 * ```
 */
export function command<Result, P extends ToolParams = Record<never, never>>(
  definition: CommandDefinition<P, Result> & { readonly paramsSchema?: null },
): Command;
/**
 * Makes a slash command from a raw JSON Schema; its arguments are not checked.
 *
 * @param definition - The command's `name` as typed after `/`, its menu
 *   `description`, `paramsSchema`, `argHint` and `run`.
 * @param definition.name - The name typed after `/`: lowercase letters, digits, `-`,
 *   `_`, `.` and `:`.
 * @param definition.paramsSchema - JSON Schema of the arguments, an object schema.
 * @param definition.params - Must be left out; use {@link CommandDefinition} for it.
 * @param definition.run - Runs the command with its arguments as they came and returns
 *   its result.
 * @returns The command.
 * @throws {BorrilValueError} The name has characters outside the allowed set.
 * @throws {TypeError} `paramsSchema` is a schema that belongs in `params`.
 */
export function command<Result>(definition: RawCommandDefinition<Result>): Command;
/**
 * Makes a slash command that checks its arguments with `params` and lists
 * `paramsSchema` instead.
 *
 * @param definition - The command's `name` as typed after `/`, its menu
 *   `description`, `params`, `paramsSchema`, `argHint` and `run`.
 * @returns The command.
 * @throws {BorrilValueError} The name has characters outside the allowed set.
 * @throws {TypeError} The name or function is missing, or `params` is not a schema of
 *   an object.
 */
export function command<Result, P extends ToolParams = Record<never, never>>(
  definition: CommandDefinition<P, Result>,
): Command;
export function command(definition: CommandDefinition<ToolParams, unknown>): Command {
  if (!isObject(definition) || typeof definition.run !== "function") {
    throw new TypeError(`a command needs a run function, got ${shown(definition)}`);
  }
  const { name, description, argHint, params, paramsSchema, run } = definition;
  requireName(name);
  refuseUnknownOptions(`command '${name}'`, definition, DEFINITION_NAMES);
  const handler = new Tool<unknown, unknown>({
    name: HANDLER_TOOL_PREFIX + name.replace(/[-.]/g, "_"),
    description: description || name,
    params,
    paramsSchema,
    run,
  });
  handler._receiver = definition;
  return new Command(name, {
    kind: "handler",
    description: (description ?? "").trim(),
    handler,
    argHint,
  });
}
