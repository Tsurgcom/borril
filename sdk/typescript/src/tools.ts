import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import {
  brand,
  checkFields,
  hasBrand,
  type InferShape,
  inferToolParamsSchema,
  isSchema,
  isStandardSchema,
  type JsonSchema,
  type Presence,
  paramFields,
  repr,
  type Schema,
  type Shape,
  type StandardIssue,
  type StandardSchema,
  shown,
  standardJsonSchema,
  ToolArgumentError,
  type ToolParams,
  typeName,
} from "./schema.ts";
import { Concurrency, Permission, Recovery, type ToolContext, Trust } from "./types.ts";
import { BorrilValueError, isObject } from "./wire.ts";

export { inferToolParamsSchema, ToolArgumentError, type ToolParams };

/** The arguments a tool's `run` receives, worked out from its `params`. */
export type ToolArgs<P> = P extends {
  readonly "~standard": { readonly types?: infer Types };
}
  ? NonNullable<Types> extends { readonly output: infer Output }
    ? Output
    : Record<string, unknown>
  : P extends Shape
    ? InferShape<P>
    : Record<string, never>;

/** The function behind a tool. */
export type ToolRun<Args, Result> = {
  run(args: Args, ctx: ToolContext): Result;
}["run"];

/** How a tool behaves, apart from its parameters and its function. */
export interface ToolOptions {
  /** Tool name shown to the model. */
  readonly name?: string | null;
  /** What the tool does, for the model. Defaults to the tool's name. */
  readonly description?: string | null;
  /**
   * JSON Schema shown to the model instead of the one made from `params`.
   *
   * Without `params`, the arguments reach `run` unchecked, apart from being an
   * object.
   */
  readonly paramsSchema?: JsonSchema | null;
  /**
   * How calls may overlap. `Concurrency.READ_ONLY_PARALLEL` (the default) lets
   * a call run alongside other read-only calls. `Concurrency.EXCLUSIVE` runs it
   * alone, and `Concurrency.resourceKeyed(key)` serialises it with calls that
   * share the key.
   */
  readonly concurrency?: Concurrency | null;
  /**
   * `Trust.UNTRUSTED_EXTERNAL` marks results that carry outside content, such as
   * web pages, so the model treats them as data. Defaults to `Trust.TRUSTED`.
   */
  readonly trust?: Trust | null;
  /** Hides the tool until the model finds it through tool search. */
  readonly deferred?: boolean | null;
  /** How long a call may run before it fails, in milliseconds. Defaults to 60,000. */
  readonly timeoutMs?: number | null;
  /**
   * When a call needs approval. Defaults to `Permission.ASK_IF_MUTATING`, so a
   * call of an exclusive or resource-keyed tool is reviewed as the session's
   * mode says. `Permission.ALLOW` runs every call without review. The older
   * names `"never"`, `"on_request"` and `"always"` work too.
   */
  readonly permission?: Permission | "never" | "on_request" | "always" | null;
  /**
   * Older spelling of `permission`: `true` means `Permission.ASK` and `false`
   * means `Permission.ALLOW`. Ignored when `permission` is given.
   */
  readonly approval?: boolean | null;
  /**
   * What a restart does with a call it interrupted before the result was stored. Defaults to
   * `Recovery.MANUAL`, which ends the turn with `RecoveryRequired`.
   */
  readonly recovery?: Recovery | null;
}

/** What `tool` takes to make a tool. */
export interface ToolDefinition<P extends ToolParams, Result> extends ToolOptions {
  /** Tool name shown to the model. */
  readonly name: string;
  /**
   * The tool's parameters: an object of `s` schemas, an `s.object(...)`, or a
   * Standard Schema such as `z.object(...)`. Leave it out for a tool that takes
   * none.
   */
  readonly params?: P | null;
  /**
   * Runs a call with its checked arguments. It may be async.
   *
   * @param args - The arguments, with defaults filled in.
   * @param ctx - The call's context, with its ids and abort signal.
   * @returns What the model sees as the tool's result.
   */
  run(args: ToolArgs<P>, ctx: ToolContext): Result;
}

