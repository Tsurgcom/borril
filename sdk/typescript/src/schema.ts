import { inspect } from "node:util";
import { BorrilError, BorrilValueError, isObject } from "./wire.ts";

const BRAND_VERSION = 1;

/**
 * Marks a class so that another installed copy of this package recognises its instances.
 *
 * The version covers the public members and the `_` members that other modules
 * read. Raise it when either changes in a way an older copy cannot use.
 *
 * @internal
 */
export function brand(type: { readonly prototype: object }, name: string): void {
  Object.defineProperty(type.prototype, Symbol.for(`borril.${name}`), { value: BRAND_VERSION });
}

/**
 * Returns whether a value is an instance of a branded class, from any copy of this package.
 *
 * @throws {BorrilError} The value comes from a copy whose brand version this copy does not know.
 *
 * @internal
 */
export function hasBrand(value: unknown, name: string): boolean {
  if ((typeof value !== "object" || value === null) && typeof value !== "function") {
    return false;
  }
  const version = (value as Record<symbol, unknown>)[Symbol.for(`borril.${name}`)];
  if (version !== undefined && version !== BRAND_VERSION) {
    throw new BorrilError(
      `two incompatible copies of the borril package are loaded: this ${name} was made by ` +
        `another copy (brand version ${String(version)}) than the one using it ` +
        `(brand version ${BRAND_VERSION}, ${import.meta.url}); ` +
        "install a single version, `npm ls borril` lists them",
    );
  }
  return version === BRAND_VERSION;
}

/**
 * Shows a value on one line of an error message, without what is nested in it.
 *
 * @internal
 */
export function shown(value: unknown): string {
  if (typeof value === "object" && value !== null && !Array.isArray(value)) {
    const maker: unknown = isPlainObject(value) ? null : value.constructor;
    if (typeof maker === "function") {
      return `an instance of ${maker.name}`;
    }
  }
  return inspect(value, {
    depth: 0,
    breakLength: Number.POSITIVE_INFINITY,
    compact: true,
    maxArrayLength: 5,
    maxStringLength: 80,
  });
}

/** A JSON Schema document, as plain JSON. */
export type JsonSchema = Record<string, unknown>;

/**
 * Thrown when the model calls a tool with arguments that do not match its
 * parameters. The message is sent back to the model as the tool's error.
 */
export class ToolArgumentError extends BorrilValueError {
  override name = "ToolArgumentError";

  static {
    brand(ToolArgumentError, "ToolArgumentError");
  }
}

/**
 * Returns whether an error is a `ToolArgumentError`, from any copy of this package.
 *
 * @internal
 */
export function isToolArgumentError(error: unknown): error is ToolArgumentError {
  return hasBrand(error, "ToolArgumentError");
}

/** What a Standard Schema's `validate` resolves to: the parsed value or the problems found. */
export type StandardResult<Output> =
  | { readonly value: Output; readonly issues?: undefined }
  | { readonly issues: readonly StandardIssue[] };

/** One problem a Standard Schema found. */
export interface StandardIssue {
  /** What is wrong. */
  readonly message: string;
  /** Where in the value it is wrong. */
  readonly path?: readonly (PropertyKey | { readonly key: PropertyKey })[] | undefined;
}

/**
 * Any schema that follows the Standard Schema specification, such as one made
 * with Zod 4, Valibot or ArkType, or with `s`.
 *
 * Its JSON Schema is read from `~standard.jsonSchema`. A library that lacks it
 * needs the JSON Schema stated separately, as a tool's `paramsSchema`.
 */
export interface StandardSchema<Input = unknown, Output = Input> {
  /** The interface every Standard Schema library implements. */
  readonly "~standard": {
    readonly version: 1;
    readonly vendor: string;
    readonly validate: (value: unknown) => StandardResult<Output> | Promise<StandardResult<Output>>;
    readonly types?: { readonly input: Input; readonly output: Output } | undefined;
    readonly jsonSchema?:
      | { readonly input: (options: { readonly target: "draft-2020-12" }) => JsonSchema }
      | undefined;
  };
}

