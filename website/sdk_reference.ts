import { execFileSync } from "node:child_process";
import { globSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import type { Plugin } from "vite";
import { gitConfig, githubUrl } from "./src/lib/shared";
import { readTypeScript } from "./typescript_reference";

const ROOT = import.meta.dirname;
const HEADING = /^(#{2,6}) `([\w.]+)(\(\))?`(?: \[#[\w-]+\])?$/;
const LINKABLE =
  /^---\n[\s\S]*?\n---\n|```[\s\S]*?```|\[(?:`[^`]*`|[^\]`])*\]\(([^)]*)\)|`([\w.]+)(\(\))?`/g;

/** One public name of an SDK. */
export interface ReferenceEntry {
  /** The name, such as `Agent` or `Agent.run`. */
  key: string;
  /** Names that belong together, such as those of one source file. */
  group: string;
  /** What it is. A new name goes next to one of the same kind in its group. */
  kind: string;
  callable: boolean;
  /** Its description as MDX. A link to another name has the target `ref:Name`. */
  body: string;
  /** Where it is defined, such as `sdk/python/borril/agent.py#L10`. */
  source?: string;
}

/** What a generator reads from an SDK. */
export interface Reference {
  /** Every public name in source order, with members after their owner. */
  entries: ReferenceEntry[];
  /** Text that replaces a tag such as `<EventFields />`. */
  fragments: Record<string, string>;
}

interface Section {
  page: string;
  depth: number;
  title: string;
  text: string;
  id: string;
  entry?: ReferenceEntry;
  short?: boolean;
  placed?: boolean;
}

