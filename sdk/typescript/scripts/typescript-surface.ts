import { resolve } from "node:path";
import {
  API,
  type Checker,
  ModuleKind,
  ModuleResolutionKind,
  ScriptTarget,
  type Signature,
  SymbolFlags,
  type Symbol as TsSymbol,
  type Type,
  TypeFlags,
} from "typescript/sync";

/** A value that a constant or an enum member is declared to hold. */
export type Literal = string | number | boolean;

/** One way to call a function, method or constructor. */
export interface CallableSurface {
  /** Names of the parameters, in order. */
  parameters: string[];
  /** Names of the properties each parameter accepts, by parameter name. */
  options: Record<string, string[]>;
  /** The return type as the compiler prints it. */
  returns: string;
  /** Whether it has a doc comment. */
  documented: boolean;
  /** Properties of its options that have no doc comment, as `parameter.property`. */
  undocumentedOptions: string[];
}

/** A property of a class, interface or constant object. */
export interface PropertySurface {
  /** The type as the compiler prints it. */
  type: string;
  /** Its value, when the type is a literal. */
  value?: Literal;
  /** Whether it has a doc comment. */
  documented: boolean;
}

/** What one export of the package offers. */
export interface ExportSurface {
  /** Whether it has a doc comment. */
  documented: boolean;
  /** Its value, when it is a literal constant. */
  value?: Literal;
  /** The constructor of a class, unless it is marked `@internal`. */
  construct?: CallableSurface;
  /** The signature of a function. */
  call?: CallableSurface;
  /** Names of the exported classes it extends. */
  bases: string[];
  /** Instance properties, with those inherited. */
  properties: Record<string, PropertySurface>;
  /** Instance methods, with those inherited. */
  methods: Record<string, CallableSurface>;
  /** Static properties, or the members of a constant object. */
  staticProperties: Record<string, PropertySurface>;
  /** Static methods. */
  staticMethods: Record<string, CallableSurface>;
}

const PRIMITIVE =
  TypeFlags.StringLike |
  TypeFlags.NumberLike |
  TypeFlags.BooleanLike |
  TypeFlags.BigIntLike |
  TypeFlags.ESSymbolLike |
  TypeFlags.Null |
  TypeFlags.Undefined |
  TypeFlags.Void |
  TypeFlags.Any |
  TypeFlags.Unknown |
  TypeFlags.Never;

class Reader {
  readonly checker: Checker;

  constructor(checker: Checker) {
    this.checker = checker;
  }

  foreign(symbol: TsSymbol): boolean {
    return symbol.declarations.every(
      ({ path }) => path.includes("/node_modules/") || path.startsWith("bundled:"),
    );
  }

  documented(symbol: TsSymbol): boolean {
    return (
      this.foreign(symbol) || this.checker.getDocumentationCommentOfSymbol(symbol).trim() !== ""
    );
  }

  internal(symbol: TsSymbol): boolean {
    return this.checker.getJsDocTagsOfSymbol(symbol).some((tag) => tag.name === "internal");
  }

  hidden(symbol: TsSymbol): boolean {
    return symbol.name.startsWith("_") || symbol.name.startsWith("#") || this.internal(symbol);
  }

  describedParameters(symbol: TsSymbol): Set<string> {
    const found = new Set<string>();
    for (const { name, text = "" } of this.checker.getJsDocTagsOfSymbol(symbol)) {
      if (name !== "param") continue;
      const [parameter = ""] = text.split(/\s/, 1);
      found.add(parameter);
      for (const [, option] of text.matchAll(/`(\w+)`/g)) found.add(`${parameter}.${option}`);
    }
    return found;
  }