/** Whether a field may be left out, and what the function then sees. */
export type Presence = "required" | "optional" | "default";

/** The fields of an object, each an `s` schema. */
export type Shape = Readonly<Record<string, Schema<unknown, Presence>>>;

type Simplify<T> = { [K in keyof T]: T[K] } & {};

type OptionalKeys<S> = {
  [K in keyof S]: S[K] extends Schema<unknown, "optional"> ? K : never;
}[keyof S];

/** The object a shape describes; optional fields become optional properties. */
export type InferShape<S> = Simplify<
  { -readonly [K in Exclude<keyof S, OptionalKeys<S>>]: Infer<S[K]> } & {
    -readonly [K in OptionalKeys<S>]?: Infer<S[K]>;
  }
>;

/**
 * The shapes that describe an `Output`, for a function that works out `Output` from the shape it
 * is given. An optional field becomes one that may be `undefined`.
 */
export type ShapeOf<Output> = {
  readonly [K in keyof Output]: Schema<unknown, Presence> & FieldOf<Output[K]>;
};

interface FieldOf<Value> {
  readonly "~standard": { readonly types?: { readonly field: Value } | undefined };
}

/**
 * The type of the values a schema produces.
 *
 * Works with `s` schemas, shapes of them, and any Standard Schema.
 *
 * @example
 * ```ts
 * const Note = s.object({ title: s.string(), tags: s.array(s.string()).optional() });
 * type Note = Infer<typeof Note>;
 * ```
 */
export type Infer<S> = S extends { readonly "~standard": { readonly types?: infer Types } }
  ? NonNullable<Types> extends { readonly output: infer Output }
    ? Output
    : unknown
  : S extends Shape
    ? InferShape<S>
    : never;

interface Rule {
  readonly kind: "value" | "unknown" | "null" | "union";
  readonly json: () => JsonSchema;
  readonly check: (name: string, value: unknown) => unknown;
  readonly variants?: readonly Schema<unknown>[];
  readonly nonNull?: Schema<unknown>;
  readonly fields?: ReadonlyMap<string, Schema<unknown, Presence>>;
}

interface Settings<P extends Presence> {
  readonly presence: P;
  readonly description?: string | null | undefined;
  readonly fallback?: unknown;
}

/**
 * Describes a value: its JSON Schema for the model, its checks at run time, and
 * its type for the compiler.
 *
 * Make one with `s`. A schema never changes: `describe`, `optional` and
 * `default` return a new one, so a schema can be reused under several
 * descriptions. It is also a Standard Schema, so other libraries accept it.
 */
export class Schema<T, P extends Presence = "required"> {
  static {
    brand(Schema, "Schema");
  }

  /** Whether a field with this schema may be left out. */
  readonly presence: P;
  /** What the model is told about the value, or `null`. */
  readonly description: string | null;
  /** @internal */
  readonly _rule: Rule;
  /** @internal */
  readonly _fallback: unknown;

  /** @internal */
  constructor(rule: Rule, settings: Settings<P>) {
    this._rule = rule;
    this.presence = settings.presence;
    this.description = settings.description || null;
    this._fallback = settings.fallback;
  }

  /**
   * Returns the same schema with a description the model reads.
   *
   * @param description - What the value means, such as `"City name, such as Paris."`.
   * @returns A new schema.
   */
  describe(description: string): Schema<T, P> {
    return new Schema<T, P>(this._rule, {
      presence: this.presence,
      description,
      fallback: this._fallback,
    });
  }

  /**
   * Returns the same schema for a field that may be left out.
   *
   * The property is then missing from the object. A `null` from the model counts
   * as left out, unless the schema itself accepts `null`.
   *
   * @returns A new schema.
   */
  optional(): Schema<T, "optional"> {
    return new Schema<T, "optional">(this._rule, {
      presence: "optional",
      description: this.description,
    });
  }

