import type { Code, Root } from "mdast";
import { visit } from "unist-util-visit";

const languageTab = /(?:^|\s)tab=["'](?:Python|TypeScript|Rust|CLI)["']/;

export function remarkLanguageTabs() {
  return (tree: Root) => {
    visit(tree, "code", (node: Code) => {
      if (!node.meta || !languageTab.test(node.meta)) return;
      if (node.meta.includes("tab-group=")) return;
      node.meta = `${node.meta} tab-group="language"`;
    });
  };
}
