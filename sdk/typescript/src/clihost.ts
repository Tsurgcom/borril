/// <reference types="node" preserve="true" />

/**
 * Hosts an agent for the `borril` terminal interface, which runs the runtime itself.
 *
 * The interface starts `node clihost.js FILE` with the wire protocol on this process's stdin and
 * stdout. Before the user's file is loaded, those descriptors are set aside for the protocol and
 * stdout is pointed at stderr, so a `console.log` in the file cannot corrupt a frame. The first
 * line written is a JSON handshake naming the template, the session and the daemon flags; after it
 * the agent registers as an ordinary host.
 *
 * @module
 */
import { spawn } from "node:child_process";
import {
  accessSync,
  closeSync,
  constants,
  fstatSync,
  openSync,
  readSync,
  realpathSync,
  statSync,
  writeSync,
} from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { Socket } from "node:net";
import { devNull, homedir, constants as osConstants } from "node:os";
import { basename, delimiter, dirname, extname, join, resolve } from "node:path";
import { Duplex, type Readable, type Writable } from "node:stream";
import { isatty } from "node:tty";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { Agent, slugify } from "./agent.ts";
import { _bundledBin, _findBorrildBin } from "./connection.ts";
import { BorrilConnectionLost } from "./types.ts";
import { BorrilNotFoundError, BorrilValueError, isObject } from "./wire.ts";

export { PROTOCOL_VERSION } from "./wire.ts";

/** Version of the first line a host sends before speaking the wire protocol. */
export const HANDSHAKE_VERSION = 1;

const NATIVE_MAGIC = ["7f454c46", "cffaedfe", "cafebabe", "feedfacf"];
const AGENT_FILE = /\.(?:ts|mts|js|mjs|cjs)$/;

/** A user-facing error from loading or configuring the agent file. */
export class AgentFileError extends BorrilValueError {
  override name = "AgentFileError";
}

/** An agent found in the user's file, with the name and path it came from. */
export interface LoadedAgent {
  /** The agent. */
  readonly agent: Agent;
  /** The name it is exported under. */
  readonly name: string;
  /** The file, with symbolic links resolved. */
  readonly path: string;
}

/** The first line the host sends: what to run, or why the agent cannot be served. */
export type Handshake =
  | { readonly error: string }
  | {
      readonly borril_cli: number;
      readonly template_id: string;
      readonly session: string | null;
      readonly daemon_args: readonly string[];
    };

function splitTarget(target: string): [file: string, name: string] {
  const colon = target.lastIndexOf(":");
  const file = target.slice(0, colon);
  const name = target.slice(colon + 1);
  return colon > 0 && !name.includes("/") && AGENT_FILE.test(file) ? [file, name] : [target, ""];
}

function describeLoadError(error: unknown): string {
  if (!(error instanceof Error)) return String(error);
  if ("code" in error && error.code === "ENOENT") return error.message;
  const at =
    error instanceof SyntaxError ? /^(\S.*:\d+)\n/.exec(error.stack ?? "")?.[1] : undefined;
  return `${error.name}: ${error.message}${at ? ` (${at})` : ""}`;
}

function exportedAgents(module: Record<string, unknown>, path: string): Map<string, Agent> {
  const commonJs = "module.exports" in module || extname(path) === ".cjs";
  const names = commonJs && isObject(module.default) ? { ...module.default, ...module } : module;
  const found = new Map<string, Agent>();
  for (const name of Object.keys(names).sort()) {
    const value = names[name];
    if (value instanceof Agent && name !== "module.exports") found.set(name, value);
  }
  return found;
}

function nameOf(agent: Agent, agents: Map<string, Agent>): string {
  const names = [...agents].filter(([, value]) => value === agent).map(([name]) => name);
  return names.find((name) => name !== "default") ?? "default";
}

/**
 * Loads a TypeScript or JavaScript file and returns the agent it names or exports.
 *
 * @param target `FILE`, or `FILE:NAME` to pick one of several exports.
 * @param name The export to use, as `--agent` gives it.
 * @returns The agent. One exported both by name and as `default` counts once, under its name.
 * @throws {AgentFileError} The file does not exist, fails to load, or exports no agent, several
 *   agents, or something else under that name.
 */