  /**
   * Returns the same schema for a field that takes a value when left out.
   *
   * The model sees the default of a tool's parameter when it is a string, a
   * boolean or a finite number.
   *
   * @param value - The value to use. An object or array is copied for each use.
   * @returns A new schema.
   */
  default(value: T): Schema<T, "default"> {
    return new Schema<T, "default">(this._rule, {
      presence: "default",
      description: this.description,
      fallback: value,
    });
  }

  /**
   * Returns the JSON Schema of the value.
   *
   * After `.optional()` or `.default()`, a nullable value of one type shows only
   * that type, so the model leaves the field out rather than send `null`.
   *
   * @returns A JSON Schema, draft 2020-12.
   */
  toJsonSchema(): JsonSchema {
    return this._json(this.presence === "required");
  }

  /** @internal */
  _json(showNull: boolean): JsonSchema {
    const { json, nonNull } = this._rule;
    const schema = showNull || nonNull === undefined ? json() : nonNull._json(false);
    return this.description === null ? schema : { ...schema, description: this.description };
  }

  /** The Standard Schema interface, for libraries that accept any schema. */
  get "~standard"(): StandardSchema<T, T>["~standard"] &
    FieldOf<P extends "optional" ? T | undefined : T>["~standard"] {
    return {
      version: 1,
      vendor: "borril",
      validate: (value) => {
        try {
          return { value: this._read(value) as T };
        } catch (error) {
          if (isToolArgumentError(error)) {
            return { issues: [{ message: error.message }] };
          }
          throw error;
        }
      },
      jsonSchema: {
        input: ({ target }) => {
          if (target !== "draft-2020-12") {
            throw new TypeError(`unsupported JSON Schema target ${inspect(target)}`);
          }
          return this.toJsonSchema();
        },
      },
    };
  }

  /** @internal */
  get _acceptsNull(): boolean {
    const { kind, variants = [] } = this._rule;
    return kind === "unknown" || kind === "null" || variants.some((v) => v._acceptsNull);
  }

  /** @internal */
  _isOmitted(value: unknown): boolean {
    return (
      value === undefined || (value === null && this.presence === "optional" && !this._acceptsNull)
    );
  }

  /** @internal */
  _default(): unknown {
    const value = this._fallback;
    return typeof value === "object" && value !== null ? structuredClone(value) : value;
  }

  /** @internal */
  _check(name: string, value: unknown): unknown {
    if (this._rule.kind === "unknown") {
      return value;
    }
    if (value === null || value === undefined) {
      if (this._acceptsNull) {
        return null;
      }
      throw new ToolArgumentError(`argument '${name}' cannot be null`);
    }
    return this._rule.check(name, value);
  }

  /** @internal */
  _read(value: unknown): unknown {
    if (this.presence !== "required" && this._isOmitted(value)) {
      return this.presence === "default" ? this._default() : undefined;
    }
    return this._check("value", value);
  }
}

/**
 * Returns whether a value is an `s` schema, from any copy of this package.
 *
 * @internal
 */
export function isSchema(value: unknown): value is Schema<unknown, Presence> {
  return hasBrand(value, "Schema");
}

function make<T>(rule: Rule, description?: string): Schema<T> {
  return new Schema<T>(rule, { presence: "required", description });
}

function scalar(type: string, article: string, accepts: (value: unknown) => boolean): Rule {
  return {
    kind: "value",
    json: () => ({ type }),
    check: (name, value) => {
      if (!accepts(value)) {
        throw new ToolArgumentError(
          `argument '${name}' must be ${article} ${type}, got ${typeName(value)}`,
        );
      }
      return value;
    },
  };
}

