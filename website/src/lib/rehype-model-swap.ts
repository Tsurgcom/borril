import type { Element, ElementContent, Root, Text } from "hast";
import { visit } from "unist-util-visit";
import type { VFile } from "vfile";
import { type SwapKind, swapTargets } from "./model-swap";

interface Match {
  start: number;
  end: number;
  kind: SwapKind;
}

const boundary = /[A-Za-z0-9_/.-]/;

function findMatches(line: string): Match[] {
  const matches: Match[] = [];
  for (const target of swapTargets) {
    let from = 0;
    for (;;) {
      const start = line.indexOf(target.text, from);
      if (start < 0) break;
      const end = start + target.text.length;
      from = end;
      if (start > 0 && boundary.test(line[start - 1])) continue;
      if (end < line.length && boundary.test(line[end])) continue;
      if (matches.some((m) => start < m.end && end > m.start)) continue;
      matches.push({ start, end, kind: target.kind });
    }
  }
  return matches.sort((a, b) => a.start - b.start);
}

function textOf(node: ElementContent): string {
  if (node.type === "text") return node.value;
  if (node.type === "element") return node.children.map(textOf).join("");
  return "";
}

function slice(node: ElementContent, start: number, end: number) {
  const value = textOf(node).slice(start, end);
  const text: Text = { type: "text", value };
  if (node.type === "element") return { ...node, children: [text] };
  return text;
}

type Swap = (
  kind: SwapKind,
  value: string,
  like?: ElementContent,
) => ElementContent;

const htmlSwap: Swap = (kind, value, like) => {
  const style = like?.type === "element" ? like.properties?.style : undefined;
  return {
    type: "element",
    tagName: "span",
    properties: { dataModelSwap: kind, ...(style ? { style } : {}) },
    children: [{ type: "text", value }],
  } satisfies Element;
};

const componentSwap: Swap = (kind, value) =>
  ({
    type: "mdxJsxTextElement",
    name: "ModelSwapText",
    attributes: [{ type: "mdxJsxAttribute", name: "kind", value: kind }],
    children: [{ type: "text", value }],
  }) as unknown as ElementContent;

function rewrite(
  children: ElementContent[],
  swap: Swap,
): ElementContent[] | undefined {
  const texts = children.map(textOf);
  const line = texts.join("");
  const matches = findMatches(line);
  if (matches.length === 0) return;
  const out: ElementContent[] = [];
  let offset = 0;
  let next = 0;
  children.forEach((child, index) => {
    const start = offset;
    const end = offset + texts[index].length;
    offset = end;
    let cursor = start;
    while (cursor < end) {
      const match = matches[next];
      if (!match || match.start >= end) {
        if (cursor === start) out.push(child);
        else out.push(slice(child, cursor - start, end - start));
        return;
      }
      if (cursor < match.start) {
        out.push(slice(child, cursor - start, match.start - start));
        cursor = match.start;
        continue;
      }
      if (cursor === match.start) {
        out.push(
          swap(
            match.kind,
            line.slice(match.start, match.end),
            match.end <= end ? child : undefined,
          ),
        );
      }
      if (match.end <= end) {
        cursor = match.end;
        next += 1;
      } else {
        return;
      }
    }
  });
  return out;
}

function isLine(node: Element) {
  const names = node.properties?.className ?? node.properties?.class;
  if (Array.isArray(names)) return names.includes("line");
  return typeof names === "string" && names.split(/\s+/).includes("line");
}

export function transformerModelSwap() {
  return {
    name: "borril:model-swap",
    code(code: Element) {
      for (const line of code.children) {
        if (line.type !== "element" || !isLine(line)) continue;
        const children = rewrite(line.children, htmlSwap);
        if (children) line.children = children;
      }
    },
  };
}

export function rehypeModelSwap() {
  return (tree: Root, file: VFile) => {
    if (file.path?.includes("model-catalog")) return;
    visit(tree, "element", (node, _index, parent) => {
      if (
        node.tagName === "code" &&
        !(parent?.type === "element" && parent.tagName === "pre")
      ) {
        const children = rewrite(node.children, componentSwap);
        if (children) node.children = children;
        return "skip";
      }
    });
  };
}