export async function findAgent(target: string, name: string | null = null): Promise<LoadedAgent> {
  const [file, picked] = splitTarget(target);
  if (name && picked && name !== picked) {
    throw new AgentFileError(`${target} and --agent ${name} name different agents`);
  }
  const wanted = picked || name || "";
  if (!statSync(file, { throwIfNoEntry: false })?.isFile()) {
    throw new AgentFileError(`no such file: ${file}`);
  }
  const path = realpathSync(file);
  let module: Record<string, unknown>;
  try {
    module = await import(pathToFileURL(path).href);
  } catch (error) {
    throw new AgentFileError(`${file} failed to load: ${describeLoadError(error)}`, {
      cause: error,
    });
  }
  const agents = exportedAgents(module, path);
  if (wanted) {
    const agent = agents.get(wanted);
    if (agent === undefined) {
      throw new AgentFileError(`'${wanted}' in ${file} is not an Agent the file exports`);
    }
    return { agent, name: nameOf(agent, agents), path };
  }
  const [agent, ...others] = new Set(agents.values());
  if (agent === undefined) {
    throw new AgentFileError(
      `${file} exports no Agent; export one at the top level, ` +
        "e.g. `export const agent = new Agent({ ... })`",
    );
  }
  if (others.length > 0) {
    const names = [agent, ...others].map((value) => nameOf(value, agents)).sort();
    throw new AgentFileError(
      `${file} exports several agents (${names.join(", ")}); ` +
        `pick one with --agent NAME or ${file}:<name>`,
    );
  }
  return { agent, name: nameOf(agent, agents), path };
}

function checkDbPath(db: string, readOnly: boolean): string | null {
  if (db === ":memory:" || readOnly) return null;
  const parent = dirname(resolve(db.replace(/^~(?=\/|$)/, homedir())));
  if (!statSync(parent, { throwIfNoEntry: false })?.isDirectory()) {
    return `the directory for database ${db} does not exist; create ${parent}`;
  }
  try {
    accessSync(parent, constants.W_OK);
  } catch {
    return `the directory for database ${db} is not writable: ${parent}`;
  }
  return null;
}

function defaultUser(): string | null {
  return process.env.USER?.trim() || process.env.LOGNAME?.trim() || null;
}

/** Command-line overrides `prepare` applies to a loaded agent. */
export interface PrepareOptions {
  /** Database path, as `--db` gives it. */
  db?: string | null | undefined;
  /** Model override as `provider/model`. */
  model?: string | null | undefined;
  /** Database to use when neither the agent nor `db` nor `BORRIL_DB` names one. */
  defaultDb?: string | null | undefined;
  /** The interface only reads, so the database directory need not exist or be writable. */
  readOnly?: boolean | undefined;
}

/**
 * Applies command-line overrides to a loaded agent.
 *
 * An agent without a name of its own is named after its file and export, so its sessions are found
 * again on the next run.
 *
 * @param loaded The agent, from `findAgent`.
 * @param options The overrides.
 * @returns The agent's database, or `null` when it connects to a running daemon.
 * @throws {AgentFileError} An override is not valid or does not fit the agent.
 */
export function prepare(loaded: LoadedAgent, options: PrepareOptions = {}): string | null {
  const { agent } = loaded;
  if (!agent._named) {
    agent.templateId = slugify(`${basename(loaded.path, extname(loaded.path))}_${loaded.name}`);
  }
  if (options.model) {
    if (!options.model.includes("/")) {
      throw new AgentFileError(`--model must be provider/model, got '${options.model}'`);
    }
    agent.model = options.model;
  }
  const managed = agent._ownsClient && agent.client._managed.bin !== null;
  const starts = managed && agent.client._managed.stdio;
  if (options.db && !starts) {
    throw new AgentFileError(
      "--db needs an Agent that starts its own daemon; " +
        "this one connects to a running daemon, which owns its database",
    );
  }
  let db: string | null = null;
  if (starts) {
    const own = agent.client._managed.db;
    const inMemory = own === null || own === ":memory:";
    db = options.db || process.env.BORRIL_DB?.trim() || (inMemory && options.defaultDb) || null;
  }
  if (db !== null) {
    const problem = checkDbPath(db, options.readOnly ?? false);
    if (problem) throw new AgentFileError(problem);
    agent.client._managed.db = db;
  }
  return managed ? agent.client._managed.db : null;
}

