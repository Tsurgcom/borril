import { basename, join, resolve } from "node:path";
import {
  isClassDeclaration,
  isConstructorDeclaration,
  isInterfaceDeclaration,
  isMethodSignatureDeclaration,
  isTypeAliasDeclaration,
  isVariableDeclaration,
  type Node,
  type SignatureDeclaration,
} from "typescript/ast";
import {
  API,
  type Checker,
  ModuleKind,
  ModuleResolutionKind,
  type Project,
  type RawCompilerOptions,
  ScriptTarget,
  type Signature,
  SymbolFlags,
  type Symbol as TsSymbol,
  type Type,
  TypeFlags,
  TypeFormatFlags,
} from "typescript/async";
import { createFileSystemLayer } from "typescript/fs";
import type { Reference, ReferenceEntry } from "./sdk_reference";

const ROOT = import.meta.dirname;

interface Doc {
  text: string;
  deprecated: string | undefined;
  params: Map<string, string>;
  returns: string;
  throws: { type: string; text: string }[];
  examples: string[];
}

interface Field {
  name: string;
  optional: boolean;
  type: string;
  doc: string;
}

interface Parameter {
  name: string;
  text: string;
  type: string;
  optional: boolean;
  fields: Field[];
}

interface Overload {
  signatures: string[];
  returns: string;
  parameters: Parameter[];
  doc: Doc;
  types: string[];
}

interface Definition {
  /** The path in the repository, with the line. */
  source: string;
  module: string;
  line: number;
  /** The value of a constant that its declaration leaves out. */
  value: string;
}

interface Entry {
  name: string;
  kind: "class" | "constant" | "function" | "type";
  doc: Doc | undefined;
  code: string;
  extends: string | undefined;
  constructors: Overload[];
  overloads: Overload[];
  fields: Field[];
  members: Field[];
  shared: boolean;
  methods: Map<string, Overload[]>;
}

interface Surface {
  entries: Map<string, Entry>;
  definitions: ReadonlyMap<string, Definition>;
  sharedFields: Field[];
}

function parseDoc(comment: string): Doc {
  const body = comment
    .replace(/^\/\*\*/, "")
    .replace(/\*\/$/, "")
    .split("\n")
    .map((line) => line.replace(/^\s*\* ?/, ""))
    .join("\n");
  const [text = "", ...tags] = body.split(/^@(?=\w)/m);
  const doc: Doc = {
    text: text.trim(),
    deprecated: undefined,
    params: new Map(),
    returns: "",
    throws: [],
    examples: [],
  };
  for (const tag of tags) {
    const [, name = "", rest = ""] = /^(\w+)\s*([\s\S]*)$/.exec(tag) ?? [];
    const value = rest.trim();
    if (name === "param") {
      const [, parameter = "", description = ""] =
        /^([\w.]+)\s*(?:- )?([\s\S]*)$/.exec(value) ?? [];
      doc.params.set(parameter, description);
    } else if (name === "returns") {
      doc.returns = value;
    } else if (name === "throws") {
      const [, type = "", description = ""] =
        /^\{(\w+)\}\s*([\s\S]*)$/.exec(value) ?? [];
      if (type === "") throw new Error(`Expected an error type in ${value}`);
      doc.throws.push({ type, text: description });
    } else if (name === "example") {
      doc.examples.push(value);
    } else if (name === "deprecated") {
      doc.deprecated = value;
    } else {
      throw new Error(`The reference does not know the tag @${name}`);
    }
  }
  return doc;
}

function docOf(node: Node | undefined): Doc | undefined {
  if (!node) return undefined;
  const holder =
    isVariableDeclaration(node) && node.parent ? node.parent.parent : node;
  const comments = holder.getFullText().match(/^(?:\s*\/\*\*[\s\S]*?\*\/)+/);
  const last = comments?.[0].match(/\/\*\*(?:(?!\*\/)[\s\S])*\*\/$/)?.[0];
  return last === undefined ? undefined : parseDoc(last);
}

function summaryOf(node: Node): string {
  const { text = "", deprecated } = docOf(node) ?? {};
  return deprecated === undefined
    ? text
    : `**Deprecated.** ${deprecated} ${text}`;
}

function stripComments(text: string): string {
  return text.replace(/[ \t]*\/\*\*[\s\S]*?\*\/\n?/g, "");
}

function oneLine(text: string): string {
  return stripComments(text).replace(/\s+/g, " ").replace(/; \}/g, " }").trim();
}