const STRING = scalar("string", "a", (value) => typeof value === "string");
const NUMBER = scalar("number", "a", (value) => typeof value === "number");
const ANY_INTEGER = scalar("integer", "an", (value) => Number.isInteger(value));
const INTEGER: Rule = {
  ...ANY_INTEGER,
  check: (name, value) => {
    if (Number.isInteger(value) && !Number.isSafeInteger(value)) {
      throw new ToolArgumentError(
        `argument '${name}' must be an integer from ${Number.MIN_SAFE_INTEGER} to ` +
          `${Number.MAX_SAFE_INTEGER}; a larger one cannot be read exactly`,
      );
    }
    return ANY_INTEGER.check(name, value);
  },
};
const BOOLEAN = scalar("boolean", "a", (value) => typeof value === "boolean");
const UNKNOWN: Rule = { kind: "unknown", json: () => ({}), check: (_name, value) => value };
const NULL: Rule = {
  kind: "null",
  json: () => ({ type: "null" }),
  check: (name, value) => {
    throw new ToolArgumentError(`argument '${name}' must be null, got ${typeName(value)}`);
  },
};

function literalRule(values: readonly unknown[]): Rule {
  const nested = values.find((value) => typeof value === "object" && value !== null);
  if (nested !== undefined) {
    throw new TypeError(
      `an allowed value must be a string, number or boolean, got ${shown(nested)}`,
    );
  }
  return {
    kind: "value",
    json: () => enumJson(values),
    check: (name, value) => {
      if (!values.includes(value)) {
        throw new ToolArgumentError(
          `argument '${name}' must be one of ${repr(values)}, got ${repr(value)}`,
        );
      }
      return value;
    },
  };
}

function enumRule(members: Readonly<Record<string, string | number>>): Rule {
  const values = Object.entries(members)
    .filter(([key, value]) => !(String(Number(key)) === key && members[value] === Number(key)))
    .map(([, value]) => value);
  return {
    kind: "value",
    json: () => enumJson(values),
    check: (name, value) => {
      if (!values.includes(value as string | number)) {
        throw new ToolArgumentError(`argument '${name}' invalid enum value ${repr(value)}`);
      }
      return value;
    },
  };
}

function enumJson(values: readonly unknown[]): JsonSchema {
  const schema: JsonSchema = { enum: [...values] };
  if (values.length > 0) {
    if (values.every((value) => typeof value === "boolean")) {
      schema.type = "boolean";
    } else if (values.every((value) => Number.isInteger(value))) {
      schema.type = "integer";
    } else if (values.every((value) => typeof value === "number")) {
      schema.type = "number";
    } else if (values.every((value) => typeof value === "string")) {
      schema.type = "string";
    }
  }
  return schema;
}

function arrayRule(item: Schema<unknown>): Rule {
  requireSchema(item, "an array's item");
  return {
    kind: "value",
    json: () => {
      const items = item.toJsonSchema();
      return isEmpty(items) ? { type: "array" } : { type: "array", items };
    },
    check: (name, value) =>
      requireList(name, value).map((entry, index) => item._check(`${name}[${index}]`, entry)),
  };
}

function tupleRule(schemas: readonly Schema<unknown>[]): Rule {
  requireSchemas(schemas, "s.tuple");
  const items = [...schemas];
  items.forEach((item, index) => {
    requireSchema(item, `item ${index} of a tuple`);
  });
  return {
    kind: "value",
    json: () => ({
      type: "array",
      prefixItems: items.map((item) => item.toJsonSchema()),
      minItems: items.length,
      maxItems: items.length,
    }),
    check: (name, value) => {
      const list = requireList(name, value);
      if (list.length !== items.length) {
        throw new ToolArgumentError(
          `argument '${name}' must have exactly ${items.length} items, got ${list.length}`,
        );
      }
      return items.map((item, index) => item._check(`${name}[${index}]`, list[index]));
    },
  };
}

function recordRule(entry: Schema<unknown>): Rule {
  requireSchema(entry, "a record's value");
  return {
    kind: "value",
    json: () => {
      const additionalProperties = entry.toJsonSchema();
      return isEmpty(additionalProperties)
        ? { type: "object" }
        : { type: "object", additionalProperties };
    },
    check: (name, value) =>
      Object.fromEntries(
        Object.entries(requireObject(name, value)).map(([key, item]) => [
          key,
          entry._check(`${name}.${key}`, item),
        ]),
      ),
  };
}

