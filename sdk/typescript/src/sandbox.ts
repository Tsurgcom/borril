import { fileURLToPath } from "node:url";
import { inspect } from "node:util";
import { type ConstructorOptions, type OptionNames, refuseUnknownOptions } from "./options.ts";
import { brand, hasBrand } from "./schema.ts";
import { BorrilValueError } from "./wire.ts";

const U32_MAX = 2 ** 32 - 1;

const LIMITS = {
  cpuSecs: ["--sandbox-cpu-secs", Number.MAX_SAFE_INTEGER],
  memoryMib: ["--sandbox-memory-mib", Number.MAX_SAFE_INTEGER],
  maxProcs: ["--sandbox-max-procs", U32_MAX],
  maxFileMib: ["--sandbox-max-file-mib", Number.MAX_SAFE_INTEGER],
  maxOpenFiles: ["--sandbox-max-open-files", U32_MAX],
  quotaMib: ["--sandbox-quota-mib", Number.MAX_SAFE_INTEGER],
  expireDays: ["--sandbox-expire-days", Number.MAX_SAFE_INTEGER],
} as const;

const PATHS = {
  cgroup: "--sandbox-cgroup",
  root: "--sandbox-root",
  bwrap: "--sandbox-bwrap",
} as const;

const OPTION_NAMES: OptionNames<ConstructorOptions<typeof Sandbox>> = {
  network: true,
  cpuSecs: true,
  memoryMib: true,
  maxProcs: true,
  maxFileMib: true,
  maxOpenFiles: true,
  quotaMib: true,
  expireDays: true,
  cgroup: true,
  root: true,
  bwrap: true,
  readOnlyPaths: true,
};

const OWNED_PATHS = ["/proc", "/dev", "/workspace"];

function limit(name: keyof typeof LIMITS, value: unknown): number | null {
  if (value === null || value === undefined) return null;
  const most = LIMITS[name][1];
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new TypeError(`${name} must be a whole number or null`);
  }
  if (value < 0) throw new BorrilValueError(`${name} must not be negative (0 means no limit)`);
  if (value > most) throw new BorrilValueError(`${name} must be at most ${most}`);
  return value;
}

function pathText(name: string, value: unknown): string {
  if (value instanceof URL) return fileURLToPath(value);
  if (typeof value !== "string") throw new TypeError(`${name} must be a path`);
  return value;
}

function path(name: keyof typeof PATHS, value: unknown): string | null {
  if (value === null || value === undefined) return null;
  const text = pathText(name, value);
  if (text === "") throw new BorrilValueError(`${name} must not be empty`);
  return text;
}

function readOnlyPath(value: unknown): string {
  const text = pathText("a read-only path", value);
  const parts = text.split("/").filter((part) => part !== "" && part !== ".");
  const absolute = text.startsWith("/");
  const normal = `${absolute ? "/" : ""}${parts.join("/")}` || ".";
  const shown = inspect(normal);
  if (!absolute) throw new BorrilValueError(`read-only path ${shown} must be absolute`);
  if (parts.includes("..")) {
    throw new BorrilValueError(`read-only path ${shown} must not contain '..'`);
  }
  if (
    normal === "/" ||
    normal === "/tmp" ||
    OWNED_PATHS.some((owned) => normal === owned || normal.startsWith(`${owned}/`))
  ) {
    throw new BorrilValueError(`read-only path ${shown} is one the sandbox mounts itself`);
  }
  return normal;
}

/**
 * Settings for the built-in sandbox of the daemon an agent starts.
 *
 * The daemon applies them to every agent that enables the `sandbox` or `sandbox-net` plugin. A
 * limit left out keeps the daemon's default, and `0` turns it off.
 *
 * To put files into a session's workspace, or read what the agent left there, use the directory
 * `Session.workspace()` returns.
 *
 * @example
 * ```ts
 * new Agent({
 *   model: "anthropic/claude-sonnet-5-5",
 *   plugins: ["sandbox"],
 *   sandbox: new Sandbox({
 *     cpuSecs: 30,
 *     memoryMib: 512,
 *     quotaMib: 200,
 *     readOnlyPaths: ["/home/me/src/project"],
 *   }),
 * });
 * ```
 */
export class Sandbox {
  static {
    brand(Sandbox, "Sandbox");
  }

