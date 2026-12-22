import type { Code, Parents, Root, RootContent, RootContentMap } from "mdast";
import type { VFile } from "vfile";
import { type Language, languages, parseLanguage } from "./language";

type Element =
  RootContentMap["mdxJsxFlowElement"] | RootContentMap["mdxJsxTextElement"];

const tabAttribute = /(?:^|\s)tab=(["'])(.+?)\1/;

function tabOf(node: RootContent | undefined) {
  if (node?.type !== "code" || !node.meta) return;
  return tabAttribute.exec(node.meta)?.[2];
}

function languageOf(tab: string): Language | undefined {
  return languages.find(({ name }) => name === tab)?.id;
}

function condition(shown: Language[]) {
  return [undefined, ...shown]
    .map((language) => `props.language === ${JSON.stringify(language)}`)
    .join(" || ");
}

function readOnly(node: Element, file: VFile): Language[] {
  const only = node.attributes.find(
    (attribute) =>
      attribute.type === "mdxJsxAttribute" && attribute.name === "only",
  )?.value;
  const values = typeof only === "string" ? only.split(/\s+/) : [];
  const shown = values
    .map(parseLanguage)
    .filter((value) => value !== undefined);
  if (shown.length === 0 || shown.length < values.length) {
    file.fail(
      `<Language> needs \`only\` with one or more of ${languages.map(({ id }) => id).join(", ")}`,
      node,
    );
  }
  return shown;
}

export function keepComponent({ name }: { name?: string | null }) {
  return name !== "Language" && /^[A-Z]/.test(name ?? "");
}

export function remarkLanguages(this: { parse: (source: string) => unknown }) {
  const element = (source: string, children: RootContent[]) => {
    const [node] = (this.parse(source) as Root).children as Element[];
    delete node.position;
    node.children = children as Element["children"];
    return node;
  };

  const show = (shown: Language[], children: RootContent[], widen = 0) => {
    const node = element(`<show when={${condition(shown)}} />`, children);
    const start = children[0].position?.start;
    const end = children[children.length - 1].position?.end;
    if (start?.offset !== undefined && end?.offset !== undefined) {
      node.position = {
        start: { ...start, offset: start.offset - widen },
        end: { ...end, offset: end.offset + widen },
      };
    }
    return node as RootContent;
  };

  const showTabs = (codes: Code[]) => {
    const tabs = codes.map((code) => tabOf(code) as string);
    const present = tabs.map(languageOf).filter((id) => id !== undefined);
    if (present.length === 0) return codes;
    const missing = languages
      .map(({ id }) => id)
      .filter((id) => !present.includes(id));
    const onlyLanguages = present.length === codes.length;
    const switched = onlyLanguages && present.length > 1;
    const nodes = codes.map((code, index) => {
      if (!onlyLanguages && !code.meta?.includes("tab-group=")) {
        code.meta = `${code.meta} tab-group="language"`;
      }
      const language = languageOf(tabs[index]);
      if (!language) return code;
      const fallback = language === present[0] && missing.length > 0;
      let child: RootContent = code;
      if (onlyLanguages) {
        code.meta = code.meta?.replace(tabAttribute, "").trim() || null;
        if (fallback && !switched) {
          child = element(`<LanguageCode only="${language}" />`, [
            code,
          ]) as RootContent;
        }
      }
      const node = show(fallback ? [language, ...missing] : [language], [code]);
      (node as Element).children = [child] as Element["children"];
      return node;
    });
    if (!switched) return nodes;
    const only = present.join(" ");
    return [element(`<LanguageCode only="${only}" />`, nodes) as RootContent];
  };

  const visit = (parent: Parents, file: VFile) => {
    const out: RootContent[] = [];
    const { children } = parent;
    for (let i = 0; i < children.length; i++) {
      const node = children[i];
      const codes: Code[] = [];
      while (tabOf(children[i + codes.length])) {
        codes.push(children[i + codes.length] as Code);
      }
      if (codes.length > 0) {
        i += codes.length - 1;
        out.push(...showTabs(codes));
        continue;
      }
      if ("children" in node) visit(node, file);
      if (
        (node.type === "mdxJsxFlowElement" ||
          node.type === "mdxJsxTextElement") &&
        node.name === "Language"
      ) {
        const shown = readOnly(node, file);
        if (node.children.length > 0) {
          node.children = [
            show(shown, node.children, 1),
          ] as typeof node.children;
        }
      }
      out.push(node);
    }
    parent.children = out as typeof parent.children;
  };

  return (tree: Root, file: VFile) => visit(tree, file);
}