function objectRule(shape: Shape): Rule {
  const fields = shapeFields(shape);
  return {
    kind: "value",
    fields,
    json: () => objectJson(fields, (field) => field.toJsonSchema()),
    check: (name, value) => {
      const object = requireObject(name, value);
      const unexpected = Object.keys(object).find((key) => !fields.has(key));
      if (unexpected !== undefined) {
        throw new ToolArgumentError(`argument '${name}' has unexpected field '${unexpected}'`);
      }
      return checkFields(
        fields,
        object,
        (key) => `${name}.${key}`,
        (key) => `argument '${name}' missing required field '${key}'`,
      );
    },
  };
}

function nullableJson(schema: Schema<unknown>): JsonSchema {
  const json = schema.toJsonSchema();
  if (schema._acceptsNull) {
    return json;
  }
  const { description, ...value } = json;
  const nullable = { anyOf: [value, { type: "null" }] };
  return description === undefined ? nullable : { ...nullable, description };
}

function unionOf<T>(schemas: readonly Schema<unknown>[], description?: string): Schema<T> {
  requireSchemas(schemas, "s.union");
  const variants: Schema<unknown>[] = [];
  for (const [index, schema] of schemas.entries()) {
    requireSchema(schema, `variant ${index} of a union`);
    const nested = schema.description === null ? schema._rule.variants : undefined;
    for (const variant of nested ?? [schema]) {
      if (variant._rule.kind !== "null" || !variants.some((v) => v._rule.kind === "null")) {
        variants.push(variant);
      }
    }
  }
  const present = variants.filter((variant) => variant._rule.kind !== "null");
  const only = present.length === 1 ? present[0] : undefined;
  if (only !== undefined && variants.length === 1) {
    return make<T>(only._rule, description ?? only.description ?? undefined);
  }
  return make<T>(
    {
      kind: "union",
      variants,
      ...(only !== undefined && { nonNull: only }),
      json: () => {
        if (only !== undefined) {
          return nullableJson(only);
        }
        const anyOf = variants.map((v) => v.toJsonSchema());
        return anyOf.length === 0 || anyOf.some(isEmpty) ? {} : { anyOf };
      },
      check: (name, value) => {
        if (only !== undefined) {
          return only._check(name, value);
        }
        const errors: string[] = [];
        for (const variant of variants) {
          try {
            return variant._check(name, value);
          } catch (error) {
            if (!isToolArgumentError(error)) {
              throw error;
            }
            errors.push(error.message);
          }
        }
        throw new ToolArgumentError(
          `argument '${name}' did not match any allowed type: ${errors.join("; ")}`,
        );
      },
    },
    description,
  );
}

function enumOf<const V extends readonly (string | number | boolean)[]>(
  values: V,
  description?: string,
): Schema<V[number]>;
function enumOf<const E extends Readonly<Record<string, string | number>>>(
  members: E,
  description?: string,
): Schema<E[keyof E]>;
function enumOf(
  values: readonly (string | number | boolean)[] | Readonly<Record<string, string | number>>,
  description?: string,
): Schema<unknown> {
  if (!isObject(values) && !isList(values)) {
    throw new TypeError(
      `s.enum takes an array of values or an object of constants, got ${shown(values)}`,
    );
  }
  return make(isList(values) ? literalRule([...values]) : enumRule({ ...values }), description);
}

/**
 * Builds schemas for tool parameters and structured output.
 *
 * Every function takes an optional description the model reads. Chain
 * `.optional()` or `.default(value)` on a field that may be left out.
 *
 * @example
 * ```ts
 * const params = {
 *   city: s.string("City name, such as Paris."),
 *   unit: s.enum(["c", "f"]).default("c"),
 *   days: s.integer("Days to forecast.").optional(),
 * };
 * ```
 */