function slugger(): (text: string) => string {
  const seen = new Map<string, number>();
  return (text) => {
    const [, custom] = / \[#([\w-]+)\]$/.exec(text) ?? [];
    const slug =
      custom ??
      text
        .toLowerCase()
        .replace(/[^\p{L}\p{N}\p{M}_\- ]/gu, "")
        .replaceAll(" ", "-");
    let unique = slug;
    let count = seen.get(slug) ?? 0;
    while (seen.has(unique)) {
      count += 1;
      unique = `${slug}-${count}`;
    }
    seen.set(slug, count);
    seen.set(unique, 0);
    return custom ?? unique;
  };
}

function ownerOf(key: string): string {
  return key.includes(".") ? key.slice(0, key.indexOf(".")) : "";
}

function sourceLine({ source }: ReferenceEntry): string {
  if (!source) return "";
  const [file = ""] = source.split("#");
  const commit = process.env.GITHUB_SHA ?? gitConfig.branch;
  return `\n**Source** [\`${file}\`](${githubUrl}/blob/${commit}/${source})\n`;
}

class Pages {
  readonly entries: ReadonlyMap<string, ReferenceEntry>;
  readonly sections: Section[] = [];
  readonly found = new Map<ReferenceEntry | undefined, Section>();

  constructor(entries: readonly ReferenceEntry[]) {
    this.entries = new Map(entries.map((entry) => [entry.key, entry]));
  }

  read(page: string, content: string): void {
    const slug = slugger();
    let section: Section = { page, depth: 0, title: "", text: "", id: "" };
    let owner = { name: "", depth: 9 };
    let fenced = false;
    this.sections.push(section);
    for (const line of content.trimEnd().split("\n")) {
      if (line.startsWith("```")) fenced = !fenced;
      const [, marks = "", title = ""] = /^(#{1,6}) (.+)$/.exec(line) ?? [];
      if (fenced || marks === "") {
        section.text += `${line}\n`;
        continue;
      }
      const depth = marks.length;
      section = { page, depth, title, text: "", id: slug(title) };
      this.sections.push(section);
      const [, , name, call] = HEADING.exec(line) ?? [];
      if (depth <= owner.depth) owner = { name: "", depth: 9 };
      if (name === undefined) continue;
      const member = this.entries.get(`${owner.name}.${name}`);
      const entry = member ?? this.entries.get(name);
      if (!entry) {
        throw new Error(`${page}: the heading ${title} names no public API`);
      }
      if (entry.callable !== (call !== undefined)) {
        throw new Error(
          `${page}: write the heading ${title} ${entry.callable ? "with" : "without"} ()`,
        );
      }
      if (this.found.has(entry)) {
        throw new Error(`${page}: ${entry.key} already has a heading`);
      }
      section.entry = entry;
      section.short = member !== undefined;
      this.found.set(entry, section);
      if (ownerOf(entry.key) === "") owner = { name: entry.key, depth };
    }
  }

  after(section: Section): number {
    let index = this.sections.indexOf(section) + 1;
    while ((this.sections[index]?.depth ?? 0) > section.depth) index += 1;
    return index;
  }

  place(entry: ReferenceEntry, fallback: string): void {
    const owner = ownerOf(entry.key);
    const others = [...this.entries.values()].filter(
      ({ key, group }) => ownerOf(key) === owner && group === entry.group,
    );
    const alike = others.filter(({ kind }) => kind === entry.kind);
    for (const names of [alike, others]) {
      const at = names.indexOf(entry);
      const isFound = (name: ReferenceEntry) => this.found.has(name);
      const before = this.found.get(names.slice(0, at).findLast(isFound));
      const after = this.found.get(names.slice(at + 1).find(isFound));
      const beside = before ?? after;
      if (!beside) continue;
      this.insert(
        before ? this.after(before) : this.sections.indexOf(beside),
        entry,
        beside,
      );
      return;
    }
    const parent =
      this.found.get(this.entries.get(owner)) ??
      this.sections.find(({ page }) => page === fallback);
    if (!parent) throw new Error(`There is no page for ${entry.key}`);
    const end = this.after(parent);
    const nested = this.sections.findIndex(
      (section, index) =>
        index > this.sections.indexOf(parent) && section.entry !== undefined,
    );
    const isNested = owner !== "" && nested !== -1 && nested < end;
    this.insert(isNested ? nested : end, entry, {
      page: parent.page,
      depth: Math.max(parent.depth + 1, 2),
    });
  }

  insert(
    index: number,
    entry: ReferenceEntry,
    { page, depth, short }: Pick<Section, "page" | "depth" | "short">,
  ): void {
    const { key, callable } = entry;
    const name = short ? key.slice(key.indexOf(".") + 1) : key;
    const title = `\`${name}${callable ? "()" : ""}\``;
    const section: Section = {
      page,
      depth,
      title,
      text: "\n",
      id: "",
      entry,
      short,
      placed: true,
    };
    this.sections.splice(index, 0, section);
    this.found.set(entry, section);
  }

  identify(): void {
    const taken = new Set(this.sections.map(({ page, id }) => `${page}#${id}`));
    for (const section of this.sections) {
      if (!section.placed) continue;
      const slug = slugger()(section.title);
      let id = slug;
      for (let n = 1; taken.has(`${section.page}#${id}`); n += 1) {
        id = `${slug}-${n}`;
      }
      taken.add(`${section.page}#${id}`);
      section.id = id;
      if (id !== slug) section.title += ` [#${id}]`;
    }
  }

  linkNames(text: string, current: string): string {
    const linked = new Set(["", current, ownerOf(current)]);
    return text.replace(
      LINKABLE,
      (match, target?: string, name = "", call?: string) => {
        if (target) linked.add(target.replace(/^ref:/, ""));
        if (!call && !/^[A-Z]/.test(name)) return match;
        const key = this.entries.has(name) ? name : ownerOf(name);
        if (linked.has(key) || !this.entries.has(key)) return match;
        linked.add(key);
        return `[${match}](ref:${key})`;
      },
    );
  }

  write(url: string, fragments: Record<string, string>): Map<string, string> {
    const links = new Map<string, string>();
    const pages = new Map<string, string>();
    const rows: string[] = [];
    for (const { page, depth, title, text, id, entry } of this.sections) {
      const path = page === "index" ? url : `${url}/${page}`;
      let content = pages.get(page) ?? "";
      if (depth > 0) content += `${"#".repeat(depth)} ${title}\n`;
      if (entry) links.set(entry.key, `${path}#${id}`);
      const body = entry ? `\n${entry.body}\n${sourceLine(entry)}` : "";
      content += this.linkNames(body + text, entry?.key ?? "");
      pages.set(page, content);
      if (depth > 0) continue;
      const names = this.sections
        .filter((section) => section.page === page)
        .map((section) => section.entry?.key ?? "")
        .filter((key) => key !== "" && ownerOf(key) === "");
      if (names.length === 0) continue;
      const [, label = page] = /^title: (.+)$/m.exec(text) ?? [];
      const list = names.map((name) => `[\`${name}\`](ref:${name})`);
      rows.push(`| [${label}](${path}) | ${list.join(", ")} |`);
    }
    const tags = { ...fragments, Exports: rows.join("\n") };
    for (const [page, content] of pages) {
      let output = content;
      for (const [tag, value] of Object.entries(tags)) {
        output = output.replaceAll(`<${tag} />`, () => value);
      }
      output = output.replace(/\]\(ref:([\w.]+)\)/g, (_, key: string) => {
        const href = links.get(key);
        if (!href) throw new Error(`${page}: ${key} is not public API`);
        return `](${href})`;
      });
      pages.set(page, output);
    }
    return pages;
  }
}

/**
 * Fills the reference pages of an SDK.
 *
 * A heading for a public name decides where that name is described. A name
 * without one goes next to its neighbour in the source, or at the end of the
 * last page.
 *
 * @param directory The directory of the reference pages, with a `meta.json`.
 * @param url Where the site serves them.
 * @returns The finished MDX of each page, by file name.
 */
export function buildPages(
  { entries, fragments }: Reference,
  directory: string,
  url: string,
): Record<string, string> {
  const meta = JSON.parse(
    readFileSync(join(directory, "meta.json"), "utf8"),
  ) as { pages: string[] };
  const pages = new Pages(entries);
  for (const page of meta.pages) {
    pages.read(page, readFileSync(join(directory, `${page}.mdx`), "utf8"));
  }
  for (const entry of entries) {
    if (!pages.found.has(entry)) pages.place(entry, meta.pages.at(-1) ?? "");
  }
  pages.identify();
  return Object.fromEntries(
    [...pages.write(url, fragments)].map(([page, content]) => [
      `${page}.mdx`,
      content,
    ]),
  );
}

const PYTHON_SOURCE = resolve(ROOT, "../sdk/python/borril");
const PYTHON_GENERATOR = resolve(ROOT, "python_reference.py");
const TYPESCRIPT_SOURCE = resolve(ROOT, "../sdk/typescript/src");

function pagesOf(language: string): string {
  return resolve(ROOT, "content/docs/reference", language);
}

/** Builds the pages of the Python SDK reference. */
export async function buildPython(): Promise<Record<string, string>> {
  const output = execFileSync("python3", ["-B", PYTHON_GENERATOR], {
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  });
  const reference = JSON.parse(output) as Reference;
  return buildPages(reference, pagesOf("python"), "/docs/reference/python");
}

/** Builds the pages of the TypeScript SDK reference. */
export async function buildTypeScript(): Promise<Record<string, string>> {
  return buildPages(
    await readTypeScript(TYPESCRIPT_SOURCE),
    pagesOf("typescript"),
    "/docs/reference/typescript",
  );
}

function referencePlugin(
  language: string,
  sources: string[],
  build: () => Promise<Record<string, string>>,
): Plugin {
  const directory = pagesOf(language);
  const watched = [`${directory}/*`, ...sources];
  let pages: Promise<Record<string, string>> | undefined;
  return {
    name: `borril-${language}-reference`,
    watchChange(file) {
      if (watched.some((glob) => file.startsWith(glob.replace(/\*.*/, "")))) {
        pages = undefined;
      }
    },
    transform: {
      order: "pre",
      filter: {
        id: new RegExp(
          `/content/docs/reference/${language}/[^/]+\\.mdx(?:\\?|$)`,
        ),
      },
      async handler(_, id) {
        for (const file of globSync(watched)) this.addWatchFile(file);
        pages ??= build();
        const [path = ""] = id.split("?");
        return (await pages)[path.slice(directory.length + 1)];
      },
    },
  };
}

/** Fills the Python SDK reference while Vite builds or serves the site. */
export function pythonReference(): Plugin {
  return referencePlugin(
    "python",
    [`${PYTHON_SOURCE}/*.py`, PYTHON_GENERATOR],
    buildPython,
  );
}

/** Fills the TypeScript SDK reference while Vite builds or serves the site. */
export function typescriptReference(): Plugin {
  return referencePlugin(
    "typescript",
    [`${TYPESCRIPT_SOURCE}/*.ts`],
    buildTypeScript,
  );
}