  /**
   * Whether the `sandbox-net` plugin is offered, whose commands can use the host network. Agents
   * still choose it with `plugins: ["sandbox-net"]`; `sandbox` stays offline either way. A daemon
   * started without it rejects agents that enable `sandbox-net`.
   */
  readonly network: boolean;
  /** CPU seconds each process of a command may use, or `null`. */
  readonly cpuSecs: number | null;
  /** Memory each process may use, in MiB, or `null`. */
  readonly memoryMib: number | null;
  /** Processes and threads a command may run, or `null`. */
  readonly maxProcs: number | null;
  /** Largest file a command may write, in MiB, or `null`. */
  readonly maxFileMib: number | null;
  /** Files each process may hold open, or `null`. */
  readonly maxOpenFiles: number | null;
  /** Most a workspace may hold, in MiB, or `null`. */
  readonly quotaMib: number | null;
  /** Days a workspace may go unused before it is removed, or `null`. */
  readonly expireDays: number | null;
  /**
   * A delegated cgroup v2 directory to run each command in its own cgroup under, for whole-command
   * memory and process caps, or `null`.
   */
  readonly cgroup: string | null;
  /**
   * Directory for the workspaces. `null` means `<db>.sandbox`, or a temporary directory for an
   * in-memory database.
   */
  readonly root: string | null;
  /** The `bwrap` executable, by path or by name on `PATH`, or `null`. */
  readonly bwrap: string | null;
  /** Absolute host paths mounted read-only at the same place inside the sandbox. */
  readonly readOnlyPaths: readonly string[];

  /**
   * Creates sandbox settings.
   *
   * @param options.network Offer the `sandbox-net` plugin. Off by default.
   * @param options.cpuSecs CPU seconds each process of a command may use.
   * @param options.memoryMib Memory each process may use, in MiB.
   * @param options.maxProcs Processes and threads a command may run.
   * @param options.maxFileMib Largest file a command may write, in MiB.
   * @param options.maxOpenFiles Files each process may hold open.
   * @param options.quotaMib Most a workspace may hold, in MiB.
   * @param options.expireDays Days a workspace may go unused before it is removed.
   * @param options.cgroup A delegated cgroup v2 directory for whole-command caps.
   * @param options.root Directory for the workspaces.
   * @param options.bwrap The `bwrap` executable, by path or by name on `PATH`.
   * @param options.readOnlyPaths Absolute host paths mounted read-only at the same place inside the
   *   sandbox, such as a project the agent may read but not change, or a toolchain under `/opt`.
   *   Paths under `/tmp` work; `/`, `/tmp` itself, paths under `/proc`, `/dev` or `/workspace`, and
   *   paths that hold the workspace root or lie inside it are refused.
   * @throws {TypeError} An option has the wrong type.
   * @throws {BorrilValueError} A limit is out of range, or a path is empty or refused.
   */
  constructor(
    options: {
      network?: boolean;
      cpuSecs?: number | null;
      memoryMib?: number | null;
      maxProcs?: number | null;
      maxFileMib?: number | null;
      maxOpenFiles?: number | null;
      quotaMib?: number | null;
      expireDays?: number | null;
      cgroup?: string | URL | null;
      root?: string | URL | null;
      bwrap?: string | URL | null;
      readOnlyPaths?: readonly (string | URL)[];
    } = {},
  ) {
    refuseUnknownOptions("Sandbox", options, OPTION_NAMES);
    const readOnlyPaths: unknown = options.readOnlyPaths ?? [];
    if (!Array.isArray(readOnlyPaths)) {
      throw new TypeError("readOnlyPaths must be a list of paths");
    }
    this.readOnlyPaths = readOnlyPaths.map(readOnlyPath);
    const network: unknown = options.network ?? false;
    if (typeof network !== "boolean") throw new TypeError("network must be true or false");
    this.network = network;
    this.cpuSecs = limit("cpuSecs", options.cpuSecs);
    this.memoryMib = limit("memoryMib", options.memoryMib);
    this.maxProcs = limit("maxProcs", options.maxProcs);
    this.maxFileMib = limit("maxFileMib", options.maxFileMib);
    this.maxOpenFiles = limit("maxOpenFiles", options.maxOpenFiles);
    this.quotaMib = limit("quotaMib", options.quotaMib);
    this.expireDays = limit("expireDays", options.expireDays);
    this.cgroup = path("cgroup", options.cgroup);
    this.root = path("root", options.root);
    this.bwrap = path("bwrap", options.bwrap);
  }

  /**
   * Returns the `borrild` command-line flags for these settings.
   *
   * @returns The flags, such as `["--sandbox-cpu-secs", "30"]`.
   */
  toArgs(): string[] {
    const args: string[] = [];
    if (this.network) args.push("--sandbox-network");
    for (const name of Object.keys(LIMITS) as (keyof typeof LIMITS)[]) {
      const value = this[name];
      if (value !== null) args.push(LIMITS[name][0], String(value));
    }
    for (const name of Object.keys(PATHS) as (keyof typeof PATHS)[]) {
      const value = this[name];
      if (value !== null) args.push(PATHS[name], value);
    }
    for (const mounted of this.readOnlyPaths) args.push("--sandbox-read-only", mounted);
    return args;
  }
}

/**
 * Returns whether a value is a `Sandbox`, from any copy of this package.
 *
 * @internal
 */
export function isSandbox(value: unknown): value is Sandbox {
  return hasBrand(value, "Sandbox");
}