export const s = {
  /**
   * Accepts text.
   *
   * @param description - What the model is told about the value.
   */
  string: (description?: string): Schema<string> => make(STRING, description),
  /**
   * Accepts any number, whole or not.
   *
   * @param description - What the model is told about the value.
   */
  number: (description?: string): Schema<number> => make(NUMBER, description),
  /**
   * Accepts a whole number that a JavaScript number holds exactly, so up to 2^53 - 1 either side of
   * zero. Use `string` for larger IDs.
   *
   * @param description - What the model is told about the value.
   */
  integer: (description?: string): Schema<number> => make(INTEGER, description),
  /**
   * Accepts `true` or `false`.
   *
   * @param description - What the model is told about the value.
   */
  boolean: (description?: string): Schema<boolean> => make(BOOLEAN, description),
  /**
   * Accepts one of a fixed set of values, given as a list or as an object of
   * constants whose values are allowed.
   *
   * @param values - The allowed values, such as `["c", "f"]`.
   * @param members - An object of constants, such as a TypeScript enum.
   * @param description - What the model is told about the value.
   */
  enum: enumOf,
  /**
   * Accepts exactly the given value or values.
   *
   * @param values - The allowed values.
   */
  literal: <const V extends readonly (string | number | boolean)[]>(
    ...values: V
  ): Schema<V[number]> => make(literalRule(values)),
  /**
   * Accepts a list whose items all match one schema.
   *
   * @param item - The schema of each item.
   * @param description - What the model is told about the value.
   */
  array: <T>(item: Schema<T>, description?: string): Schema<T[]> =>
    make(arrayRule(item), description),
  /**
   * Accepts an object with exactly these fields; other fields are refused.
   *
   * @param shape - The schema of each field.
   * @param description - What the model is told about the value.
   */
  object: <S extends Shape>(shape: S, description?: string): Schema<InferShape<S>> =>
    make(objectRule(shape), description),
  /**
   * Accepts an object with any keys whose values all match one schema.
   *
   * @param value - The schema of each value.
   * @param description - What the model is told about the value.
   */
  record: <T>(value: Schema<T>, description?: string): Schema<Record<string, T>> =>
    make(recordRule(value), description),
  /**
   * Accepts a list of fixed length whose items each match their own schema.
   *
   * @param items - The schema of each position.
   * @param description - What the model is told about the value.
   */
  tuple: <const V extends readonly Schema<unknown>[]>(
    items: V,
    description?: string,
  ): Schema<{ -readonly [K in keyof V]: Infer<V[K]> }> => make(tupleRule(items), description),
  /**
   * Accepts a value that matches at least one of the schemas; the first match wins.
   *
   * @param variants - The schemas to try in order.
   * @param description - What the model is told about the value.
   */
  union: <const V extends readonly Schema<unknown>[]>(
    variants: V,
    description?: string,
  ): Schema<Infer<V[number]>> => unionOf(variants, description),
  /**
   * Accepts `null` as well as what the schema accepts.
   *
   * @param schema - The schema of a value that is not `null`.
   * @param description - What the model is told about the value.
   */
  nullable: <T>(schema: Schema<T>, description?: string): Schema<T | null> =>
    unionOf([schema, make(NULL)], description),
  /**
   * Accepts any JSON value without checking it.
   *
   * @param description - What the model is told about the value.
   */
  unknown: (description?: string): Schema<unknown> => make(UNKNOWN, description),
};

/**
 * What a tool accepts as `params`: a shape of `s` schemas, an `s.object(...)`,
 * or any Standard Schema of an object, such as `z.object(...)`.
 */
export type ToolParams = Shape | StandardSchema<unknown, unknown>;

/**
 * Builds the JSON Schema of a tool's parameters.
 *
 * Each field of a shape becomes a property with its description. Fields without
 * `.optional()` or `.default()` are required. `s.nullable` shows `null` as a
 * choice only where a value is required: a field that may be left out shows the
 * other type alone.
 *
 * @param params - Anything a tool accepts as `params`; leave it out for none.
 * @returns A JSON Schema object describing the tool's arguments.
 * @throws {TypeError} `params` is not a schema of an object, or its library does
 *   not provide a JSON Schema.
 */