function writeLine(fd: number, payload: object): void {
  let data = Buffer.from(`${JSON.stringify(payload)}\n`);
  while (data.length > 0) {
    try {
      data = data.subarray(writeSync(fd, data));
    } catch (error) {
      if (!(error instanceof Error && "code" in error && error.code === "EAGAIN")) throw error;
    }
  }
}

function isNative(path: string): boolean {
  let fd: number;
  try {
    if (!statSync(path).isFile()) return false;
    fd = openSync(path, "r");
  } catch {
    return false;
  }
  try {
    const magic = Buffer.alloc(4);
    readSync(fd, magic);
    return NATIVE_MAGIC.includes(magic.toString("hex"));
  } catch {
    return false;
  } finally {
    closeSync(fd);
  }
}

function isExecutable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * Finds the native `borril` binary, never a script of that name.
 *
 * Looks at `BORRIL_CLI_BIN`, then next to the `borrild` binary the SDK would use, then in the
 * platform package npm installs beside this one, then at each `borril` on `PATH` that is a native
 * executable.
 *
 * @returns The binary's path, or `null` when none is installed.
 */
export function findCliBin(): string | null {
  const named = process.env.BORRIL_CLI_BIN;
  if (named) return isNative(named) ? named : null;
  try {
    const sibling = join(dirname(realpathSync(_findBorrildBin())), "borril");
    if (isNative(sibling)) return sibling;
  } catch (error) {
    const missing = isObject(error) && error.code === "ENOENT";
    if (!missing && !(error instanceof BorrilNotFoundError)) throw error;
  }
  const bundled = _bundledBin("borril");
  if (bundled !== null && isNative(bundled)) return bundled;
  for (const entry of (process.env.PATH ?? "").split(delimiter)) {
    const candidate = join(entry || ".", "borril");
    if (isNative(candidate) && isExecutable(candidate)) return candidate;
  }
  return null;
}

/**
 * Builds the first line the host sends to the interface.
 *
 * @param agent The agent to serve.
 * @param session Session key to open, or `null` for the interface's own choice.
 * @returns The handshake, or one carrying an `error` when the agent cannot be served.
 */
export function handshake(agent: Agent, session: string | null): Handshake {
  const flags = agent.client._daemonFlags();
  if (flags === null || !agent._ownsClient) {
    return {
      error:
        "this Agent connects to a running daemon (socket or client option); " +
        "the terminal interface runs its own, so start the agent without them",
    };
  }
  return {
    borril_cli: HANDSHAKE_VERSION,
    template_id: agent.templateId,
    session,
    daemon_args: flags,
  };
}

/**
 * Registers the agent over the pipes and serves its tools until disconnected.
 *
 * @param agent The agent, not yet started. It can be started again afterwards.
 * @param readable Carries protocol frames from the interface.
 * @param writable Carries protocol frames to the interface.
 */
export async function serve(agent: Agent, readable: Readable, writable: Writable): Promise<void> {
  if (agent._started) await agent.close();
  await agent.client._overPipes(readable, writable, async () => {
    try {
      await agent.start();
      await agent.client._waitDisconnected();
    } finally {
      await agent.close().catch(() => undefined);
    }
  });
}

function duplicate(fd: number, flags: "r" | "w"): number | null {
  try {
    return openSync(`/dev/fd/${fd}`, flags);
  } catch {
    return null;
  }
}

function pointStdoutAtStderr(): void {
  closeSync(1);
  const stderr = fstatSync(2);
  if (!(stderr.isFIFO() || stderr.isCharacterDevice()) || duplicate(2, "w") === null) {
    openSync(devNull, "w");
  }
}