/** What `tool` takes to make a tool whose parameters are a raw JSON Schema. */
export interface RawToolDefinition<Result> extends ToolOptions {
  /** Tool name shown to the model. */
  readonly name: string;
  /** JSON Schema of the tool's arguments, an object schema. */
  readonly paramsSchema: JsonSchema;
  /** Must be left out; see `ToolDefinition`. */
  readonly params?: null;
  /**
   * Runs a call with the model's arguments as they came.
   *
   * @param args - The arguments, not checked against `paramsSchema`.
   * @param ctx - The call's context, with its ids and abort signal.
   * @returns What the model sees as the tool's result.
   */
  run(args: Record<string, unknown>, ctx: ToolContext): Result;
}

/** Any tool, whatever its arguments and result. */
export type AnyTool = Tool<unknown, unknown>;

/** Any plain object that `tool` accepts, for lists that take tools and definitions. */
export interface AnyToolDefinition extends ToolOptions {
  /** Tool name shown to the model. */
  readonly name: string;
  /** The tool's parameters, as in `ToolDefinition`. */
  readonly params?: ToolParams | null;
  /** Runs a call; make the definition with `tool` to have its arguments typed. */
  run(args: Record<string, unknown>, ctx: ToolContext): unknown;
}

/** A tool, or a definition as `tool` takes it. */
export type ToolSource = AnyTool | AnyToolDefinition;

const OPTION_NAMES: OptionNames<ToolOptions> = {
  name: true,
  description: true,
  paramsSchema: true,
  concurrency: true,
  trust: true,
  deferred: true,
  timeoutMs: true,
  permission: true,
  approval: true,
  recovery: true,
};
const DEFINITION_NAMES: OptionNames<AnyToolDefinition> = {
  ...OPTION_NAMES,
  params: true,
  run: true,
};

const PERMISSION_ALIASES: ReadonlyMap<string, Permission> = new Map([
  ["never", Permission.ALLOW],
  ["on_request", Permission.ASK_IF_MUTATING],
  ["always", Permission.ASK],
]);

function permissionOf(
  permission: string | null | undefined,
  approval: boolean | null | undefined,
): Permission {
  if (permission === undefined || permission === null) {
    if (approval === undefined || approval === null) {
      return Permission.ASK_IF_MUTATING;
    }
    return approval ? Permission.ASK : Permission.ALLOW;
  }
  const choices = Object.values(Permission);
  const known =
    PERMISSION_ALIASES.get(permission) ?? choices.find((choice) => choice === permission);
  if (known === undefined) {
    throw new BorrilValueError(
      `unknown permission ${repr(permission)}; use one of ${choices.join(", ")}`,
    );
  }
  return known;
}

function recoveryOf(recovery: string | null | undefined): Recovery {
  if (recovery === undefined || recovery === null) {
    return Recovery.MANUAL;
  }
  const choices = Object.values(Recovery);
  const known = choices.find((choice) => choice === recovery);
  if (known === undefined) {
    throw new BorrilValueError(
      `unknown recovery ${repr(recovery)}; use one of ${choices.join(", ")}`,
    );
  }
  return known;
}

/**
 * A function the model can call.
 *
 * Make one with `tool`, which works out the types of the arguments. Pass it to
 * `new Agent({ tools })` or register it on a client.
 */
export class Tool<Args = Record<string, unknown>, Result = unknown> {
  static {
    brand(Tool, "Tool");
  }

  /** Tool name shown to the model. */
  readonly name: string;
  /** Tool description shown to the model. */
  readonly description: string;
  /** JSON Schema of the tool's arguments. */
  readonly paramsSchema: JsonSchema;
  /** When a call needs approval. */
  readonly permission: Permission;
  /** What a restart does with an interrupted call. */
  readonly recovery: Recovery;
  /** How calls may overlap, in the form the daemon takes. */
  readonly concurrency: Concurrency;
  /** Whether results carry outside content. */
  readonly trust: Trust;
  /** Whether the model has to find the tool through tool search. */
  readonly deferred: boolean;
  /** How long a call may run before it fails, in milliseconds. */
  readonly timeoutMs: number;
  /** The function behind the tool. */
  readonly run: ToolRun<Args, Result>;
  /** @internal */
  readonly _params: ToolParams | null;
  /** @internal */
  readonly _fields: ReadonlyMap<string, Schema<unknown, Presence>> | null;
  /** @internal */
  readonly _known: ReadonlySet<string> | null;
  /** @internal */
  _receiver: unknown;

