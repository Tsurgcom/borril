import type { CallableSurface, ExportSurface, Literal } from "./typescript-surface.ts";

/** A parameter of a Python callable, or a field of a dataclass or `TypedDict`. */
export interface PythonParameter {
  name: string;
  annotation: string;
  required: boolean;
  /** Whether it can only be given by name. */
  keyword: boolean;
}

/** A Python function or method. */
export interface PythonFunction {
  parameters: PythonParameter[];
  static: boolean;
  async: boolean;
  generator: boolean;
}

/** A public Python class. */
export interface PythonClass {
  kind: "class" | "enum" | "record";
  module: string;
  bases: string[];
  constructor: PythonParameter[] | null;
  fields: PythonParameter[];
  attributes: string[];
  members: Record<string, Literal | null>;
  methods: Record<string, PythonFunction>;
}

/** A public name of the Python package, as `python_surface.py` prints it. */
export type PythonExport =
  | PythonClass
  | ({ kind: "function"; module: string } & PythonFunction)
  | { kind: "constant" | "alias"; module: string; value: Literal | null };

/** The intentional differences from Python, by the path of the Python item. */
export interface Exceptions {
  /** Items that have another name in TypeScript. */
  renamed: Record<string, { to: string; reason: string }>;
  /** Items that TypeScript does not have. */
  omitted: Record<string, { reason: string }>;
}

/** One place where the TypeScript SDK falls short of the Python SDK. */
export interface Problem {
  /** The Python module that owns the item, or `"exceptions"` for a stale exception. */
  module: string;
  /** The item, such as `Session.fork(new_key)`. */
  path: string;
  /** What is wrong with it. */
  problem: string;
}

/**
 * Turns a Python name into the name its TypeScript counterpart must have.
 *
 * @param name - The Python name.
 * @returns The camelCase name; constants and class names are unchanged.
 */
export function typescriptName(name: string): string {
  if (/^[A-Z]/.test(name)) return name;
  return name
    .replace(/_+$/, "")
    .replace(/_+([a-z0-9])/g, (_, letter: string) => letter.toUpperCase());
}

const SPAN = /(?:timeout|interval|resets_in)$/i;

function candidates(name: string, annotation = ""): string[] {
  if (name === "fn") return ["run"];
  const plain = typescriptName(name);
  if (!SPAN.test(name)) return [plain];
  return annotation.includes("float") ? [`${plain}Ms`] : [`${plain}Ms`, plain];
}

class Comparison {
  readonly problems: Problem[] = [];
  readonly exceptions: Exceptions;
  readonly used = new Set<string>();
  module = "";

  constructor(exceptions: Exceptions) {
    this.exceptions = exceptions;
  }

  report(path: string, problem: string): void {
    this.problems.push({ module: this.module, path, problem });
  }

  stale(path: string, problem: string): void {
    this.problems.push({ module: "exceptions", path, problem });
  }

  find(path: string, names: string[], has: (name: string) => boolean): string | undefined {
    const natural = names.find(has);
    const renamed = this.exceptions.renamed[path];
    const omitted = this.exceptions.omitted[path];
    if (renamed !== undefined) {
      this.used.add(path);
      if (names.includes(renamed.to)) {
        this.stale(path, `is listed as renamed to ${renamed.to}, the name it has by rule`);
      } else if (has(renamed.to)) {
        return renamed.to;
      } else if (natural === undefined) {
        this.report(path, `is missing; expected ${renamed.to}, its listed new name`);
      } else {
        this.stale(path, `is listed as renamed to ${renamed.to}, but ${natural} exists`);
      }
      return natural;
    }
    if (omitted !== undefined) {
      this.used.add(path);
      if (natural !== undefined) {
        this.stale(path, `is listed as omitted, but ${natural} exists`);
      }
      return natural;
    }
    if (natural === undefined) this.report(path, `is missing; expected ${names.join(" or ")}`);
    return natural;
  }

  parameters(owner: string, python: PythonParameter[], callable: CallableSurface): void {
    const known = new Set(python.flatMap(({ name, annotation }) => candidates(name, annotation)));
    const options = new Set(
      callable.parameters
        .filter((name) => !known.has(name))
        .flatMap((name) => callable.options[name] ?? []),
    );
    python.forEach((parameter, index) => {
      const path = `${owner}(${parameter.name})`;
      const names = candidates(parameter.name, parameter.annotation);
      const has = (name: string) => callable.parameters.includes(name) || options.has(name);
      const inPlace = callable.parameters[index];
      const renamedInPlace =
        !parameter.keyword &&
        inPlace !== undefined &&
        !known.has(inPlace) &&
        (callable.options[inPlace] ?? []).every((name) => !known.has(name));
      if (renamedInPlace && !names.some(has) && !this.listed(path)) return;
      this.find(path, names, has);
    });
  }

  listed(path: string): boolean {
    return path in this.exceptions.renamed || path in this.exceptions.omitted;
  }