function takeStdio(): { readFd: number; writeFd: number } {
  const readFd = duplicate(0, "r");
  const writeFd = duplicate(1, "w");
  if (readFd === null) {
    const empty = new Duplex({ read() {}, write: (_chunk, _encoding, done) => done() });
    empty.push(null);
    Object.defineProperty(process, "stdin", { configurable: true, value: empty });
  } else {
    closeSync(0);
    openSync(devNull, "r");
  }
  if (writeFd !== null) pointStdoutAtStderr();
  Object.defineProperty(process, "stdout", { configurable: true, value: process.stderr });
  syncBuiltinESMExports();
  return { readFd: readFd ?? 0, writeFd: writeFd ?? 1 };
}

function errorText(error: unknown): string {
  return error instanceof Error ? `${error.name}: ${error.message}` : String(error);
}

function parseCommandLine(argv: readonly string[]) {
  const { values, positionals } = parseArgs({
    args: [...argv],
    allowPositionals: true,
    options: {
      agent: { type: "string" },
      model: { type: "string" },
      db: { type: "string" },
      "default-db": { type: "string" },
      session: { type: "string" },
      "line-repl": { type: "boolean", default: false },
      describe: { type: "boolean", default: false },
      "no-reasoning": { type: "boolean", default: false },
      "no-tools": { type: "boolean", default: false },
      "read-only": { type: "boolean", default: false },
    },
  });
  const [target, ...extra] = positionals;
  if (target === undefined) throw new AgentFileError("an agent FILE is required");
  if (extra.length > 0) throw new AgentFileError(`unexpected arguments: ${extra.join(" ")}`);
  return { ...values, target };
}

type CommandLine = ReturnType<typeof parseCommandLine>;

async function load(args: CommandLine): Promise<{ agent: Agent; db: string | null }> {
  const loaded = await findAgent(args.target, args.agent);
  const db = prepare(loaded, {
    db: args.db,
    model: args.model,
    defaultDb: args["default-db"],
    readOnly: args["read-only"] && !args["line-repl"],
  });
  return { agent: loaded.agent, db };
}

async function lineRepl(args: CommandLine): Promise<number> {
  const session = args.session || defaultUser();
  if (!session) {
    process.stderr.write(
      "borril: cannot tell your login name from $USER or $LOGNAME; pass --user ID\n",
    );
    return 2;
  }
  let agent: Agent;
  try {
    ({ agent } = await load(args));
  } catch (error) {
    if (!(error instanceof AgentFileError)) throw error;
    process.stderr.write(`borril: ${error.message}\n`);
    return 2;
  }
  await agent.repl({
    session,
    reasoning: !args["no-reasoning"],
    tools: !args["no-tools"],
  });
  return 0;
}

async function serveStdio(agent: Agent, readFd: number, writeFd: number): Promise<number> {
  const readable = new Socket({ fd: readFd, readable: true, writable: false });
  const writable = new Socket({ fd: writeFd, readable: false, writable: true });
  let gone = false;
  const leave = () => {
    if (!writable.writableEnded) gone = true;
  };
  const interrupt = () => {
    gone = true;
    readable.destroy();
  };
  readable.on("end", leave).on("error", leave);
  writable.on("error", leave);
  process.on("SIGINT", interrupt);
  try {
    await serve(agent, readable, writable);
  } catch (error) {
    if (gone || error instanceof BorrilConnectionLost) return 0;
    process.stderr.write(`borril: ${errorText(error)}\n`);
    return 1;
  } finally {
    process.off("SIGINT", interrupt);
  }
  return 0;
}

/**
 * Loads the agent file named on the command line and serves it to the interface.
 *
 * With `--line-repl` it runs the agent's plain line chat in this process instead, for the
 * interface's `repl` when input is not a terminal. With `--describe` it prints the agent's
 * template and database as JSON and returns. Without `--session`, the agent opens for the login
 * name in `USER` or `LOGNAME`.
 *
 * Except with `--line-repl`, it takes over this process's stdin and stdout for good.
 *
 * @param argv Arguments without the program name.
 * @returns The exit status: 0 after a clean disconnect or when the interface closes the
 *   connection, 2 when the agent cannot be loaded.
 */