  /**
   * Creates a tool; prefer `tool`, which infers the argument types.
   *
   * @param definition - The tool's name, parameters, function and options.
   * @throws {BorrilValueError} `permission` or `recovery` is not a known value.
   * @throws {TypeError} The name or function is missing, the description is not
   *   text, `params` is not a schema of an object, or its library provides no JSON
   *   Schema and `paramsSchema` is not given.
   */
  constructor(definition: AnyToolDefinition) {
    if (!isObject(definition) || typeof definition.run !== "function") {
      throw new TypeError(`a tool needs a run function, got ${shown(definition)}`);
    }
    if (typeof definition.name !== "string" || definition.name === "") {
      throw new TypeError("a tool needs a name");
    }
    if (typeof (definition.description ?? "") !== "string") {
      throw new TypeError(
        `tool '${definition.name}': description must be a string, ` +
          `got ${shown(definition.description)}`,
      );
    }
    const { params, paramsSchema } = definition;
    refuseMisplacedSchema(definition);
    refuseUnknownOptions(`tool '${definition.name}'`, definition, DEFINITION_NAMES);
    const raw = (params === undefined || params === null) && isObject(paramsSchema);
    this.name = definition.name;
    this.description = (definition.description || definition.name).trim();
    this._params = raw ? null : (params ?? {});
    this._fields = raw ? null : paramFields(params);
    this.paramsSchema = paramsSchema ?? inferToolParamsSchema(params);
    this._known = this._fields === null && !raw ? knownArguments(params as StandardSchema) : null;
    this.concurrency = definition.concurrency ?? Concurrency.READ_ONLY_PARALLEL;
    this.trust = definition.trust ?? Trust.TRUSTED;
    this.deferred = definition.deferred ?? false;
    this.timeoutMs = definition.timeoutMs ?? 60_000;
    this.permission = permissionOf(definition.permission, definition.approval);
    this.recovery = recoveryOf(definition.recovery);
    this.run = definition.run as ToolRun<Args, Result>;
    this._receiver = definition;
  }

  /** Whether calls can need approval, for code written before `permission`. */
  get approval(): boolean {
    if (this.permission === Permission.ASK_IF_MUTATING) {
      return this.concurrency !== Concurrency.READ_ONLY_PARALLEL;
    }
    return this.permission === Permission.ASK;
  }

  /**
   * Calls the function directly, without checking the arguments or filling in
   * defaults. Handy in tests.
   *
   * @param args - The arguments.
   * @param ctx - The context, for a function that uses one.
   * @returns What the function returns.
   */
  call(args: Args, ctx?: ToolContext): Result {
    return this.run.call(this._receiver, args, ctx as ToolContext);
  }

  /**
   * Calls the function with arguments that were already checked.
   *
   * @param ctx - The call's context.
   * @param args - Arguments returned by `validateAndCoerce`.
   * @returns The function's result.
   */
  async invoke(ctx: ToolContext, args: Args): Promise<Awaited<Result>> {
    return await this.run.call(this._receiver, args, ctx);
  }

