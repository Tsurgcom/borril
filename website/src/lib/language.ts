import type { Folder, Node } from "fumadocs-core/page-tree";

export const languages = [
  { id: "python", name: "Python" },
  { id: "typescript", name: "TypeScript" },
  { id: "rust", name: "Rust" },
] as const;

export type Language = (typeof languages)[number]["id"];

export const defaultLanguage: Language = "python";

export const languageParam = "lang";

export const languageCookie = "borril-language";

export const languageCookieAge = 60 * 60 * 24 * 365;

export function parseLanguage(value: unknown): Language | undefined {
  return languages.find(({ id }) => id === value)?.id;
}

const referencePage = /^\/docs\/reference\/([^/]+)(\/.*)?$/;

export function referenceLanguage(pathname: string): Language | undefined {
  return parseLanguage(referencePage.exec(pathname)?.[1]);
}

export function hasLanguage(url: string, language: Language) {
  return (referenceLanguage(url) ?? language) === language;
}

function firstUrl({ index, children }: Folder) {
  const page = index ?? children.find((node) => node.type === "page");
  return page?.type === "page" ? page.url : "";
}

export function forLanguage(nodes: Node[], language: Language): Node[] {
  return nodes.flatMap((node): Node[] => {
    if (node.type !== "folder") return [node];
    if (node.root) return hasLanguage(firstUrl(node), language) ? [node] : [];
    return [{ ...node, children: forLanguage(node.children, language) }];
  });
}

export function languageUrl(
  pathname: string,
  language: Language,
  exists: (url: string) => boolean,
) {
  const current = referenceLanguage(pathname);
  if (!current) return `${pathname}?${languageParam}=${language}`;
  const page = referencePage.exec(pathname)?.[2] ?? "";
  const root = `/docs/reference/${language}`;
  return exists(root + page) ? root + page : root;
}
