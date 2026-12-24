import { createProcessor } from "@mdx-js/mdx";
import { remarkGfm } from "fumadocs-core/mdx-plugins";
import type { Definition, Heading, Nodes, Root, RootContent } from "mdast";
import { visit } from "unist-util-visit";
import type { Plugin } from "vite";
import { gitConfig, githubUrl, siteUrl } from "./src/lib/shared";

const FILE = "CHANGELOG.md";
const VERSION =
  /^\[?(\d+)\.(\d+)\.(\d+)(-[\w.-]+)?\]?(?: - (?:(\d{4}-\d{2}-\d{2})|(unreleased)))?$/i;
const UNRELEASED = /^\[?unreleased\]?$/i;
const GROUPS = [
  "Added",
  "Changed",
  "Deprecated",
  "Removed",
  "Fixed",
  "Security",
];

interface Group {
  name?: string;
  nodes: RootContent[];
}

interface Release {
  version: string;
  order: number[];
  prerelease: string;
  date?: string;
  released: boolean;
  groups: Group[];
}

interface Edit {
  start: number;
  end: number;
  text: string;
}

const processor = createProcessor({
  format: "md",
  remarkPlugins: [remarkGfm],
});

function fail(node: Nodes | undefined, reason: string): never {
  const line = node?.position?.start.line;
  throw new Error(`${line ? `${FILE}:${line}` : FILE}: ${reason}`);
}

function range(node: Nodes) {
  const { start, end } = node.position ?? fail(node, "a node has no position");
  return { start: start.offset ?? 0, end: end.offset ?? 0 };
}