  /**
   * Checks the model's arguments against the parameters and fills in defaults.
   *
   * @param args - The decoded JSON arguments from the model.
   * @returns Arguments ready to pass to the function.
   * @throws {ToolArgumentError} An argument is missing, unexpected or has the
   *   wrong type.
   */
  async validateAndCoerce(args: unknown): Promise<Args> {
    const given = args ?? {};
    if (!isObject(given)) {
      throw new ToolArgumentError(
        `tool '${this.name}' expects a JSON object of arguments, got ${typeName(given)}`,
      );
    }
    const known = this._fields ?? this._known;
    if (known !== null) {
      const unknown = Object.keys(given).filter((key) => !known.has(key));
      if (unknown.length > 0) {
        throw new ToolArgumentError(
          `tool '${this.name}' received unexpected argument(s): ${unknown.sort().join(", ")}`,
        );
      }
    }
    if (this._fields !== null) {
      return checkFields(
        this._fields,
        given,
        (key) => key,
        (key) => `tool '${this.name}' missing required argument '${key}'`,
      ) as Args;
    }
    if (!isStandardSchema(this._params)) {
      return given as Args;
    }
    const result = await this._params["~standard"].validate(given);
    if (result.issues !== undefined) {
      throw new ToolArgumentError(
        result.issues.map((issue) => issueMessage(this.name, issue)).join("; "),
      );
    }
    return result.value as Args;
  }
}

function refuseMisplacedSchema(definition: AnyToolDefinition): void {
  const { name, params, paramsSchema } = definition;
  const isSchemaObject =
    isStandardSchema(paramsSchema) ||
    (isObject(paramsSchema) && Object.values(paramsSchema).some(isSchema));
  if (isSchemaObject) {
    throw new TypeError(
      `tool '${name}': paramsSchema takes a plain JSON Schema; pass this schema as params`,
    );
  }
  const misnamed = ["parameters", "inputSchema", "input_schema"].find((key) => key in definition);
  if (misnamed !== undefined && (params ?? paramsSchema ?? null) === null) {
    throw new TypeError(
      `tool '${name}' has no params, but has ${misnamed}; ` +
        "pass a schema as params, or a plain JSON Schema as paramsSchema",
    );
  }
}

function knownArguments(params: StandardSchema): ReadonlySet<string> | null {
  if (params["~standard"].jsonSchema === undefined) {
    return null;
  }
  let schema: JsonSchema;
  try {
    schema = standardJsonSchema(params);
  } catch {
    return null;
  }
  const open = ["additionalProperties", "patternProperties", "anyOf", "oneOf", "allOf", "$ref"];
  const closed = open.every((key) => schema[key] === undefined || schema[key] === false);
  return closed && isObject(schema.properties) ? new Set(Object.keys(schema.properties)) : null;
}

function issueMessage(tool: string, issue: StandardIssue): string {
  const path = (issue.path ?? [])
    .map((part) => (typeof part === "object" ? part.key : part))
    .reduce<string>((name, key) => {
      if (typeof key === "number") {
        return `${name}[${key}]`;
      }
      return name === "" ? String(key) : `${name}.${String(key)}`;
    }, "");
  const what = path === "" ? `tool '${tool}' arguments` : `argument '${path}'`;
  return `${what} validation failed: ${issue.message}`;
}

/**
 * Makes a `Tool` the model can call.
 *
 * TypeScript types do not exist at run time, so a tool states its parameters as
 * a schema. The types of `run`'s arguments follow from it, in TypeScript and in
 * JavaScript editors alike. `run` may be sync or async; a sync one holds up the
 * event loop while it works, so make slow work async.
 *
 * @param definition - The tool's `name`, `description`, `params` and `run`, and
 *   the options of `ToolOptions`.
 * @returns The tool.
 * @throws {BorrilValueError} `permission` is not a known permission.
 * @throws {TypeError} The name or function is missing, or `params` is not a
 *   schema of an object.
 *
 * @example
 * ```ts
 * const getWeather = tool({
 *   name: "get_weather",
 *   description: "Gets the current weather for a city.",
 *   params: {
 *     city: s.string("City name, such as Paris."),
 *     unit: s.enum(["c", "f"], "Temperature scale.").default("c"),
 *   },
 *   run: async ({ city, unit }) => ({ city, unit, degrees: 21 }),
 * });
 *
 * const deleteNote = tool({
 *   name: "delete_note",
 *   description: "Deletes a note.",
 *   params: { title: s.string("Exact note title.") },
 *   permission: Permission.ASK,
 *   concurrency: Concurrency.EXCLUSIVE,
 *   run: ({ title }) => notes.delete(title),
 * });
 *
 * const findNote = tool({
 *   name: "find_note",
 *   description: "Finds a note by title.",
 *   params: { title: s.string("Exact note title.") },
 *   recovery: Recovery.RERUN,
 *   run: ({ title }) => notes.get(title),
 * });
 * ```
 */