function indentation(line: string): number {
  return line.length - line.trimStart().length;
}

function dedent(text: string): string {
  const [first = "", ...rest] = text.split("\n");
  const depth = Math.min(...rest.filter((l) => l.trim()).map(indentation), 99);
  return [first, ...rest.map((line) => line.slice(depth))]
    .map((line) => line.replace(/^( {4})+/, (s) => s.slice(s.length / 2)))
    .join("\n");
}

function declarationCode(node: Node): string {
  return dedent(node.getText()).replace(/^(export )?(declare )?/, "");
}

function isPrivate(node: Node): boolean {
  return /^(?:private|protected)\b/.test(node.getText());
}

function words(text: string): Set<string> {
  return new Set(text.replace(/"[^"]*"/g, "").match(/[A-Za-z_]\w*/g));
}

/** Splits `A<B | C> | D` at its outer `|` and `&`. */
function typeParts(type: string): string[] {
  const parts = [""];
  let depth = 0;
  for (const token of type.match(/"[^"]*"|=>| [|&] |[\s\S]/g) ?? []) {
    if (token === "=>" && depth === 0) return [type];
    if (/^[<({[]$/.test(token)) depth += 1;
    if (/^[>)}\]]$/.test(token)) depth -= 1;
    if (depth === 0 && /^ [|&] $/.test(token)) parts.push(token, "");
    else parts[parts.length - 1] += token;
  }
  return parts;
}

function parameterList(
  before: string,
  parameters: string[],
  after: string,
): string {
  const inline = `${before}(${parameters.map(oneLine).join(", ")})${after}`;
  if (inline.length <= 85 || parameters.length === 0) return inline;
  const lines = parameters.map((p) => `  ${p.replaceAll("\n", "\n  ")},`);
  return `${before}(\n${lines.join("\n")}\n)${after}`;
}

class Reader {
  readonly project: Project;
  readonly checker: Checker;
  readonly directory: string;
  readonly definitions: ReadonlyMap<string, Definition>;
  readonly exported = new Set<string>();
  readonly locals = new Map<string, Node>();

  constructor(
    project: Project,
    directory: string,
    definitions: ReadonlyMap<string, Definition>,
  ) {
    this.project = project;
    this.checker = project.checker;
    this.directory = directory;
    this.definitions = definitions;
  }

  async node(symbol: TsSymbol): Promise<Node | undefined> {
    for (const handle of symbol.declarations) {
      if (!this.owns(handle.path)) continue;
      return handle.resolve(this.project);
    }
    return undefined;
  }

  owns(path: string): boolean {
    return path.startsWith(`${this.directory}/`);
  }

  async readLocals(files: readonly string[]): Promise<void> {
    for (const file of files) {
      const source = await this.project.program.getSourceFile(file);
      for (const statement of source?.statements ?? []) {
        if (
          isInterfaceDeclaration(statement) ||
          isTypeAliasDeclaration(statement)
        ) {
          this.locals.set(statement.name.text, statement);
        }
      }
    }
  }

  async field(symbol: TsSymbol, mapped = false): Promise<Field | undefined> {
    const node = await this.node(symbol);
    if (!node) return undefined;
    const optional = (symbol.flags & SymbolFlags.Optional) !== 0;
    const { type, initializer } = node as Node & {
      type?: Node;
      initializer?: Node;
    };
    let text: string;
    if (mapped || (!type && !initializer)) {
      text = await this.checker.typeToString(
        await this.checker.getTypeOfSymbol(symbol),
        undefined,
        TypeFormatFlags.NoTruncation |
          TypeFormatFlags.UseAliasDefinedOutsideCurrentScope,
      );
      if (optional) text = text.replace(/ \| undefined$/, "");
    } else {
      text = oneLine((type ?? initializer)?.getText() ?? "");
      if (isMethodSignatureDeclaration(node)) {
        const list = node.parameters.map((p) => oneLine(p.getText()));
        text = `(${list.join(", ")}) => ${text}`;
      }
    }
    return {
      name: symbol.name,
      optional,
      type: text,
      doc: summaryOf(node),
    };
  }

  async optionFields(type: Type): Promise<Field[]> {
    let options = type;
    if (type.isUnionType()) {
      const parts = (await type.getTypes()).filter(
        ({ flags }) => !(flags & (TypeFlags.Null | TypeFlags.Undefined)),
      );
      if (parts.length !== 1 || !parts[0]) return [];
      options = parts[0];
    }
    if (!(options.flags & (TypeFlags.Object | TypeFlags.Intersection))) {
      return [];
    }
    const symbol = await options.getSymbol();
    if (symbol && symbol.flags & SymbolFlags.Class) return [];
    if ((await options.getCallSignatures()).length > 0) return [];
    const fields: Field[] = [];
    for (const property of await this.checker.getPropertiesOfType(options)) {
      const node = await this.node(property);
      if (!node) return [];
      const mapped =
        node.parent !== undefined && isClassDeclaration(node.parent);
      const field = await this.field(property, mapped);
      if (field) fields.push(field);
    }
    return fields;
  }

  unexported(texts: readonly string[], skip: ReadonlySet<string>): string[] {
    const found = new Map<string, string>();
    const visit = (text: string): void => {
      for (const name of words(stripComments(text))) {
        const node = this.locals.get(name);
        if (!node || this.exported.has(name)) continue;
        if (skip.has(name) || found.has(name)) continue;
        found.set(name, declarationCode(node));
        visit(node.getText());
      }
    };
    for (const text of texts) visit(text);
    return [...found.values()];
  }

  async overload(
    signature: Signature,
    prefix: string,
    owner: Node | undefined,
  ): Promise<Overload> {
    const node = (await signature.declaration?.resolve(this.project)) as
      | (SignatureDeclaration & { typeParameters?: readonly Node[] })
      | undefined;
    if (!node) throw new Error(`No declaration for ${prefix}`);
    const doc = docOf(node) ?? docOf(owner);
    if (!doc) throw new Error(`${prefix} has no doc comment`);
    const parameters: Parameter[] = [];
    const expanded = new Set<string>();
    const symbols = await signature.getParameters();
    for (const [index, parameter] of node.parameters.entries()) {
      const symbol = symbols[index];
      const name = parameter.name.getText();
      const optional = parameter.questionToken !== undefined;
      const declared = parameter.type?.getText() ?? "unknown";
      const fields = symbol
        ? await this.optionFields(await this.checker.getTypeOfSymbol(symbol))
        : [];
      let type = dedent(stripComments(declared));
      if (fields.length > 0) {
        for (const local of words(declared)) expanded.add(local);
        const [, alias = ""] = /^(\w+)</.exec(declared) ?? [];
        if (this.locals.has(alias) && !this.exported.has(alias)) {
          const lines = fields.map(
            (f) => `  ${f.name}${f.optional ? "?" : ""}: ${f.type};`,
          );
          type = `{\n${lines.join("\n")}\n}`;
        }
      }
      const rest = parameter.dotDotDotToken ? "..." : "";
      const listed = oneLine(declared);
      parameters.push({
        name,
        text: `${rest}${name}${optional ? "?" : ""}: ${type}`,
        type:
          fields.length > 0
            ? listed.replace(/ & \{.*\}$/, "").replace(/^\{.*\}$/, "object")
            : listed,
        optional,
        fields,
      });
    }
    const constructs = isConstructorDeclaration(node);
    const generics = (node.typeParameters ?? []).map((p) => p.getText());
    const returns = constructs ? "" : oneLine(node.type?.getText() ?? "void");
    const before = prefix + (generics.length ? `<${generics.join(", ")}>` : "");
    return {
      signatures: [
        parameterList(
          before,
          parameters.map((p) => p.text),
          returns && `: ${returns}`,
        ),
      ],
      returns,
      parameters,
      doc,
      types: this.unexported(
        [
          ...node.parameters.map((p) => p.type?.getText() ?? ""),
          ...generics,
          returns,
        ],
        expanded,
      ),
    };
  }

  async overloads(
    signatures: readonly Signature[],
    prefix: string,
    owner: Node | undefined,
  ): Promise<Overload[]> {
    const found: Overload[] = [];
    for (const signature of signatures) {
      const overload = await this.overload(signature, prefix, owner);
      const same = found.find(
        ({ doc }) => JSON.stringify(doc) === JSON.stringify(overload.doc),
      );
      if (same) {
        same.signatures.push(...overload.signatures);
        const added = overload.parameters.filter(
          ({ name }) => !same.parameters.some((p) => p.name === name),
        );
        same.parameters.push(...added);
      } else found.push(overload);
    }
    return [
      ...found.filter(({ doc }) => doc.examples.length > 0),
      ...found.filter(({ doc }) => doc.examples.length === 0),
    ];
  }

  hidden(symbol: TsSymbol): boolean {
    return /^(?:_|#|prototype$|toString$)/.test(symbol.name);
  }

  async members(
    symbols: readonly TsSymbol[],
    entry: Entry,
    inherited: ReadonlySet<string>,
    overridden: ReadonlySet<string>,
    isStatic: boolean,
  ): Promise<void> {
    for (const symbol of symbols) {
      if (this.hidden(symbol) || inherited.has(symbol.name)) continue;
      const node = await this.node(symbol);
      if (!node || isPrivate(node)) continue;
      const type = await this.checker.getTypeOfSymbol(symbol);
      if (symbol.flags & SymbolFlags.Method) {
        const prefix = `${isStatic ? "static " : ""}${symbol.name}`;
        entry.methods.set(
          symbol.name,
          await this.overloads(await type.getCallSignatures(), prefix, node),
        );
        continue;
      }
      const field = await this.field(symbol);
      if (!field) continue;
      if (field.doc === "") {
        if (overridden.has(field.name)) continue;
        throw new Error(`${entry.name}.${field.name} has no doc comment`);
      }
      entry.fields.push(field);
    }
  }

  async readClass(
    symbol: TsSymbol,
    entry: Entry,
    shared: ReadonlySet<string>,
  ): Promise<void> {
    const instance = await this.checker.getDeclaredTypeOfSymbol(symbol);
    const statics = await this.checker.getTypeOfSymbol(symbol);
    const inherited = new Set<string>();
    const inheritedStatics = new Set<string>();
    const overridden = new Set<string>();
    const [base] = instance.isClassOrInterface()
      ? await this.checker.getBaseTypes(instance)
      : [];
    const baseSymbol = await base?.getSymbol();
    if (base && baseSymbol) {
      const known = this.exported.has(baseSymbol.name);
      const foreign = !(await this.node(baseSymbol));
      if (known || foreign) entry.extends = baseSymbol.name;
      entry.shared = shared.has(baseSymbol.name);
      const own = await symbol.getMembers();
      for (const { name, escapedName } of await base.getProperties()) {
        if (own.has(escapedName)) overridden.add(name);
        else if (known || foreign || entry.shared) inherited.add(name);
      }
      if (known) {
        const ownStatics = await symbol.getExports();
        const baseStatics = await this.checker.getTypeOfSymbol(baseSymbol);
        for (const { name, escapedName } of await baseStatics.getProperties()) {
          if (!ownStatics.has(escapedName)) inheritedStatics.add(name);
        }
      }
    }
    for (const signature of await statics.getConstructSignatures()) {
      const node = await signature.declaration?.resolve(this.project);
      if (!node || !isConstructorDeclaration(node) || isPrivate(node)) continue;
      if (!this.owns(signature.declaration?.path ?? "")) continue;
      const declared = [...(await symbol.getMembers()).values()].some(
        ({ flags }) => flags & SymbolFlags.Constructor,
      );
      if (!declared && entry.extends) continue;
      const overload = await this.overload(
        signature,
        `new ${entry.name}`,
        undefined,
      );
      entry.constructors.push(overload);
    }
    await this.members(
      await statics.getProperties(),
      entry,
      inheritedStatics,
      new Set(),
      true,
    );
    await this.members(
      await this.checker.getPropertiesOfType(instance),
      entry,
      inherited,
      overridden,
      false,
    );
  }

  async readConstant(symbol: TsSymbol, entry: Entry): Promise<void> {
    const type = await this.checker.getTypeOfSymbol(symbol);
    const node = symbol.valueDeclaration
      ? await symbol.valueDeclaration.resolve(this.project)
      : undefined;
    const declared = (node as { type?: Node } | undefined)?.type;
    if (!node || !declared?.getText().startsWith("{")) {
      const value = this.definitions.get(entry.name)?.value;
      const text = oneLine(node?.getText() ?? entry.name);
      entry.code = `const ${text}${value ? ` = ${value}` : ""}`;
      return;
    }
    for (const member of await type.getProperties()) {
      const memberType = await this.checker.getTypeOfSymbol(member);
      const calls = await memberType.getCallSignatures();
      if (calls.length > 0) {
        entry.methods.set(
          member.name,
          await this.overloads(
            calls,
            `${entry.name}.${member.name}`,
            await this.node(member),
          ),
        );
        continue;
      }
      const field = await this.field(member);
      if (field) entry.members.push(field);
    }
  }

  async entry(exported: TsSymbol, shared: ReadonlySet<string>): Promise<Entry> {
    const symbol = await this.resolved(exported);
    const node = await this.node(symbol);
    const entry: Entry = {
      name: exported.name,
      kind: "type",
      doc: docOf(node),
      code: "",
      extends: undefined,
      constructors: [],
      overloads: [],
      fields: [],
      members: [],
      shared: false,
      methods: new Map(),
    };
    if (!entry.doc?.text) throw new Error(`${entry.name} has no doc comment`);
    if (symbol.flags & SymbolFlags.Class) {
      entry.kind = "class";
      await this.readClass(symbol, entry, shared);
    } else if (symbol.flags & SymbolFlags.Function) {
      entry.kind = "function";
      const type = await this.checker.getTypeOfSymbol(symbol);
      entry.overloads = await this.overloads(
        await type.getCallSignatures(),
        `function ${entry.name}`,
        node,
      );
    } else if (symbol.flags & SymbolFlags.Variable) {
      entry.kind = "constant";
      await this.readConstant(symbol, entry);
    } else if (node && isInterfaceDeclaration(node)) {
      const type = await this.checker.getDeclaredTypeOfSymbol(symbol);
      for (const member of await this.checker.getPropertiesOfType(type)) {
        const field = await this.field(member);
        if (!field) continue;
        if (!field.doc) {
          throw new Error(`${entry.name}.${field.name} has no doc comment`);
        }
        entry.fields.push(field);
      }
      entry.code = stripComments(declarationCode(node));
    } else if (node) {
      entry.code = declarationCode(node);
    }
    return entry;
  }

  async resolved(symbol: TsSymbol): Promise<TsSymbol> {
    return symbol.flags & SymbolFlags.Alias
      ? this.checker.getAliasedSymbol(symbol)
      : symbol;
  }

  async read(entry: string): Promise<Surface> {
    const module = await this.checker.getSymbolOfSourceFile(entry);
    if (!module) throw new Error(`${entry} exports nothing`);
    const symbols = await this.checker.getExportsOfModule(module);
    for (const { name } of symbols) this.exported.add(name);
    const subclasses = new Map<string, TsSymbol[]>();
    for (const exported of symbols) {
      const symbol = await this.resolved(exported);
      if (!(symbol.flags & SymbolFlags.Class)) continue;
      const type = await this.checker.getDeclaredTypeOfSymbol(symbol);
      if (!type.isClassOrInterface()) continue;
      for (const base of await this.checker.getBaseTypes(type)) {
        const parent = await base.getSymbol();
        if (!parent || this.exported.has(parent.name)) continue;
        if (!(await this.node(parent))) continue;
        const found = subclasses.get(parent.name) ?? [];
        subclasses.set(parent.name, [...found, parent]);
      }
    }
    const sharedFields: Field[] = [];
    const shared = new Set<string>();
    for (const [name, [parent, ...others]] of subclasses) {
      if (!parent || others.length === 0) continue;
      shared.add(name);
      const type = await this.checker.getDeclaredTypeOfSymbol(parent);
      for (const member of await this.checker.getPropertiesOfType(type)) {
        const field = this.hidden(member)
          ? undefined
          : await this.field(member);
        if (field) sharedFields.push(field);
      }
    }
    const entries = new Map<string, Entry>();
    for (const symbol of symbols) {
      entries.set(symbol.name, await this.entry(symbol, shared));
    }
    return { entries, sharedFields, definitions: this.definitions };
  }
}

async function readDefinitions(
  project: Project,
  entry: string,
): Promise<Map<string, Definition>> {
  const found = new Map<string, Definition>();
  const { checker } = project;
  const module = await checker.getSymbolOfSourceFile(entry);
  for (const exported of module
    ? await checker.getExportsOfModule(module)
    : []) {
    const symbol =
      exported.flags & SymbolFlags.Alias
        ? await checker.getAliasedSymbol(exported)
        : exported;
    const node = await symbol.declarations[0]?.resolve(project);
    if (!node) continue;
    const { fileName, text } = node.getSourceFile();
    const line = text.slice(0, node.getStart()).split("\n").length;
    const value = isVariableDeclaration(node)
      ? (node.initializer?.getText() ?? "")
      : "";
    found.set(exported.name, {
      source: `sdk/typescript/src/${basename(fileName)}#L${line}`,
      module: basename(fileName),
      line,
      value: value.startsWith("new Set(") ? dedent(value) : "",
    });
  }
  return found;
}

async function readSurface(source: string): Promise<Surface> {
  const directory = resolve(ROOT, ".declarations");
  const compilerOptions: RawCompilerOptions = {
    target: ScriptTarget.ES2023,
    lib: ["lib.es2024.d.ts", "lib.esnext.disposable.d.ts"],
    module: ModuleKind.NodeNext,
    moduleResolution: ModuleResolutionKind.NodeNext,
    types: ["node"],
    typeRoots: [resolve(ROOT, "node_modules/@types")],
    strict: true,
    allowImportingTsExtensions: true,
    rewriteRelativeImportExtensions: true,
    declaration: true,
    stripInternal: true,
    skipLibCheck: true,
    rootDir: source,
    outDir: directory,
  };
  const api = new API({ cwd: ROOT });
  try {
    const entry = join(source, "index.ts");
    const [project] = (
      await api.createSnapshot({
        createPrograms: [{ rootFiles: [entry], compilerOptions }],
      })
    ).getProjects();
    if (!project) throw new Error(`${entry} does not exist`);
    const problems = await project.program.getSemanticDiagnostics();
    if (problems[0]) {
      throw new Error(`${problems[0].fileName}: ${problems[0].text}`);
    }
    const names = (await project.program.getSourceFileNames()).filter((name) =>
      name.startsWith(`${source}/`),
    );
    const emitted = await project.program.getDeclarationEmit(names);
    const files = [...emitted.outputFiles].map(
      ([name, { text }]) => [name, text] as const,
    );
    const declarations = join(directory, "index.d.ts");
    const [output] = (
      await api.createSnapshot({
        fileSystem: createFileSystemLayer(files),
        createPrograms: [
          {
            rootFiles: [declarations],
            compilerOptions: {
              ...compilerOptions,
              declaration: false,
              noEmit: true,
              outDir: undefined,
              rootDir: undefined,
            },
          },
        ],
      })
    ).getProjects();
    if (!output) throw new Error(`${entry} has no declarations`);
    const definitions = await readDefinitions(project, entry);
    const reader = new Reader(output, directory, definitions);
    await reader.readLocals(files.map(([name]) => name));
    return await reader.read(declarations);
  } finally {
    await api.close();
  }
}

class Renderer {
  readonly surface: Surface;
  readonly users = new Map<string, Set<string>>();

  constructor(surface: Surface) {
    this.surface = surface;
    for (const [name, entry] of surface.entries) {
      const callables = [
        ...[...entry.constructors, ...entry.overloads].map(
          (overload) => [name, overload] as const,
        ),
        ...[...entry.methods].flatMap(([member, overloads]) =>
          overloads.map((overload) => [`${name}.${member}`, overload] as const),
        ),
      ];
      for (const [user, { parameters }] of callables) {
        for (const { fields, type } of parameters) {
          if (fields.length === 0) continue;
          for (const option of words(type)) {
            const users = this.users.get(option) ?? new Set();
            this.users.set(option, users.add(user));
          }
        }
      }
    }
  }

  has(key: string): boolean {
    const [root = "", member] = key.split(".");
    const entry = this.surface.entries.get(root);
    return entry !== undefined && (!member || entry.methods.has(member));
  }

  prose(text: string): string {
    return text
      .split(
        /(```[\s\S]*?```|``[^\n]+?``|`(?:[^`\n]|\n(?!\n))+`|\{@link [\w.]+\})/,
      )
      .map((part, index) => {
        if (index % 2 === 0) {
          return part
            .replaceAll("{", "&#123;")
            .replaceAll("}", "&#125;")
            .replaceAll("<", "&lt;");
        }
        const [, target] = /^\{@link ([\w.]+)\}$/.exec(part) ?? [];
        if (target === undefined) return part;
        const [root = ""] = target.split(".");
        const key = this.has(target) ? target : root;
        return this.has(key) ? ref(target, key) : `\`${target}\``;
      })
      .join("");
  }

  cell(text: string): string {
    return this.prose(text.replace(/\s+/g, " ")).replaceAll("|", "\\|");
  }

  typeLink(type: string, current: string): string {
    const parts = typeParts(type).map((text) => ({
      text,
      name: [...words(text)].find(
        (name) => /^[A-Z]/.test(name) && name !== current && this.has(name),
      ),
    }));
    const names = new Set(parts.flatMap(({ name }) => name ?? []));
    const [only] = names;
    if (only === undefined) return `\`${type}\``;
    if (names.size === 1) return ref(type, only);
    return parts
      .map(({ text, name }) => {
        if (name) return ref(text, name);
        return /^ [|&] $/.test(text) ? text : `\`${text}\``;
      })
      .join("");
  }

  rows(label: string, fields: readonly Field[], current: string): string {
    if (fields.length === 0) return "";
    return [
      `| ${label} | Type | Description |`,
      "| --- | --- | --- |",
      ...fields.map(
        ({ name, optional, type, doc }) =>
          `| \`${name}${optional ? "?" : ""}\` | ${this.typeLink(type, current).replaceAll("|", "\\|")} | ${this.cell(doc)} |`,
      ),
    ].join("\n");
  }

  parameterRows(key: string, overload: Overload): Field[] {
    const known = new Set<string>();
    const rows: Field[] = [];
    const { doc, parameters } = overload;
    for (const { name, type, optional, fields } of parameters) {
      known.add(name);
      const description = doc.params.get(name);
      if (description) rows.push({ name, type, optional, doc: description });
      for (const field of fields) {
        const path = `${name}.${field.name}`;
        known.add(path);
        const text = doc.params.get(path) ?? field.doc;
        if (text === "") {
          throw new Error(`${key}: ${path} has no description`);
        }
        rows.push({ ...field, name: path, doc: text });
      }
    }
    for (const name of doc.params.keys()) {
      if (!known.has(name))
        throw new Error(`${key}: unknown parameter ${name}`);
    }
    return rows;
  }

  ending(overload: Overload, current: string): string[] {
    const { doc, returns, types } = overload;
    const output: string[] = [];
    const settled = returns.replace(/^Promise<([\s\S]*)>$/, "$1");
    const link = this.typeLink(settled, current);
    if (doc.returns) {
      const type = link.startsWith("[") ? `${link}: ` : "";
      output.push(`**Returns** ${type}${this.prose(doc.returns)}`);
    } else if (link.startsWith("[")) {
      output.push(`**Returns** ${link}`);
    }
    if (doc.throws.length > 0) {
      const list = doc.throws.map(
        ({ type, text }) =>
          `- ${this.typeLink(type, current)}: ${this.prose(text.replace(/\s+/g, " "))}`,
      );
      output.push(`**Throws**\n\n${list.join("\n")}`);
    }
    output.push(...this.examples(doc));
    if (types.length > 0) output.push(fence(types.join("\n\n")));
    return output;
  }

  examples(doc: Doc | undefined): string[] {
    return (doc?.examples ?? []).map((text) =>
      this.prose(text.replace(/^([^`\n].*)\n```/, "$1\n\n```")),
    );
  }

  callable(key: string, overloads: readonly Overload[]): string[] {
    const shown = new Set<string>();
    const blocks = overloads.map((overload) => {
      const rows = this.parameterRows(key, overload).filter((row) => {
        const [parameter, field] = row.name.split(".");
        const id = `${field ?? parameter} ${row.type}`;
        const repeated =
          field !== undefined &&
          shown.has(id) &&
          !overload.doc.params.has(row.name);
        shown.add(id);
        return !repeated;
      });
      return [
        this.notice(overload.doc),
        this.prose(overload.doc.text),
        fence(overload.signatures.join("\n")),
        this.rows("Parameter", rows, key),
        ...this.ending(overload, key),
      ];
    });
    return blocks.flatMap((block, index) =>
      index === 0 ? block : ["---", ...block],
    );
  }

  notice(doc: Doc | undefined): string {
    return doc?.deprecated === undefined
      ? ""
      : `<Callout type="warn" title="Deprecated">\n${this.prose(doc.deprecated)}\n</Callout>`;
  }

  /** The classes a class extends, nearest first. */
  ancestors(name: string): string[] {
    const base = this.surface.entries.get(name)?.extends;
    return base ? [base, ...this.ancestors(base)] : [];
  }

  inheritance(entry: Entry): string {
    if (!entry.extends) return "";
    const own = new Set([
      ...entry.fields.map((field) => field.name),
      ...entry.methods.keys(),
    ]);
    const inherited = this.ancestors(entry.name).flatMap((name) => {
      const base = this.surface.entries.get(name);
      return [
        ...(base?.fields ?? []).map((field) => field.name),
        ...[...(base?.methods.keys() ?? [])].map((method) => `${method}()`),
      ].filter((member) => !own.has(member.replace("()", "")));
    });
    const list = inherited.map((member) => `\`${member}\``).join(", ");
    return `Extends ${this.typeLink(entry.extends, entry.name)}${list && `, with its ${list}`}.`;
  }

  classEntry(entry: Entry): string[] {
    const { name, doc, fields, constructors } = entry;
    const output = [
      this.notice(doc),
      this.prose(doc?.text ?? ""),
      this.inheritance(entry),
    ];
    const base = this.surface.entries.get(entry.extends ?? "")?.fields ?? [];
    const shared = entry.shared ? this.surface.sharedFields : [];
    const documented = new Map(
      [...base, ...shared, ...fields].map((field) => [field.name, field.doc]),
    );
    const covered = new Set<string>();
    const endings: string[] = [];
    for (const overload of constructors) {
      const [, ...details] = overload.doc.text.split("\n\n");
      output.push(...details.map((text) => this.prose(text)));
      output.push(fence(overload.signatures.join("\n")));
      const options = overload.parameters.flatMap((p) => p.fields);
      const mirrored =
        options.length > 0 &&
        overload.parameters.length === 1 &&
        ![...overload.doc.params.keys()].some((p) => p.includes(".")) &&
        options.every((f) => f.doc === "" || f.doc === documented.get(f.name));
      if (!mirrored) {
        const rows = this.parameterRows(name, overload);
        output.push(this.rows("Parameter", rows, name));
        for (const row of rows) covered.add(row.name.replace(/^.*\./, ""));
      }
      endings.push(...this.ending(overload, name));
    }
    const rest = fields.filter((field) => !covered.has(field.name));
    output.push(this.rows("Property", rest, name), ...endings);
    output.push(...this.examples(doc));
    return output;
  }

  render(key: string): string {
    const [root = "", member] = key.split(".");
    const entry = this.surface.entries.get(root);
    if (!entry) throw new Error(`${key} is not exported`);
    const overloads = member ? entry.methods.get(member) : entry.overloads;
    let output: string[];
    if (overloads && overloads.length > 0) {
      output = this.callable(key, overloads);
    } else if (entry.constructors.length > 0 || entry.code === "") {
      output = this.classEntry(entry);
      if (entry.members.length > 0) {
        output.push(this.constants(entry));
      }
    } else {
      output = [this.notice(entry.doc), this.prose(entry.doc?.text ?? "")];
      const users = [...(this.users.get(root) ?? [])];
      if (entry.fields.length === 0) {
        output.push(fence(entry.code));
      } else if (users.length > 0) {
        const list = users.map((user) => ref(user, user)).join(", ");
        output.push(fence(entry.code), `Described with ${list}.`);
      } else {
        output.push(this.rows("Property", entry.fields, root));
      }
      output.push(...this.examples(entry.doc));
    }
    return output.filter(Boolean).join("\n\n");
  }

  constants(entry: Entry): string {
    const described = entry.members.some(({ doc }) => doc !== "");
    const header = ["Member", "Value", ...(described ? ["Description"] : [])];
    return [
      header,
      header.map(() => "---"),
      ...entry.members.map(({ name, type, doc }) => [
        `\`${name}\``,
        `\`${type}\``,
        ...(described ? [this.cell(doc)] : []),
      ]),
    ]
      .map((cells) => `| ${cells.join(" | ")} |`)
      .join("\n");
  }
}

function ref(text: string, key: string): string {
  return `[\`${text}\`](ref:${key})`;
}

function fence(code: string): string {
  return `\`\`\`ts\n${code}\n\`\`\``;
}

/** Reads the TypeScript SDK from its declarations and doc comments. */
export async function readTypeScript(source: string): Promise<Reference> {
  const surface = await readSurface(source);
  const renderer = new Renderer(surface);
  const position = (name: string) => {
    const { module = "", line = 0 } = surface.definitions.get(name) ?? {};
    return `${module} ${String(line).padStart(6, "0")}`;
  };
  const names = [...surface.entries.keys()].sort((a, b) =>
    position(a) < position(b) ? -1 : 1,
  );
  const entries = names.flatMap((name): ReferenceEntry[] => {
    const { kind, overloads, methods } = surface.entries.get(name) as Entry;
    const { module, source } = surface.definitions.get(name) as Definition;
    const isError = renderer.ancestors(name).includes("Error");
    return [
      {
        key: name,
        group: isError ? "errors" : module,
        kind,
        callable: overloads.length > 0,
        body: renderer.render(name),
        source: kind === "type" ? undefined : source,
      },
      ...[...methods.keys()].map((method) => ({
        key: `${name}.${method}`,
        group: name,
        kind: "method",
        callable: true,
        body: renderer.render(`${name}.${method}`),
      })),
    ];
  });
  return {
    entries,
    fragments: {
      EventFields: renderer.rows("Property", surface.sharedFields, ""),
    },
  };
}