function titleOf(source: string, heading: Heading): string {
  const { start, end } = range(heading);
  return source.slice(start, end).replace(/^#+\s*|\s+#+\s*$/g, "");
}

function isDate(date: string): boolean {
  const time = Date.parse(`${date}T00:00:00Z`);
  return (
    !Number.isNaN(time) && new Date(time).toISOString().startsWith(`${date}T`)
  );
}

function readRelease(title: string, heading: Heading): Release {
  const [match, major, minor, patch, prerelease = "", date, unreleased] =
    VERSION.exec(title) ?? [];
  if (UNRELEASED.test(title)) {
    return {
      version: "Unreleased",
      order: [],
      prerelease,
      released: false,
      groups: [{ nodes: [] }],
    };
  }
  if (!match || (date && !isDate(date))) {
    fail(
      heading,
      `can't read the version "${title}". Write "## [1.2.3] - 2026-01-31", or "## [Unreleased]"`,
    );
  }
  return {
    version: `${major}.${minor}.${patch}${prerelease}`,
    order: [major, minor, patch].map(Number),
    prerelease,
    date,
    released: !unreleased,
    groups: [{ nodes: [] }],
  };
}

function readReleases(source: string, tree: Root): Release[] {
  const releases: Release[] = [];
  for (const node of tree.children) {
    const release = releases.at(-1);
    if (node.type !== "heading" || node.depth > 3) {
      release?.groups.at(-1)?.nodes.push(node);
      continue;
    }
    const title = titleOf(source, node);
    if (node.depth === 1) {
      if (release) fail(node, `"${title}" is a title below the first version`);
    } else if (node.depth === 2) {
      const next = readRelease(title, node);
      if (releases.some(({ version }) => version === next.version)) {
        fail(node, `${next.version} is listed twice`);
      }
      releases.push(next);
    } else {
      if (!release) fail(node, `"${title}" is above the first version`);
      if (!GROUPS.includes(title)) {
        fail(node, `"${title}" is not one of ${GROUPS.join(", ")}`);
      }
      if (release.groups.some(({ name }) => name === title)) {
        fail(node, `${release.version} has "${title}" twice`);
      }
      release.groups.push({ name: title, nodes: [] });
    }
  }
  return releases;
}

function newestFirst(a: Release, b: Release): number {
  const at = a.order.findIndex((part, index) => part !== b.order[index]);
  if (at >= 0) return b.order[at] - a.order[at];
  if (!a.prerelease || !b.prerelease) return a.prerelease ? 1 : -1;
  return b.prerelease.localeCompare(a.prerelease, "en", { numeric: true });
}

function siteLink(url: string): string {
  if (!URL.canParse(url)) {
    return new URL(url, `${githubUrl}/blob/${gitConfig.branch}/`).href;
  }
  const { origin, pathname, search, hash } = new URL(url);
  return origin === siteUrl ? `${pathname}${search}${hash}` : url;
}

function readEdits(source: string, tree: Root): Edit[] {
  const edits: Edit[] = [];
  visit(tree, (node) => {
    if (node.type === "html") {
      if (!/^<!--[\s\S]*-->$/.test(node.value.trim())) {
        fail(node, `put ${node.value.split("\n")[0]} in code formatting`);
      }
      edits.push({ ...range(node), text: "" });
    }
    if (!("url" in node)) return;
    const text = siteLink(node.url);
    if (text === node.url) return;
    const { start, end } = range(node);
    const raw = source.slice(start, end);
    const at = raw.lastIndexOf(node.url);
    if (node.type === "link" && !raw.endsWith(")")) {
      if (at >= 0) edits.push({ start, end, text: `[${node.url}](${text})` });
      return;
    }
    if (at < 0) fail(node, `write the link to ${node.url} without escapes`);
    edits.push({
      start: start + at,
      end: start + at + node.url.length,
      text,
    });
  });
  return edits.sort((a, b) => a.start - b.start);
}

function edited(source: string, edits: Edit[], nodes: RootContent[]): string {
  const [first] = nodes;
  const last = nodes.at(-1);
  if (!first || !last) return "";
  const end = range(last).end;
  let at = range(first).start - (first.position?.start.column ?? 1) + 1;
  let out = "";
  for (const edit of edits) {
    if (edit.start < at || edit.end > end) continue;
    out += source.slice(at, edit.start) + edit.text;
    at = edit.end;
  }
  return (out + source.slice(at, end)).trimEnd();
}

/** The released versions of a changelog as a Markdown page, newest first. */
export function buildChangelog(source: string): string {
  const tree = processor.parse(source) as Root;
  const edits = readEdits(source, tree);
  const definitions: Definition[] = [];
  tree.children = tree.children.filter((node) => {
    if (node.type === "definition") definitions.push(node);
    return node.type !== "definition";
  });
  const inText = [
    ...definitions.map((node) => ({ ...range(node), text: "" })),
    ...edits,
  ].sort((a, b) => a.start - b.start);
  const releases = readReleases(source, tree)
    .filter(({ released }) => released)
    .sort(newestFirst);
  if (releases.length === 0) fail(undefined, "no released version");

  const blocks: string[] = [];
  const used = new Set<string>();
  for (const { version, date, groups } of releases) {
    blocks.push(`## ${version}${date ? ` - ${date}` : ""} [#${version}]`);
    for (const { name, nodes } of groups) {
      const text = edited(source, inText, nodes);
      if (!text.trim()) continue;
      if (name) {
        blocks.push(`### ${name} [#${version}-${name.toLowerCase()}]`);
      }
      blocks.push(text);
      visit({ type: "root", children: nodes } as Root, (node) => {
        if ("identifier" in node) used.add(node.identifier);
      });
    }
  }
  for (const definition of definitions) {
    if (used.has(definition.identifier)) {
      blocks.push(edited(source, edits, [definition]));
    }
  }
  return `${blocks.join("\n\n")}\n`;
}

/** Turns the repository's changelog into the page at `/changelog`. */
export function changelog(): Plugin {
  return {
    name: "borril-changelog",
    transform: {
      order: "pre",
      filter: { id: /\/CHANGELOG\.md(?:\?|$)/ },
      handler: (source) => buildChangelog(source),
    },
  };
}