  literal(type: Type): Literal | undefined {
    const text = this.checker.typeToString(type);
    if (/^(?:"|-?\d|true$|false$)/.test(text)) {
      try {
        const value: unknown = JSON.parse(text);
        if (["string", "number", "boolean"].includes(typeof value)) return value as Literal;
      } catch {
        return undefined;
      }
    }
    return undefined;
  }

  objectMembers(type: Type): TsSymbol[] {
    if (type.isUnionType()) {
      const seen = new Map<string, TsSymbol>();
      for (const part of type.getTypes()) {
        for (const member of this.objectMembers(part)) seen.set(member.name, member);
      }
      return [...seen.values()];
    }
    if (type.flags & PRIMITIVE || this.checker.isArrayLikeType(type)) return [];
    if (type.getCallSignatures().length > 0) return [];
    return [...this.checker.getPropertiesOfType(type)];
  }

  callable(signatures: readonly Signature[], symbol: TsSymbol): CallableSurface {
    const parameters: string[] = [];
    const options: Record<string, string[]> = {};
    const undocumented = new Set<string>();
    const returns: string[] = [];
    const described = this.describedParameters(symbol);
    for (const signature of signatures) {
      returns.push(this.checker.typeToString(signature.getReturnType()));
      for (const parameter of signature.getParameters()) {
        if (!parameters.includes(parameter.name)) parameters.push(parameter.name);
        const known = new Set(options[parameter.name]);
        for (const member of this.objectMembers(this.checker.getTypeOfSymbol(parameter))) {
          if (this.hidden(member)) continue;
          known.add(member.name);
          const path = `${parameter.name}.${member.name}`;
          if (!described.has(path) && !this.documented(member)) undocumented.add(path);
        }
        options[parameter.name] = [...known];
      }
    }
    return {
      parameters,
      options,
      returns: returns.join(" | "),
      documented: this.documented(symbol),
      undocumentedOptions: [...undocumented],
    };
  }

  members(
    symbols: readonly TsSymbol[],
    properties: Record<string, PropertySurface>,
    methods: Record<string, CallableSurface>,
  ): void {
    for (const symbol of symbols) {
      if (this.hidden(symbol) || symbol.name === "prototype") continue;
      const type = this.checker.getTypeOfSymbol(symbol);
      const calls = type.getCallSignatures();
      if (symbol.flags & SymbolFlags.Method) {
        methods[symbol.name] = this.callable(calls, symbol);
        continue;
      }
      const value = this.literal(type);
      properties[symbol.name] = {
        type: this.checker.typeToString(type),
        ...(value === undefined ? {} : { value }),
        documented: this.documented(symbol),
      };
      if (calls.length > 0) methods[symbol.name] = this.callable(calls, symbol);
    }
  }

  bases(type: Type): string[] {
    const found: string[] = [];
    for (const base of type.isClassOrInterface() ? this.checker.getBaseTypes(type) : []) {
      const name = base.getSymbol()?.name;
      if (name !== undefined) found.push(name);
      found.push(...this.bases(base));
    }
    return found;
  }

  describe(exported: TsSymbol): ExportSurface {
    const symbol =
      exported.flags & SymbolFlags.Alias ? this.checker.getAliasedSymbol(exported) : exported;
    const out: ExportSurface = {
      documented: this.documented(symbol),
      bases: [],
      properties: {},
      methods: {},
      staticProperties: {},
      staticMethods: {},
    };
    if (symbol.flags & SymbolFlags.Value) {
      const type = this.checker.getTypeOfSymbol(symbol);
      const construct = type.getConstructSignatures();
      const call = type.getCallSignatures();
      const value = this.literal(type);
      if (value !== undefined) out.value = value;
      const declared = [...symbol.getMembers().values()].find(
        (member) => member.flags & SymbolFlags.Constructor,
      );
      if (construct.length > 0 && !(declared && this.internal(declared))) {
        out.construct = this.callable(construct, declared ?? symbol);
      }
      if (call.length > 0) out.call = this.callable(call, symbol);
      if (!(type.flags & PRIMITIVE) && !this.checker.isArrayLikeType(type)) {
        this.members(
          this.checker.getPropertiesOfType(type).filter((member) => !this.foreign(member)),
          out.staticProperties,
          out.staticMethods,
        );
      }
    }
    if (symbol.flags & SymbolFlags.Type) {
      const type = this.checker.getDeclaredTypeOfSymbol(symbol);
      out.bases = this.bases(type);
      if (!type.isUnionType() && !(type.flags & PRIMITIVE)) {
        this.members(this.checker.getPropertiesOfType(type), out.properties, out.methods);
      }
    }
    return out;
  }
}

/**
 * Reads what a TypeScript module exports, with the compiler's own type checker.
 *
 * Members marked `@internal` or named with a leading underscore are left out. An option counts
 * as documented by its own comment, by an `@param options.name` line, or by its name in
 * backticks in the `@param options` line.
 *
 * @param entry - The module's path, such as `src/index.ts`.
 * @param base - The directory the compiler runs in; its `node_modules/@types` are used.
 * @returns Each export's surface, by name.
 */
export function typescriptSurface(entry: string, base: string): Record<string, ExportSurface> {
  const file = resolve(entry);
  const api = new API({ cwd: base });
  try {
    const snapshot = api.createSnapshot({
      createPrograms: [
        {
          rootFiles: [file],
          compilerOptions: {
            target: ScriptTarget.ES2023,
            lib: ["lib.es2024.d.ts", "lib.esnext.disposable.d.ts"],
            module: ModuleKind.NodeNext,
            moduleResolution: ModuleResolutionKind.NodeNext,
            types: ["node"],
            strict: true,
            allowImportingTsExtensions: true,
            noEmit: true,
            skipLibCheck: true,
          },
        },
      ],
    });
    const checker = snapshot.getProjects()[0]?.checker;
    const module = checker?.getSymbolOfSourceFile(file);
    if (checker === undefined || module === undefined) {
      throw new Error(`${entry} is not a module, or does not exist`);
    }
    const reader = new Reader(checker);
    const out: Record<string, ExportSurface> = {};
    for (const symbol of checker.getExportsOfModule(module)) {
      out[symbol.name] = reader.describe(symbol);
    }
    return out;
  } finally {
    api.close();
  }
}
