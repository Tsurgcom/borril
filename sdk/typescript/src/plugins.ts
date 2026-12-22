import { readdirSync, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import { homedir } from "node:os";
import { basename, join, resolve, sep } from "node:path";
import { pathToFileURL } from "node:url";
import { inspect } from "node:util";
import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import { brand, hasBrand, isPlainObject, repr, shown } from "./schema.ts";
import {
  decodeUtf8,
  isDirectory,
  isFile,
  isSkill,
  pathString,
  readBytes,
  resolveSkills,
  Skill,
  type SkillSource,
  strip,
} from "./skills.ts";
import { type AnyTool, isTool, normalizeTool, type ToolSource } from "./tools.ts";
import { BorrilValueError, isObject } from "./wire.ts";

/** A plugin, an MCP server, the name of a built-in plugin, or a plugin's path. */
export type PluginSource = Plugin | WasmPlugin | McpServer | string | URL;

/** A plugin entry once its path, if it had one, was loaded. */
export type ResolvedPlugin = Plugin | WasmPlugin | McpServer | string;

/** Something `reloadEntry` accepts. */
export type Reloadable = Skill | PluginSource;

const NAME_RE = /^[a-z0-9_-]{1,64}$/;
const MCP_NAME_RE = /^[a-z0-9_-]{1,32}$/;
const MODULE_FILES = ["plugin.ts", "plugin.mts", "plugin.js", "plugin.mjs", "plugin.cjs"];
const require = createRequire(import.meta.url);
let imports = 0;

/** What a `Plugin` bundles. */
export interface PluginOptions {
  /** `Tool` objects, or definitions as `tool` takes them. */
  readonly tools?: readonly ToolSource[] | null;
  /**
   * Skills the model loads on demand. Each entry is a `Skill`, a skill
   * directory, or a directory of skill directories.
   */
  readonly skills?: SkillSource | Iterable<SkillSource> | null;
  /** Skills whose instructions are always in the prompt. */
  readonly pinnedSkills?: SkillSource | Iterable<SkillSource> | null;
  /** Text appended to the instructions of every agent that enables the plugin. */
  readonly instructions?: string | null;
  /** One-line description shown in `registryList`. */
  readonly description?: string | null;
}

const PLUGIN_NAMES: OptionNames<PluginOptions> = {
  tools: true,
  skills: true,
  pinnedSkills: true,
  instructions: true,
  description: true,
};

/**
 * A named bundle of tools, skills and instructions that agents enable.
 *
 * A plugin is registered with the daemon once per connection, however many
 * agents use it, and the daemon shares it between all of them. An agent enables
 * it with `new Agent({ plugins: [myPlugin] })`. Its tools run in this process,
 * like the agent's own tools. Its skills join the agent's skills, and its
 * instructions are appended to the agent's instructions.
 *
 * Plugins built into the daemon, such as `sandbox`, are enabled by name instead:
 * `new Agent({ plugins: ["sandbox"] })`.
 *
 * The daemon never changes a registered plugin. A changed plugin under the same
 * name, including one whose skills changed, is loaded as a new version that
 * agents started afterwards enable. Sessions already loaded keep the version
 * they started with until they hibernate.
 *
 * @example
 * ```ts
 * const notes = new Plugin("notes", {
 *   tools: [addNote, searchNotes],
 *   skills: ["./skills/note-taking"],
 *   instructions: "Write down anything the user asks you to remember.",
 * });
 * const agent = new Agent({ model, plugins: ["sandbox", notes] });
 * ```
 */
export class Plugin {
  static {
    brand(Plugin, "Plugin");
  }

  /** Name the plugin is registered under. */
  readonly name: string;
  /** One-line description shown in `registryList`. */
  readonly description: string;
  /** Text appended to the instructions of every agent that enables the plugin. */
  readonly instructions: string;
  /** The plugin's tools. */
  readonly tools: readonly AnyTool[];
  /** Skills the model loads on demand. */
  readonly skills: readonly Skill[];
  /** Skills whose instructions are always in the prompt. */
  readonly pinnedSkills: readonly Skill[];
  /** @internal */
  _path: string | null = null;

  /**
   * Creates a plugin.
   *
   * @param name - Name the plugin is registered under: 1 to 64 lowercase
   *   letters, digits, `-` or `_`.
   * @param options - The plugin's tools, skills and instructions.
   * @throws {BorrilValueError} The name is invalid, a skill path holds no valid
   *   skill, or two different skills share a name.
   */
  constructor(name: string, options: PluginOptions = {}) {
    if (typeof name !== "string") {
      throw new TypeError(`a plugin needs a name first, got ${shown(name)}`);
    }
    refuseUnknownOptions("Plugin", options, PLUGIN_NAMES);
    if (!Array.isArray(options.tools ?? [])) {
      throw new TypeError(`plugin tools must be an array, got ${shown(options.tools)}`);
    }
    if (!NAME_RE.test(name)) {
      throw new BorrilValueError(
        `plugin name ${repr(name)} must be 1-64 lowercase letters, digits, '-' or '_'`,
      );
    }
    this.name = name;
    this.description = options.description ?? "";
    this.instructions = strip(options.instructions ?? "");
    this.tools = (options.tools ?? []).map(normalizeTool);
    [this.skills, this.pinnedSkills] = resolveSkills(
      options.skills ?? [],
      options.pinnedSkills ?? [],
    );
  }

  /**
   * Loads a plugin from a directory.
   *
   * The directory name is the plugin name. Everything in it is optional:
   *
   * - `plugin.ts`, or else `plugin.mts`, `plugin.js`, `plugin.mjs` or
   *   `plugin.cjs`: if it exports a `Plugin`, as `plugin` or by default, that
   *   object is returned as is and nothing else is read. Otherwise every `Tool`
   *   it exports becomes one of the plugin's tools, and the first paragraph of an
   *   exported `description` string its description. The properties of an object
   *   exported by default, or as a CommonJS module's `module.exports`, count as
   *   exports.
   * - `INSTRUCTIONS.md`: the instructions.
   * - `skills/`: skill directories, each with a `SKILL.md`.
   *
   * ```text
   * plugins/notes/
   *     plugin.ts
   *     INSTRUCTIONS.md
   *     skills/note-taking/SKILL.md
   * ```
   *
   * The module is imported as usual, so it runs with the host's permissions.
   * Load only plugins you trust.
   *
   * The plugin remembers its directory. An `Agent` loads it from there again when
   * it starts, and a client when it reconnects to the daemon, importing the
   * module anew, so edits made since are registered as a new version. Other files
   * the module imports are not read again.
   *
   * @param path - The plugin directory.
   * @returns The plugin.
   * @throws {BorrilValueError} The path is not a directory, its name is not a
   *   valid plugin name, or a skill is invalid.
   */
  static async fromPath(path: string | URL): Promise<Plugin> {
    const root = resolve(pathString(path));
    if (!isDirectory(root)) {
      throw new BorrilValueError(`${root}: not a plugin directory`);
    }
    let tools: AnyTool[] = [];
    let description = "";
    const moduleFile = MODULE_FILES.map((name) => join(root, name)).find(isFile);
    if (moduleFile !== undefined) {
      const module = await importAnew(moduleFile);
      const common = isPlainObject(module.default) ? module.default : {};
      const exported = { ...common, ...module };
      const defined = [exported.plugin, module.default, common.default].find(isPlugin);
      if (defined !== undefined) {
        defined._path = root;
        return defined;
      }
      tools = [...new Set([...Object.values(module), ...Object.values(common)])].filter(isTool);
      if (typeof exported.description === "string") {
        const [paragraph = ""] = strip(exported.description).split("\n\n", 1);
        description = strip(paragraph.replace(/\s+/g, " "));
      }
    }
    const instructionsFile = join(root, "INSTRUCTIONS.md");
    const instructions = isFile(instructionsFile)
      ? decodeUtf8(readBytes(instructionsFile), instructionsFile).replace(/\r\n?/g, "\n")
      : "";
    const skillsDir = join(root, "skills");
    const hasSkills =
      isDirectory(skillsDir) &&
      readdirSync(skillsDir).some((name) => isFile(join(skillsDir, name, "SKILL.md")));
    const plugin = new Plugin(basename(root), {
      tools,
      skills: hasSkills ? Skill.discover(skillsDir) : [],
      instructions,
      description,
    });
    plugin._path = root;
    return plugin;
  }

  /**
   * Returns the `registry.register_plugin` parameters for this plugin.
   *
   * @returns The wire parameters.
   */
  toWire(): Record<string, unknown> {
    return {
      name: this.name,
      description: this.description,
      tools: this.tools.map((tool) => tool.name),
      skills: this.skills.map((skill) => skill.name),
      pinned_skills: this.pinnedSkills.map((skill) => skill.name),
      instructions: this.instructions,
    };
  }

  /**
   * Returns everything the daemon is sent for the plugin, as plain JSON.
   *
   * Two plugins are the same version when `isDeepStrictEqual` finds their
   * contents equal.
   *
   * @internal
   */
  _content(): readonly unknown[] {
    return [
      this.toWire(),
      this.skills.map((skill) => skill.toWire()),
      this.pinnedSkills.map((skill) => skill.toWire()),
      this.tools.map(toolDefinition),
    ];
  }
}

/**
 * Returns what the daemon is told about a tool, for comparing two of them.
 *
 * @internal
 */
export function toolDefinition(tool: AnyTool): readonly unknown[] {
  return [
    tool.name,
    tool.description,
    tool.paramsSchema,
    tool.concurrency,
    tool.trust,
    tool.deferred,
    tool.timeoutMs,
    tool.permission,
  ];
}

async function importAnew(file: string): Promise<Record<string, unknown>> {
  const url = pathToFileURL(file);
  imports += 1;
  url.searchParams.set("borril", String(imports));
  delete require.cache[realpathSync(file)];
  return await import(url.href);
}

/** The limits each call of a `WasmPlugin` runs under. */
export interface WasmPluginOptions {
  /**
   * Fuel for one call, roughly the number of WebAssembly instructions it may
   * run, including the module's start function. The daemon accepts 1 to
   * 1,000,000,000,000 and defaults to 1,000,000,000.
   */
  readonly fuel?: number | null;
  /** Largest linear memory of one call, in MiB, up to 4096. Defaults to 64. */
  readonly memoryMb?: number | null;
  /** Longest one call may run, in milliseconds, up to 10 minutes. Defaults to 10,000. */
  readonly timeoutMs?: number | null;
  /** Largest result of one call, in bytes of JSON, up to 8 MiB. Defaults to 1 MiB. */
  readonly maxOutputBytes?: number | null;
  /** Most calls of the plugin that run at once, across all agents, up to 256. Defaults to 4. */
  readonly maxConcurrency?: number | null;
}

const WASM_NAMES: OptionNames<WasmPluginOptions> = {
  fuel: true,
  memoryMb: true,
  timeoutMs: true,
  maxOutputBytes: true,
  maxConcurrency: true,
};

/**
 * A plugin compiled to WebAssembly, loaded and run by the daemon.
 *
 * The daemon compiles the module once and shares it between every agent that
 * enables it. Each tool call runs in a fresh, sandboxed instance with no file or
 * network access; a plugin can only write log lines and read the clock. The
 * plugin's name, tools and instructions come from the module's manifest, so
 * `name` is known only once the module is loaded. A daemon the SDK starts sends
 * its log lines, the plugin's included, to the client's `logger` at their own
 * level.
 *
 * `new Agent({ plugins: ["./plugins/convert.wasm"] })` creates one for you: any
 * path ending in `.wasm` is a WebAssembly plugin. Create one yourself to change
 * the limits each call runs under. A limit left out takes the daemon's default,
 * set with its `--wasm-*` flags. Each load sends the module again, so an edited
 * module, or the same one with other limits, becomes a new version of the plugin
 * for agents started afterwards; agents already started keep theirs. Limits
 * belong to the plugin version, not to an agent: two agents that enable the
 * plugin share the limits of the version current when each started.
 *
 * @example
 * ```ts
 * const convert = new WasmPlugin("./plugins/convert.wasm", {
 *   fuel: 50_000_000,
 *   timeoutMs: 2_000,
 *   memoryMb: 16,
 * });
 * const agent = new Agent({ model, plugins: [convert] });
 * ```
 */
export class WasmPlugin {
  static {
    brand(WasmPlugin, "WasmPlugin");
  }

  /** Absolute path of the `.wasm` file. */
  readonly path: string;
  /** The name in the module's manifest, or `null` until the module is loaded. */
  name: string | null = null;
  /** The limits given, in the form the daemon takes. */
  readonly limits: Readonly<Record<string, number>>;

  /**
   * Describes a WebAssembly plugin; the daemon reads the file when it is loaded.
   *
   * @param path - The `.wasm` file. It is resolved to an absolute path here,
   *   because the daemon may run in another directory.
   * @param options - The limits each call runs under.
   * @throws {BorrilValueError} A limit is not a positive number. Upper bounds are
   *   checked by the daemon, which makes the load fail with `BorrilRpcError`.
   */
  constructor(path: string | URL, options: WasmPluginOptions = {}) {
    refuseUnknownOptions("WasmPlugin", options, WASM_NAMES);
    this.path = resolve(expandUser(pathString(path)));
    const limits: Record<string, number> = {};
    for (const [key, name, unit] of [
      ["fuel", "fuel", 1],
      ["memory_bytes", "memoryMb", 1024 * 1024],
      ["max_output_bytes", "maxOutputBytes", 1],
      ["max_concurrent_calls", "maxConcurrency", 1],
    ] as const) {
      const value = options[name];
      if (value === undefined || value === null) {
        continue;
      }
      if (!Number.isInteger(value) || value <= 0) {
        throw new BorrilValueError(
          `${name} must be a positive whole number, got ${inspect(value)}`,
        );
      }
      limits[key] = value * unit;
    }
    const { timeoutMs } = options;
    if (timeoutMs !== undefined && timeoutMs !== null) {
      limits.timeout_ms = Math.ceil(positiveDuration(timeoutMs));
    }
    this.limits = Object.freeze(limits);
  }

  /**
   * Returns the `registry.load_wasm_plugin` parameters for this plugin.
   *
   * @returns The wire parameters.
   */
  toWire(): Record<string, unknown> {
    return Object.keys(this.limits).length > 0
      ? { path: this.path, limits: { ...this.limits } }
      : { path: this.path };
  }
}

/** How the daemon reaches an MCP server, and which of its tools it offers. */
export interface McpServerOptions {
  /**
   * The tools to offer, each `"read"` for one that only reads and runs without
   * approval, or `"ask"` for one that changes something and asks first.
   */
  readonly tools: Readonly<Record<string, "read" | "ask">>;
  /**
   * The program of a stdio server. It is run on the daemon's machine with only
   * `env` as its environment.
   */
  readonly command?: string | null;
  /** The program's arguments. */
  readonly args?: readonly string[] | null;
  /** The program's whole environment. */
  readonly env?: Readonly<Record<string, string>> | null;
  /** The program's working directory. */
  readonly cwd?: string | URL | null;
  /** The endpoint of an HTTP server, `http` or `https`. */
  readonly url?: string | URL | null;
  /**
   * Headers sent with every request to an HTTP server, such as
   * `` { Authorization: `Bearer ${token}` } ``. Redirects are not followed, so
   * they never reach another host.
   */
  readonly headers?: Readonly<Record<string, string>> | null;
  /** Whether the server's output is trusted. Defaults to `false`. */
  readonly trusted?: boolean | null;
  /** Longest one request may take, in milliseconds. Defaults to 15,000. */
  readonly timeoutMs?: number | null;
}

const MCP_NAMES: OptionNames<McpServerOptions> = {
  tools: true,
  command: true,
  args: true,
  env: true,
  cwd: true,
  url: true,
  headers: true,
  trusted: true,
  timeoutMs: true,
};

/**
 * An MCP server the daemon connects to, whose tools agents can use.
 *
 * The daemon starts a stdio server as a subprocess, or connects to an HTTP
 * server with the streamable HTTP transport, and keeps the connection: a server
 * that goes away is reconnected on the next call, and its tools fail with an
 * error the model reads until it is back. Only the tools named in `tools` are
 * offered, as `mcp__NAME__TOOL`, so permission rules such as
 * `"mcp__github__*=ask"` match them. Their output is untrusted unless `trusted`
 * is true: the model sees it inside an `untrusted_data` mark and the judge never
 * sees it.
 *
 * `new Agent({ plugins: [new McpServer(...)] })` registers the server and enables
 * it; agents enable a server registered another way by its plugin name,
 * `mcp-NAME`. Registering the same settings again, as a reconnect does, keeps the
 * running connection; other settings reconnect it.
 *
 * @example
 * ```ts
 * const github = new McpServer("github", {
 *   url: "https://api.githubcopilot.com/mcp/",
 *   headers: { Authorization: `Bearer ${process.env.GITHUB_TOKEN}` },
 *   tools: { search_issues: "read", create_issue: "ask" },
 * });
 * const agent = new Agent({ model, plugins: [github] });
 * ```
 */
export class McpServer {
  static {
    brand(McpServer, "McpServer");
  }

  /** The server's name. */
  readonly name: string;
  /** The tools offered, each `"read"` or `"ask"`. */
  readonly tools: Readonly<Record<string, "read" | "ask">>;
  /** The program of a stdio server, or `null`. */
  readonly command: string | null;
  /** The program's arguments. */
  readonly args: readonly string[];
  /** The program's whole environment. */
  readonly env: Readonly<Record<string, string>>;
  /** The program's working directory, or `null`. */
  readonly cwd: string | null;
  /** The endpoint of an HTTP server, or `null`. */
  readonly url: string | null;
  /** Headers sent with every request to an HTTP server. */
  readonly headers: Readonly<Record<string, string>>;
  /** Whether the server's output is trusted. */
  readonly trusted: boolean;
  /** Longest one request may take, in milliseconds, or `null` for the default. */
  readonly timeoutMs: number | null;

  /**
   * Describes an MCP server; the daemon connects when it is registered.
   *
   * @param name - The server's name: 1 to 32 lowercase letters, digits, `-` or `_`.
   * @param options - The tools to offer, and either `command` or `url`.
   * @throws {BorrilValueError} The name is invalid, neither or both of `command`
   *   and `url` are given, a tool's kind is not `"read"` or `"ask"`, or the
   *   timeout is not positive.
   * @throws {TypeError} The name or `tools` is missing.
   */
  constructor(name: string, options: McpServerOptions) {
    if (typeof name !== "string") {
      throw new TypeError(`an MCP server needs a name first, got ${shown(name)}`);
    }
    refuseUnknownOptions("McpServer", options, MCP_NAMES);
    if (!isObject(options?.tools)) {
      throw new TypeError(
        'an MCP server needs tools, an object such as { search: "read", create: "ask" }',
      );
    }
    if (!MCP_NAME_RE.test(name)) {
      throw new BorrilValueError(
        `MCP server name ${repr(name)} must be 1 to 32 lowercase letters, digits, '-' or '_'`,
      );
    }
    const command = options.command ?? null;
    const url = options.url ?? null;
    if ((command === null) === (url === null)) {
      throw new BorrilValueError("an MCP server needs either command or url");
    }
    for (const [tool, kind] of Object.entries(options.tools)) {
      if (kind !== "read" && kind !== "ask") {
        throw new BorrilValueError(
          `MCP tool ${repr(tool)} is ${repr(kind)}; expected 'read' or 'ask'`,
        );
      }
    }
    const { cwd, timeoutMs } = options;
    this.name = name;
    this.tools = { ...options.tools };
    this.command = command;
    this.args = (options.args ?? []).map(String);
    this.env = { ...options.env };
    this.cwd = cwd === undefined || cwd === null ? null : pathString(cwd);
    this.url = url === null ? null : String(url);
    this.headers = { ...options.headers };
    this.trusted = options.trusted ?? false;
    this.timeoutMs =
      timeoutMs === undefined || timeoutMs === null ? null : positiveDuration(timeoutMs);
  }

  /** The plugin name agents enable the server by: `mcp-NAME`. */
  get pluginName(): string {
    return `mcp-${this.name}`;
  }

  /**
   * Returns the `registry.register_mount` parameters for this server.
   *
   * @returns The server's wire parameters, including its transport, tools, trust
   *   level and either the `command` or `url` settings.
   */
  toWire(): Record<string, unknown> {
    const wire: Record<string, unknown> = {
      id: this.name,
      transport: this.command === null ? "http" : "stdio",
      tools: this.tools,
      trust: this.trusted ? "trusted" : "untrusted_external",
    };
    if (this.command === null) {
      wire.url = this.url;
      wire.headers = this.headers;
    } else {
      wire.command = this.command;
      wire.args = this.args;
      wire.env = this.env;
      if (this.cwd !== null) {
        wire.cwd = this.cwd;
      }
    }
    if (this.timeoutMs !== null) {
      wire.timeout_secs = Math.max(1, Math.ceil(this.timeoutMs / 1000));
    }
    return wire;
  }

  /** @internal */
  [inspect.custom](): string {
    return `McpServer(${inspect(this.name)}, ${inspect(this.command ?? this.url)})`;
  }
}

/**
 * Returns the name a template enables one resolved plugin entry by.
 *
 * @param entry - A plugin name, or a `Plugin`, loaded `WasmPlugin` or `McpServer`.
 * @returns The plugin name.
 * @throws {BorrilValueError} A WebAssembly plugin was not loaded yet, so its
 *   manifest name is unknown.
 */
export function pluginName(entry: ResolvedPlugin): string {
  if (typeof entry === "string") {
    return entry;
  }
  if (isMcpServer(entry)) {
    return entry.pluginName;
  }
  if (entry.name === null) {
    const { path } = entry as WasmPlugin;
    throw new BorrilValueError(`WebAssembly plugin ${path} has not been loaded`);
  }
  return entry.name;
}

/**
 * Reads a path-backed skill or plugin from disk again, keeping others as is.
 *
 * @param entry - A skill, plugin or other plugin entry.
 * @returns A fresh skill or plugin when `entry` remembers a path, otherwise
 *   `entry` unchanged.
 * @throws {BorrilValueError} The path no longer holds a valid skill or plugin.
 */
export async function reloadEntry<T extends Reloadable>(entry: T): Promise<T> {
  if (isSkill(entry) && entry._path !== null) {
    return Skill.fromPath(entry._path) as T;
  }
  if (isPlugin(entry) && entry._path !== null) {
    return (await Plugin.fromPath(entry._path)) as T;
  }
  return entry;
}

/**
 * Reads every path-backed skill and plugin from the given entries again.
 *
 * @param entries - Skill, plugin and other plugin entries.
 * @returns The entries, with path-backed skills and plugins loaded anew.
 * @throws {BorrilValueError} A path no longer holds a valid skill or plugin.
 */
export async function reloadEntries<T extends Reloadable>(entries: Iterable<T>): Promise<T[]> {
  const out: T[] = [];
  for (const entry of entries) {
    out.push(await reloadEntry(entry));
  }
  return out;
}

/**
 * Resolves plugin names, paths and plugin objects into plugin entries.
 *
 * A path ending in `.wasm` becomes a `WasmPlugin`, a path or file URL that points
 * at a plugin directory becomes a `Plugin` loaded from it, and other strings are
 * kept as built-in plugin names.
 *
 * @param entries - Plugin entries, or a single entry.
 * @returns The resolved entries, ready to register with the daemon.
 * @throws {TypeError} An entry is not a plugin name, path or plugin object.
 * @throws {BorrilValueError} A plugin is listed more than once.
 */
export async function resolvePlugins(
  entries: PluginSource | Iterable<PluginSource>,
): Promise<ResolvedPlugin[]> {
  const single =
    typeof entries === "string" ||
    entries instanceof URL ||
    isPlugin(entries) ||
    isWasmPlugin(entries) ||
    isMcpServer(entries);
  const out: ResolvedPlugin[] = [];
  for (const entry of single ? [entries] : entries) {
    out.push(await resolvePlugin(entry));
  }
  const names = out.map((entry) => (isWasmPlugin(entry) ? entry.path : pluginName(entry)));
  if (new Set(names).size !== names.length) {
    throw new BorrilValueError(`a plugin is listed more than once: ${repr(names)}`);
  }
  return out;
}

/**
 * Returns whether a value is a `Plugin`, from any copy of this package.
 *
 * @internal
 */
export function isPlugin(value: unknown): value is Plugin {
  return hasBrand(value, "Plugin");
}

/**
 * Returns whether a value is a `WasmPlugin`, from any copy of this package.
 *
 * @internal
 */
export function isWasmPlugin(value: unknown): value is WasmPlugin {
  return hasBrand(value, "WasmPlugin");
}

/**
 * Returns whether a value is an `McpServer`, from any copy of this package.
 *
 * @internal
 */
export function isMcpServer(value: unknown): value is McpServer {
  return hasBrand(value, "McpServer");
}

async function resolvePlugin(entry: PluginSource): Promise<ResolvedPlugin> {
  if (isPlugin(entry) || isWasmPlugin(entry) || isMcpServer(entry)) {
    return entry;
  }
  const isUrl = entry instanceof URL;
  if (!isUrl && typeof entry !== "string") {
    throw new TypeError(`expected a plugin name, path or Plugin, got ${shown(entry)}`);
  }
  const path = pathString(entry);
  if (path.endsWith(".wasm")) {
    return new WasmPlugin(path);
  }
  if (isUrl || /^[.~]|\//.test(path) || path.includes(sep)) {
    return await Plugin.fromPath(expandUser(path));
  }
  return path;
}

function expandUser(path: string): string {
  return /^~(?=$|[/\\])/.test(path) ? homedir() + path.slice(1) : path;
}

function positiveDuration(timeoutMs: number): number {
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) {
    throw new BorrilValueError(`timeoutMs must be a positive duration, got ${inspect(timeoutMs)}`);
  }
  return timeoutMs;
}