export function inferToolParamsSchema(params?: ToolParams | null): JsonSchema {
  const fields = paramFields(params);
  if (fields !== null) {
    return objectJson(fields, (field) => {
      const value = field._fallback;
      const shown =
        typeof value === "string" || typeof value === "boolean" || Number.isFinite(value);
      return shown ? { ...field.toJsonSchema(), default: value } : field.toJsonSchema();
    });
  }
  const schema = standardJsonSchema(params as StandardSchema);
  if (schema.type !== "object") {
    throw new TypeError("a tool's params must describe an object");
  }
  return schema;
}

/**
 * Returns the JSON Schema a value stands for.
 *
 * @param value - A JSON Schema as a plain object, an `s` schema, a shape of `s`
 *   schemas, or a Standard Schema.
 * @returns The JSON Schema, or `null` when the value is none of them.
 * @throws {TypeError} A Standard Schema's library does not provide a JSON Schema.
 */
export function jsonSchemaOf(value: unknown): JsonSchema | null {
  if (isSchema(value)) {
    return value.toJsonSchema();
  }
  if (isStandardSchema(value)) {
    return standardJsonSchema(value);
  }
  if (!isPlainObject(value)) {
    return null;
  }
  const isShape = Object.values(value).some(isSchema);
  return isShape ? s.object(value as Shape).toJsonSchema() : value;
}

/**
 * Returns the JSON Schema a Standard Schema provides for its input.
 *
 * @internal
 */
export function standardJsonSchema(schema: StandardSchema): JsonSchema {
  const { vendor, jsonSchema } = schema["~standard"];
  if (jsonSchema === undefined) {
    throw new TypeError(
      `${vendor} schemas do not provide a JSON Schema; ` +
        "pass one yourself, as a tool's paramsSchema or as a plain JSON Schema object",
    );
  }
  const { $schema, ...rest } = jsonSchema.input({ target: "draft-2020-12" });
  return rest;
}

/** @internal */
export function isStandardSchema(value: unknown): value is StandardSchema {
  if ((typeof value !== "object" || value === null) && typeof value !== "function") {
    return false;
  }
  const standard = (value as { "~standard"?: unknown })["~standard"];
  return isObject(standard) && typeof standard.validate === "function";
}

/**
 * Returns the fields of a shape or `s.object`, or `null` for another Standard Schema.
 *
 * @internal
 */
export function paramFields(
  params: ToolParams | null | undefined,
): ReadonlyMap<string, Schema<unknown, Presence>> | null {
  if (params === undefined || params === null) {
    return new Map();
  }
  if (isSchema(params)) {
    const { fields } = params._rule;
    if (fields === undefined) {
      throw new TypeError("a tool's params must describe an object; use s.object(...)");
    }
    return fields;
  }
  if (isStandardSchema(params)) {
    return null;
  }
  if ((params as JsonSchema).type === "object") {
    throw new TypeError(
      "params takes an object of s schemas or a schema library's object; " +
        "pass a plain JSON Schema as paramsSchema",
    );
  }
  return shapeFields(params);
}

/** @internal */
export function checkFields(
  fields: ReadonlyMap<string, Schema<unknown, Presence>>,
  value: Record<string, unknown>,
  nameOf: (key: string) => string,
  missing: (key: string) => string,
): Record<string, unknown> {
  const out: [string, unknown][] = [];
  for (const [key, field] of fields) {
    const item = Object.hasOwn(value, key) ? value[key] : undefined;
    if (!field._isOmitted(item)) {
      out.push([key, field._check(nameOf(key), item)]);
    } else if (field.presence === "default") {
      out.push([key, field._default()]);
    } else if (field.presence === "required") {
      throw new ToolArgumentError(missing(key));
    }
  }
  return Object.fromEntries(out);
}

/**
 * Names a JSON value's type the way the Python SDK's error messages do.
 *
 * @internal
 */
export function typeName(value: unknown): string {
  if (value === null || value === undefined) {
    return "NoneType";
  }
  switch (typeof value) {
    case "string":
      return "str";
    case "boolean":
      return "bool";
    case "number":
      return Number.isInteger(value) ? "int" : "float";
    case "object":
      return Array.isArray(value) ? "list" : "dict";
    default:
      return typeof value;
  }
}