export async function main(argv: readonly string[] = process.argv.slice(2)): Promise<number> {
  let args: CommandLine;
  try {
    args = parseCommandLine(argv);
  } catch (error) {
    process.stderr.write(`borril: ${error instanceof Error ? error.message : error}\n`);
    return 2;
  }
  if (args["line-repl"]) return lineRepl(args);
  const { readFd, writeFd } = takeStdio();
  let loaded: Awaited<ReturnType<typeof load>>;
  try {
    loaded = await load(args);
  } catch (error) {
    writeLine(writeFd, {
      error: error instanceof AgentFileError ? error.message : errorText(error),
    });
    return 2;
  }
  const { agent, db } = loaded;
  if (args.describe) {
    writeLine(writeFd, { template_id: agent.templateId, db });
    return 0;
  }
  const hello = handshake(agent, args.session || defaultUser());
  writeLine(writeFd, hello);
  return "error" in hello ? 2 : serveStdio(agent, readFd, writeFd);
}

/** Options of `runAttached`. */
export interface AttachOptions {
  /** Session key, or `null` for the interface's own choice. */
  session: string | null;
  /** Show the model's reasoning. */
  reasoning: boolean;
  /** Show tool calls. */
  tools: boolean;
  /** What the banner calls the agent. */
  label: string;
}

/**
 * Runs the native interface as a child of this process, serving the agent to it.
 *
 * @param agent The agent, not yet started.
 * @param cli The native `borril` binary.
 * @param options The session, what to show, and the agent's label.
 * @returns The interface's exit status.
 */
export async function runAttached(
  agent: Agent,
  cli: string,
  options: AttachOptions,
): Promise<number> {
  const args = ["attach", "--wire-in", "3", "--wire-out", "4", "--label", options.label];
  if (!options.reasoning) args.push("--no-reasoning");
  if (!options.tools) args.push("--no-tools");
  const child = spawn(cli, args, { stdio: ["inherit", "inherit", "inherit", "pipe", "pipe"] });
  const exited = Promise.withResolvers<number>();
  child.once("error", exited.reject);
  child.once("exit", (code, signal) => {
    exited.resolve(code ?? 128 + (signal === null ? 0 : osConstants.signals[signal]));
  });
  const toCli = child.stdio[3];
  const fromCli = child.stdio[4];
  if (!(toCli instanceof Duplex) || !(fromCli instanceof Duplex)) return exited.promise;
  const interrupt = () => child.kill("SIGTERM");
  let served: Promise<void> | undefined;
  let running = true;
  let failure: unknown = null;
  process.on("SIGINT", interrupt);
  try {
    toCli.on("error", () => undefined);
    fromCli.on("error", () => undefined);
    toCli.write(`${JSON.stringify(handshake(agent, options.session))}\n`);
    served = serve(agent, fromCli, toCli).catch((error: unknown) => {
      if (running && !(error instanceof BorrilConnectionLost)) failure = error;
    });
    const status = await exited.promise;
    if (failure !== null) throw failure;
    return status;
  } finally {
    running = false;
    fromCli.destroy();
    toCli.destroy();
    await served;
    process.off("SIGINT", interrupt);
  }
}

/**
 * Returns the native interface binary when `agent.repl()` can hand over to it.
 *
 * It can when stdin and stdout are terminals, the agent has not started and starts its own daemon,
 * `BORRIL_REPL` is not `line`, and the binary is installed.
 *
 * @param agent The agent.
 * @returns The binary's path, or `null` to use the SDK's own line chat.
 */
export function canAttach(agent: Agent): string | null {
  if (["line", "python"].includes((process.env.BORRIL_REPL ?? "").toLowerCase())) return null;
  if (agent._started || !agent._ownsClient) return null;
  if (agent.client._daemonFlags() === null) return null;
  if (!(isatty(0) && isatty(1))) return null;
  return findCliBin();
}

function isMain(): boolean {
  const script = process.argv[1];
  if (script === undefined) return false;
  try {
    return realpathSync(script) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isMain()) {
  main().then(
    (status) => process.exit(status),
    (error: unknown) => {
      process.stderr.write(`borril: ${errorText(error)}\n`);
      process.exit(1);
    },
  );
}
