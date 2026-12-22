import { createHash } from "node:crypto";
import { lstatSync, readdirSync, readFileSync, statSync } from "node:fs";
import { basename, dirname, extname, join, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { inspect, isDeepStrictEqual } from "node:util";
import { type OptionNames, refuseUnknownOptions } from "./options.ts";
import { brand, hasBrand, shown } from "./schema.ts";
import { BorrilNotFoundError, BorrilValueError, isObject } from "./wire.ts";

/** A skill, or the path of a skill directory or of a directory of skill directories. */
export type SkillSource = Skill | string | URL;

const NAME_RE = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;
export const MAX_SKILL_BYTES = 16 * 1024;
export const MAX_RESOURCE_BYTES = 64 * 1024;
export const MAX_RESOURCE_FILES = 64;
export const MAX_RESOURCE_DEPTH = 4;
export const MAX_RESOURCES_TOTAL = 8 * 1024 * 1024;
export const RESOURCE_DIRS = ["assets", "references"];
export const RESOURCE_SUFFIXES = [
  ".md",
  ".txt",
  ".json",
  ".yaml",
  ".yml",
  ".toml",
  ".csv",
  ".tsv",
  ".xml",
];

/** The fields of a `Skill`. */
export interface SkillOptions {
  /** Identifier the model uses to load the skill. */
  readonly name: string;
  /**
   * What the skill does and when to use it. The model decides whether to load
   * the skill from this text.
   */
  readonly description: string;
  /** Markdown body the model follows once the skill is loaded. */
  readonly instructions: string;
  /** Version recorded with the skill. Defaults to `"1.0.0"`. */
  readonly version?: string | null;
  /**
   * Text files the model can read on demand, keyed by skill-relative path such
   * as `references/api.md`. At most 64 files of 64 KiB each.
   */
  readonly resources?: Readonly<Record<string, string>> | null;
}

const OPTION_NAMES: OptionNames<SkillOptions> = {
  name: true,
  description: true,
  instructions: true,
  version: true,
  resources: true,
};

/**
 * Instructions the agent can follow for one kind of task.
 *
 * An agent sees each skill's name and description. By default the full
 * instructions are loaded only when the model asks for them with the built-in
 * `load_skill` tool. A pinned skill's instructions are always in the prompt
 * instead. Most skills are written as a directory holding a `SKILL.md` file in
 * the Agent Skills format and passed to `new Agent({ skills })` by path.
 *
 * A skill can carry text resources, such as reference documents. They are not
 * put in the prompt: when the model loads the skill it sees their paths, and it
 * reads one with the built-in `read_skill_resource` tool.
 *
 * Registering a changed skill under the same name, for example after editing
 * its `SKILL.md`, adds a new version on the daemon instead of changing the old
 * one. Agents started afterwards use the new version. A session already loaded
 * in the daemon keeps the versions it loaded with until it hibernates.
 * Instructions the model already loaded with `load_skill` stay in the
 * conversation as they were. A pinned skill is part of the prompt prefix, so a
 * session first sees its new version when it loads again after hibernating.
 * Earlier messages are never rewritten, but that one request can't reuse the
 * cached prefix.
 *
 * @example
 * ```ts
 * const review = new Skill({
 *   name: "code-review",
 *   description: "Review a diff for bugs. Use when asked for a review.",
 *   instructions: "Read the whole diff before commenting. ...",
 * });
 * const agent = new Agent({ model, skills: [review, "./skills"] });
 * ```
 */
export class Skill {
  static {
    brand(Skill, "Skill");
  }

  /** Identifier the model uses to load the skill. */
  readonly name: string;
  /** What the skill does and when to use it. */
  readonly description: string;
  /** Markdown body the model follows once the skill is loaded. */
  readonly instructions: string;
  /** Version recorded with the skill. */
  readonly version: string;
  /** Text files the model can read on demand, keyed by path and sorted by it. */
  readonly resources: Readonly<Record<string, string>>;
  /** @internal */
  _path: string | null = null;

  /**
   * Creates a skill from its fields.
   *
   * @param options - The skill's name, description, instructions and resources.
   * @throws {BorrilValueError} A field is empty, or the resources break the size limits.
   * @throws {TypeError} The options are missing, or a resource is not text.
   */
  constructor(options: SkillOptions) {
    if (!isObject(options)) {
      throw new TypeError(
        "a skill needs a name, a description and instructions; Skill.fromPath reads one from " +
          `a directory, got ${shown(options)}`,
      );
    }
    refuseUnknownOptions("Skill", options, OPTION_NAMES);
    for (const field of ["name", "description", "instructions"] as const) {
      if (!strip(String(options[field] ?? ""))) {
        throw new BorrilValueError(`skill ${field} must not be empty`);
      }
    }
    this.name = options.name;
    this.description = options.description;
    this.instructions = options.instructions;
    this.version = options.version ?? "1.0.0";
    const resources = Object.entries(options.resources ?? {}).sort(([a], [b]) =>
      compareCodePoints(a, b),
    );
    if (resources.length > MAX_RESOURCE_FILES) {
      throw new BorrilValueError(
        `skill ${this.name} has more than ${MAX_RESOURCE_FILES} resources`,
      );
    }
    for (const [path, text] of resources) {
      if (typeof text !== "string") {
        throw new TypeError("skill resources map string paths to string contents");
      }
      if (Buffer.byteLength(text, "utf8") > MAX_RESOURCE_BYTES) {
        throw new BorrilValueError(`skill resource ${path} exceeds ${MAX_RESOURCE_BYTES} bytes`);
      }
    }
    this.resources = Object.freeze(Object.fromEntries(resources));
  }

  /**
   * Reads one skill from a directory containing `SKILL.md`.
   *
   * `SKILL.md` starts with YAML frontmatter between `---` lines holding `name`
   * and `description`, followed by the Markdown instructions. Other frontmatter
   * keys are ignored. The name, description and size limits match Borril's Rust
   * loader. The frontmatter parser handles plain, quoted and block scalars but
   * is not a full YAML parser.
   *
   * The skill remembers its directory. An `Agent` reads it from there again when
   * it starts, and a client when it reconnects to the daemon, so edits made
   * since are registered as a new version.
   *
   * Text files under `assets/` and `references/` become the skill's resources,
   * with the same rules as Borril's Rust loader: files ending in `.md`, `.txt`,
   * `.json`, `.yaml`, `.yml`, `.toml`, `.csv`, `.tsv` or `.xml`, at most four
   * directories deep, skipping hidden names. Other files are ignored.
   *
   * @param path - The skill directory, or its `SKILL.md` file.
   * @returns The parsed skill.
   * @throws {BorrilValueError} The file is missing required frontmatter, the
   *   name is not a lowercase hyphenated identifier of at most 64 characters
   *   matching its directory, the description is empty or longer than 1024
   *   characters, the instructions are empty, the file is larger than 16 KiB, or
   *   a resource is a symlink, is not UTF-8, or breaks the size limits.
   * @throws {BorrilNotFoundError} The file does not exist.
   */
  static fromPath(path: string | URL): Skill {
    let file = normalize(pathString(path));
    if (isDirectory(file)) {
      file = join(file, "SKILL.md");
    }
    const data = readBytes(file);
    if (data.length > MAX_SKILL_BYTES) {
      throw new BorrilValueError(`${file}: file exceeds ${MAX_SKILL_BYTES} bytes`);
    }
    const [fields, body] = splitFrontmatter(decodeUtf8(data, file), file);
    const name = fields.get("name") ?? "";
    const directory = dirname(resolve(file));
    if (name.length > 64 || !NAME_RE.test(name) || name !== basename(directory)) {
      throw new BorrilValueError(
        `${file}: name must match its directory and be a lowercase ` +
          "hyphenated identifier of at most 64 characters",
      );
    }
    const rawDescription = strip(fields.get("description") ?? "");
    const description = rawDescription.split(SPACES_RE).join(" ");
    if (!description || [...rawDescription].length > 1024) {
      throw new BorrilValueError(`${file}: description must contain 1-1024 characters`);
    }
    if (!body) {
      throw new BorrilValueError(`${file}: skill instructions are empty`);
    }
    const skill = new Skill({
      name,
      description,
      instructions: body,
      resources: readResources(dirname(file)),
    });
    skill._path = directory;
    return skill;
  }

  /**
   * Reads every skill at a path.
   *
   * @param path - A skill directory containing `SKILL.md`, its `SKILL.md` file,
   *   or a directory whose subdirectories are skill directories.
   * @returns The skills, sorted by directory name.
   * @throws {BorrilValueError} No skill was found, or a skill is invalid.
   */
  static discover(path: string | URL): Skill[] {
    const root = normalize(pathString(path));
    if (isFile(root) || isFile(join(root, "SKILL.md"))) {
      return [Skill.fromPath(root)];
    }
    if (!isDirectory(root)) {
      throw new BorrilValueError(`${resolve(root)}: not a skill directory`);
    }
    const skills = readdirSync(root)
      .sort(compareCodePoints)
      .map((name) => join(root, name))
      .filter((child) => isDirectory(child) && isFile(join(child, "SKILL.md")))
      .map((child) => Skill.fromPath(child));
    if (skills.length === 0) {
      throw new BorrilValueError(`${resolve(root)}: no SKILL.md found in it or its subdirectories`);
    }
    return skills;
  }

  /** Hex SHA-256 of the instructions, checked by the daemon. */
  get sha256(): string {
    return createHash("sha256").update(this.instructions, "utf8").digest("hex");
  }

  /**
   * Returns the `registry.register_skill` parameters for this skill.
   *
   * @returns The wire parameters.
   */
  toWire(): Record<string, unknown> {
    const wire: Record<string, unknown> = {
      id: this.name,
      version: this.version,
      summary: this.description,
      body_md: this.instructions,
      sha256: this.sha256,
    };
    if (Object.keys(this.resources).length > 0) {
      wire.resources = { ...this.resources };
    }
    return wire;
  }
}

/**
 * Resolves skill objects and paths into available and pinned skills.
 *
 * Pinned skills are resolved first, so an available skill with the same name
 * must be identical to the pinned one.
 *
 * @param available - Skills or paths of skills the model can load on demand.
 * @param pinned - Skills or paths of skills always included in the prompt.
 * @returns The available skills and the pinned skills.
 * @throws {BorrilValueError} No skill is found at a path, a skill is invalid, or
 *   two different skills share a name.
 * @throws {TypeError} A source is not a `Skill` or a path.
 */
export function resolveSkills(
  available: SkillSource | Iterable<SkillSource>,
  pinned: SkillSource | Iterable<SkillSource> = [],
): [available: Skill[], pinned: Skill[]] {
  const pinnedSkills = dedupe(expand(pinned), new Map());
  const seen = new Map(pinnedSkills.map((skill) => [skill.name, skill]));
  return [dedupe(expand(available), seen), pinnedSkills];
}

/**
 * Returns whether a value is a `Skill`, from any copy of this package.
 *
 * @internal
 */
export function isSkill(value: unknown): value is Skill {
  return hasBrand(value, "Skill");
}

function expand(sources: SkillSource | Iterable<SkillSource>): Skill[] {
  const list =
    typeof sources === "string" || sources instanceof URL || isSkill(sources) ? [sources] : sources;
  const out: Skill[] = [];
  for (const source of list) {
    if (isSkill(source)) {
      out.push(source);
    } else if (typeof source === "string" || (source as unknown) instanceof URL) {
      out.push(...Skill.discover(source));
    } else {
      throw new TypeError(`expected a Skill or a path, got ${shown(source)}`);
    }
  }
  return out;
}

function dedupe(skills: Skill[], seen: Map<string, Skill>): Skill[] {
  const out: Skill[] = [];
  for (const skill of skills) {
    const existing = seen.get(skill.name);
    if (existing === undefined) {
      seen.set(skill.name, skill);
      out.push(skill);
    } else if (existing !== skill && !isDeepStrictEqual(existing.toWire(), skill.toWire())) {
      const origin = ({ _path }: Skill) => _path ?? "a Skill built in code";
      throw new BorrilValueError(
        `two different skills are named '${skill.name}', ` +
          `from ${origin(existing)} and from ${origin(skill)}`,
      );
    }
  }
  return out;
}

function readResources(skillDir: string): Record<string, string> {
  const resources = new Map<string, string>();
  let total = 0;

  const walk = (directory: string, prefix: string, depth: number): void => {
    for (const name of readdirSync(directory).sort(compareCodePoints)) {
      if (name.startsWith(".") || [...name].some((c) => c < " " || "\\`\x7f".includes(c))) {
        continue;
      }
      const entry = join(directory, name);
      const path = `${prefix}/${name}`;
      const stat = lstatSync(entry);
      if (stat.isSymbolicLink()) {
        throw new BorrilValueError(`${entry}: symlinked skill resources are not supported`);
      }
      if (stat.isDirectory()) {
        if (depth >= MAX_RESOURCE_DEPTH) {
          throw new BorrilValueError(`${entry}: skill resource directory nesting is too deep`);
        }
        walk(entry, path, depth + 1);
      } else if (stat.isFile() && RESOURCE_SUFFIXES.includes(extname(name).toLowerCase())) {
        if (resources.size >= MAX_RESOURCE_FILES) {
          throw new BorrilValueError(
            `${entry}: skill has more than ${MAX_RESOURCE_FILES} resources`,
          );
        }
        if (Buffer.byteLength(path, "utf8") > 220 || path.includes('"')) {
          throw new BorrilValueError(
            `${entry}: resource path must be at most 220 bytes and contain no double quotes`,
          );
        }
        const data = readBytes(entry);
        if (data.length > MAX_RESOURCE_BYTES) {
          throw new BorrilValueError(`${entry}: file exceeds ${MAX_RESOURCE_BYTES} bytes`);
        }
        total += data.length;
        if (total > MAX_RESOURCES_TOTAL) {
          throw new BorrilValueError(`${skillDir}: resources exceed ${MAX_RESOURCES_TOTAL} bytes`);
        }
        resources.set(path, decodeUtf8(data, entry));
      }
    }
  };

  for (const folder of RESOURCE_DIRS) {
    const path = join(skillDir, folder);
    const stat = lstatSync(path, { throwIfNoEntry: false });
    if (stat === undefined) {
      continue;
    }
    if (!stat.isDirectory()) {
      throw new BorrilValueError(`${path}: resource directory must be a real directory`);
    }
    walk(path, folder, 1);
  }
  return Object.fromEntries(resources);
}

function splitFrontmatter(source: string, file: string): [Map<string, string>, string] {
  const lines = splitLines(source.startsWith("\ufeff") ? source.slice(1) : source);
  if (lines[0] === undefined || stripEol(lines[0]) !== "---") {
    throw new BorrilValueError(`${file}: expected YAML frontmatter starting with ---`);
  }
  const end = lines.findIndex((line, index) => index > 0 && stripEol(line) === "---");
  if (end < 0) {
    throw new BorrilValueError(`${file}: missing closing frontmatter delimiter`);
  }
  return [parseFrontmatter(lines.slice(1, end), file), strip(lines.slice(end + 1).join(""))];
}

function parseFrontmatter(lines: string[], file: string): Map<string, string> {
  const entries: [string, string[]][] = [];
  for (const raw of lines) {
    const line = stripEol(raw);
    const text = strip(line);
    if (!text || text.startsWith("#")) {
      continue;
    }
    if (line.startsWith(" ") || line.startsWith("\t")) {
      entries.at(-1)?.[1].push(text);
      continue;
    }
    const colon = line.indexOf(":");
    if (colon < 0) {
      throw new BorrilValueError(`${file}: invalid frontmatter line ${inspect(line)}`);
    }
    const value = strip(line.slice(colon + 1));
    entries.push([strip(line.slice(0, colon)), value ? [value] : []]);
  }
  const fields = new Map(entries.map(([key, parts]) => [key, scalar(parts)]));
  for (const [key, parts] of entries) {
    const plain = parts[0] !== undefined && !/^['"|>]/.test(parts[0]);
    if ((key === "name" || key === "description") && plain && fields.get(key)?.includes(": ")) {
      throw new BorrilValueError(`${file}: quote the ${key} value, it contains ': '`);
    }
  }
  return fields;
}

function scalar(parts: string[]): string {
  if (parts[0] !== undefined && /^[|>][+-]?$/.test(parts[0])) {
    return parts.slice(1).join(" ");
  }
  const text = parts.join(" ");
  const double = DOUBLE_QUOTED_RE.exec(text)?.[1];
  if (double !== undefined) {
    try {
      return String(JSON.parse(double));
    } catch {
      return double.slice(1, -1);
    }
  }
  const single = SINGLE_QUOTED_RE.exec(text)?.[1];
  if (single !== undefined) {
    return single.replaceAll("''", "'");
  }
  return text.split(COMMENT_RE, 1)[0] ?? "";
}

const SPACE =
  "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const SPACES_RE = new RegExp(`${SPACE}+`);
const EDGES_RE = new RegExp(`^${SPACE}+|${SPACE}+$`, "g");
const COMMENT_RE = new RegExp(`${SPACE}+#`);
const DOUBLE_QUOTED_RE = new RegExp(`^("(?:[^"\\\\]|\\\\[^\\n])*")${SPACE}*(?:#[^\\n]*)?$`);
const SINGLE_QUOTED_RE = new RegExp(`^'((?:[^']|'')*)'${SPACE}*(?:#[^\\n]*)?$`);
const LINE_END = "\\n\\r\\v\\f\\x1c-\\x1e\\x85\\u2028\\u2029";
const LINES_RE = new RegExp(`[^${LINE_END}]*(?:\\r\\n|[${LINE_END}]|$)`, "g");

/** @internal */
export function strip(text: string): string {
  return text.replace(EDGES_RE, "");
}

function splitLines(text: string): string[] {
  return (text.match(LINES_RE) ?? []).filter((line) => line !== "");
}

function stripEol(line: string): string {
  return line.replace(/[\r\n]+$/, "");
}

/** @internal */
export function compareCodePoints(a: string, b: string): number {
  return Buffer.compare(Buffer.from(a, "utf8"), Buffer.from(b, "utf8"));
}

/** @internal */
export function pathString(path: string | URL): string {
  return typeof path === "string" ? path : fileURLToPath(path);
}

/** @internal */
export function isDirectory(path: string): boolean {
  try {
    return statSync(path).isDirectory();
  } catch {
    return false;
  }
}

/** @internal */
export function isFile(path: string): boolean {
  try {
    return statSync(path).isFile();
  } catch {
    return false;
  }
}

/** @internal */
export function readBytes(file: string): Buffer {
  try {
    return readFileSync(file);
  } catch (error) {
    if (error instanceof Error && (error as NodeJS.ErrnoException).code === "ENOENT") {
      throw new BorrilNotFoundError(`${file}: no such file`, { cause: error });
    }
    throw error;
  }
}

/** @internal */
export function decodeUtf8(data: Uint8Array, file: string): string {
  try {
    return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(data);
  } catch (error) {
    throw new BorrilValueError(`${file}: skill files must be UTF-8 text`, { cause: error });
  }
}