  function(owner: string, python: PythonFunction, callable: CallableSurface): void {
    this.parameters(owner, python.parameters, callable);
    const returns = callable.returns;
    if (python.generator && !/AsyncGenerator|AsyncIterable/.test(returns)) {
      this.report(owner, `is an async generator in Python but returns ${returns}`);
    }
    if (python.async && !/Promise|AsyncGenerator/.test(returns)) {
      this.report(owner, `is async in Python but returns ${returns}`);
    }
  }

  class(name: string, python: PythonClass, typescript: ExportSurface): void {
    for (const base of python.bases) {
      if (!typescript.bases.includes(base)) this.report(name, `does not extend ${base}`);
    }
    for (const [member, value] of Object.entries(python.members)) {
      const path = `${name}.${member}`;
      const found = this.find(path, [member], (key) => key in typescript.staticProperties);
      const actual = found === undefined ? undefined : typescript.staticProperties[found]?.value;
      if (found !== undefined && value !== null && actual !== value) {
        this.report(path, `is ${JSON.stringify(value)} in Python but ${JSON.stringify(actual)}`);
      }
    }
    const hasProperty = (key: string) => key in typescript.properties;
    for (const field of python.fields) {
      this.find(`${name}.${field.name}`, candidates(field.name, field.annotation), hasProperty);
    }
    for (const attribute of python.attributes) {
      this.find(`${name}.${attribute}`, candidates(attribute), hasProperty);
    }
    for (const [method, signature] of Object.entries(python.methods)) {
      const path = `${name}.${method}`;
      const where = signature.static ? typescript.staticMethods : typescript.methods;
      const found = this.find(path, [typescriptName(method)], (key) => key in where);
      const callable = found === undefined ? undefined : where[found];
      if (callable !== undefined) this.function(path, signature, callable);
    }
    if (python.kind === "class" && python.constructor !== null) {
      const construct = typescript.construct;
      const found = this.find(`${name}()`, ["a constructor"], () => construct !== undefined);
      if (found !== undefined && construct !== undefined) {
        this.parameters(name, python.constructor, construct);
      }
    }
  }

  constant(name: string, python: Literal | null, typescript: ExportSurface): void {
    if (python !== null && typescript.value !== undefined && typescript.value !== python) {
      this.report(
        name,
        `is ${JSON.stringify(python)} in Python but ${JSON.stringify(typescript.value)}`,
      );
    }
  }
}

/**
 * Finds everything the Python SDK offers that the TypeScript SDK does not.
 *
 * Names follow `typescriptName`, with two rules more: a duration in seconds gains `Ms`, and the
 * function `fn` that a Python decorator takes is the `run` property of a definition object. A
 * positional parameter may have any name, since callers never write it.
 *
 * @param python - The Python surface, from `python_surface.py`.
 * @param typescript - The TypeScript surface, from `typescriptSurface`.
 * @param exceptions - The intentional differences. One that no longer applies is a problem too.
 * @returns The problems, in the order of the Python names.
 */
export function compareSurfaces(
  python: Record<string, PythonExport>,
  typescript: Record<string, ExportSurface>,
  exceptions: Exceptions,
): Problem[] {
  const comparison = new Comparison(exceptions);
  for (const [name, item] of Object.entries(python)) {
    comparison.module = item.module;
    const found = comparison.find(name, candidates(name), (key) => key in typescript);
    const target = found === undefined ? undefined : typescript[found];
    if (found === undefined || target === undefined) continue;
    if (item.kind === "function") {
      if (target.call === undefined) comparison.report(name, "is not a function");
      else comparison.function(name, item, target.call);
    } else if ("members" in item) {
      comparison.class(name, item, target);
    } else if (item.kind === "constant") {
      comparison.constant(name, item.value, target);
    }
  }
  for (const path of [...Object.keys(exceptions.renamed), ...Object.keys(exceptions.omitted)]) {
    if (!comparison.used.has(path)) {
      comparison.stale(path, "is listed as an exception, but the check never reached it");
    }
  }
  return comparison.problems;
}

/**
 * Finds the public items of the TypeScript SDK that have no doc comment.
 *
 * Members of a constant object need none: its own comment describes them.
 *
 * @param typescript - The TypeScript surface, from `typescriptSurface`.
 * @returns The path of each undocumented item, such as `Session.fork`.
 */
export function undocumented(typescript: Record<string, ExportSurface>): string[] {
  const out: string[] = [];
  for (const [name, item] of Object.entries(typescript)) {
    if (!item.documented) out.push(name);
    for (const [key, property] of Object.entries(item.properties)) {
      const errorName = key === "name" && item.bases.includes("Error");
      if (!property.documented && !errorName) out.push(`${name}.${key}`);
    }
    const callables = { ...item.staticMethods, ...item.methods };
    for (const [key, method] of Object.entries(callables)) {
      if (!method.documented) out.push(`${name}.${key}`);
      out.push(...method.undocumentedOptions.map((option) => `${name}.${key}(${option})`));
    }
    out.push(...(item.call?.undocumentedOptions ?? []).map((option) => `${name}(${option})`));
    for (const option of item.construct?.undocumentedOptions ?? []) {
      const field = option.slice(option.indexOf(".") + 1);
      if (!item.properties[field]?.documented) out.push(`${name}(${option})`);
    }
  }
  return out;
}