export function tool<Result, P extends ToolParams = Record<never, never>>(
  definition: ToolDefinition<P, Result> & { readonly paramsSchema?: null },
): Tool<ToolArgs<P>, Result>;
/**
 * Copies a tool, changing only the given options.
 *
 * @param existing - The tool to copy. Without options it is returned as is.
 * @param options - The options to change.
 * @returns The tool.
 * @throws {BorrilValueError} `permission` is not a known permission.
 */
export function tool<Args, Result>(
  existing: Tool<Args, Result>,
  options?: ToolOptions,
): Tool<Args, Result>;
/**
 * Makes a `Tool` from a raw JSON Schema; its arguments are not checked.
 *
 * @param definition - The tool's `name`, `description`, `paramsSchema` and
 *   `run`, and the options of `ToolOptions`.
 * @returns The tool.
 * @throws {BorrilValueError} `permission` is not a known permission.
 * @throws {TypeError} `paramsSchema` is a schema that belongs in `params`.
 */
export function tool<Result>(
  definition: RawToolDefinition<Result>,
): Tool<Record<string, unknown>, Result>;
/**
 * Makes a `Tool` that checks its arguments with `params` and shows the model
 * `paramsSchema` instead.
 *
 * @param definition - The tool's `name`, `description`, `params`,
 *   `paramsSchema` and `run`, and the options of `ToolOptions`.
 * @returns The tool.
 * @throws {BorrilValueError} `permission` is not a known permission.
 * @throws {TypeError} The name or function is missing, or `params` is not a
 *   schema of an object.
 */
export function tool<Result, P extends ToolParams = Record<never, never>>(
  definition: ToolDefinition<P, Result>,
): Tool<ToolArgs<P>, Result>;
export function tool(source: ToolSource, options: ToolOptions = {}): AnyTool {
  if (!isTool(source)) {
    return new Tool<unknown, unknown>(source);
  }
  refuseUnknownOptions("tool", options, OPTION_NAMES);
  const changed = Object.fromEntries(
    Object.entries(options).filter(([, value]) => value !== undefined && value !== null),
  ) as ToolOptions;
  if (Object.keys(changed).length === 0) {
    return source;
  }
  const copy = new Tool<unknown, unknown>({
    description: source.description,
    params: source._params,
    paramsSchema: source.paramsSchema,
    concurrency: source.concurrency,
    trust: source.trust,
    deferred: source.deferred,
    timeoutMs: source.timeoutMs,
    permission: changed.approval === undefined ? source.permission : null,
    recovery: source.recovery,
    run: source.run,
    ...changed,
    name: changed.name ?? source.name,
  });
  copy._receiver = source._receiver;
  return copy;
}

/**
 * Returns a tool as it is, or makes one from a definition.
 *
 * @internal
 */
export function normalizeTool(source: ToolSource): AnyTool {
  return isTool(source) ? source : new Tool<unknown, unknown>(source);
}

function isPlain(value: unknown): boolean {
  const prototype = isObject(value) ? Object.getPrototypeOf(value) : undefined;
  return prototype === Object.prototype || prototype === null;
}

/**
 * Returns whether a call does the same on either tool.
 *
 * Instances of one class share its `run` but may each hold state of their own, private fields
 * included. A plain definition holds nothing but options, so its `run` alone decides.
 *
 * @internal
 */
export function runsSameFunction(first: AnyTool, second: AnyTool): boolean {
  if (first.run !== second.run) return false;
  if (first._receiver === second._receiver) return true;
  return isPlain(first._receiver) && isPlain(second._receiver);
}

/**
 * Returns whether a value is a `Tool`, from any copy of this package.
 *
 * @internal
 */
export function isTool(value: unknown): value is AnyTool {
  return hasBrand(value, "Tool");
}