/**
 * Prints a JSON value the way the Python SDK's error messages do.
 *
 * @internal
 */
export function repr(value: unknown): string {
  if (value === null || value === undefined) {
    return "None";
  }
  if (typeof value === "string") {
    return reprString(value);
  }
  if (typeof value === "boolean") {
    return value ? "True" : "False";
  }
  if (Array.isArray(value)) {
    return `[${value.map(repr).join(", ")}]`;
  }
  if (typeof value === "object") {
    const entries = Object.entries(value).map(([key, item]) => `${repr(key)}: ${repr(item)}`);
    return `{${entries.join(", ")}}`;
  }
  return String(value);
}

function reprString(value: string): string {
  const quote = value.includes("'") && !value.includes('"') ? '"' : "'";
  const short: Record<string, string> = { "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t" };
  const body = value.replace(/[\\\p{C}\p{Z}]/gu, (char) => {
    if (char === " ") {
      return char;
    }
    const code = char.codePointAt(0) ?? 0;
    const hex = code.toString(16);
    const long =
      code < 0x100
        ? `\\x${hex.padStart(2, "0")}`
        : code < 0x10000
          ? `\\u${hex.padStart(4, "0")}`
          : `\\U${hex.padStart(8, "0")}`;
    return short[char] ?? long;
  });
  return quote + (quote === "'" ? body.replaceAll("'", "\\'") : body) + quote;
}

function objectJson(
  fields: ReadonlyMap<string, Schema<unknown, Presence>>,
  property: (field: Schema<unknown, Presence>) => JsonSchema,
): JsonSchema {
  const entries = [...fields];
  const schema: JsonSchema = {
    type: "object",
    properties: Object.fromEntries(entries.map(([key, field]) => [key, property(field)])),
  };
  const required = entries.filter(([, field]) => field.presence === "required");
  if (required.length > 0) {
    schema.required = required.map(([key]) => key);
  }
  return schema;
}

function shapeFields(shape: unknown): ReadonlyMap<string, Schema<unknown, Presence>> {
  if (!isPlainObject(shape)) {
    throw new TypeError(`expected an object of s schemas, got ${shown(shape)}`);
  }
  const fields = new Map<string, Schema<unknown, Presence>>();
  for (const [key, field] of Object.entries(shape)) {
    if (!isSchema(field)) {
      throw new TypeError(
        `field '${key}' is not an s schema such as s.string(), got ${shown(field)}; ` +
          "with another schema library, pass one schema of the whole object",
      );
    }
    fields.set(key, field);
  }
  return fields;
}

function requireSchema(schema: unknown, what: string): void {
  if (!isSchema(schema)) {
    throw new TypeError(`${what} must be an s schema, got ${shown(schema)}`);
  }
}

function requireSchemas(schemas: unknown, name: string): void {
  if (!Array.isArray(schemas)) {
    throw new TypeError(`${name} takes an array of schemas, got ${shown(schemas)}`);
  }
}

function requireList(name: string, value: unknown): unknown[] {
  if (!Array.isArray(value)) {
    throw new ToolArgumentError(`argument '${name}' must be a list, got ${typeName(value)}`);
  }
  return value;
}

function requireObject(name: string, value: unknown): Record<string, unknown> {
  if (!isObject(value)) {
    throw new ToolArgumentError(`argument '${name}' must be an object, got ${typeName(value)}`);
  }
  return value;
}

/**
 * Returns whether a value is an object made by a literal or a module's namespace.
 *
 * @internal
 */
export function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (!isObject(value)) {
    return false;
  }
  const prototype: unknown = Object.getPrototypeOf(value);
  return prototype === null || Object.getPrototypeOf(prototype) === null;
}

function isList<T>(value: readonly T[] | object): value is readonly T[] {
  return Array.isArray(value);
}

function isEmpty(schema: JsonSchema): boolean {
  return Object.keys(schema).length === 0;
}
