import { createGetUrl, loader } from "fumadocs-core/source";
import { lucideIconsPlugin } from "fumadocs-core/source/plugins/lucide-icons";
import { metaSchema, pageSchema } from "fumadocs-core/source/schema";
import { applyMdxPreset } from "fumadocs-mdx/config";
import { defineCollections, defineDocs } from "fumadocs-mdx/macro";
import { z } from "zod";
import { forLanguage, hasLanguage, type Language } from "./language";
import { changelogRoute, changelogSlug, docsRoute } from "./shared";

const docs = defineDocs({
  dir: "content/docs",
  docs: {
    schema: pageSchema.extend({
      sidebarTitle: z.string().optional(),
    }),
  },
  meta: {
    schema: metaSchema,
  },
});

const changelog = defineCollections({
  type: "doc",
  dir: "..",
  files: ["CHANGELOG.md"],
  mdxOptions: applyMdxPreset({}),
  schema: pageSchema.extend({
    title: z.string().default("Changelog"),
    description: z
      .string()
      .default("What was added, changed and fixed in each release of Borril."),
  }),
});

export const docsClient = docs.client();

export const changelogClient = changelog.client();

const docsUrl = createGetUrl(docsRoute);

const sources = {
  docs: docs.toFumadocsSource(),
  changelog: changelog.toFumadocsSource(),
};

export const source = loader(sources, {
  baseUrl: docsRoute,
  url: (slugs) =>
    slugs[0] === changelogSlug ? changelogRoute : docsUrl(slugs),
  slugs: ({ path }) => (path === "CHANGELOG.md" ? [changelogSlug] : undefined),
  plugins: [lucideIconsPlugin()],
  pageTree: {
    transformers: [
      {
        file(node, filePath) {
          if (!filePath) return node;
          const file = this.storage.read(filePath);
          if (file?.format !== "page") return node;
          const { sidebarTitle } = file.data as { sidebarTitle?: string };
          return sidebarTitle ? { ...node, name: sidebarTitle } : node;
        },
      },
    ],
  },
});

export function languageSource(language: Language): typeof source {
  return {
    ...source,
    getPageTree: () => {
      const tree = source.getPageTree();
      return { ...tree, children: forLanguage(tree.children, language) };
    },
    getPages: () =>
      source.getPages().filter(({ url }) => hasLanguage(url, language)),
  };
}
