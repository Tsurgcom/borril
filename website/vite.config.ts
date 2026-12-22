import { execFileSync } from "node:child_process";
import { globSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import tailwindcss from "@tailwindcss/vite";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import {
  rehypeCodeDefaultOptions,
  remarkMdxMermaid,
} from "fumadocs-core/mdx-plugins";
import { getSlugs } from "fumadocs-core/source";
import { fumadocsMdx } from "fumadocs-mdx/vite";
import { nitro } from "nitro/vite";
import { defineConfig, type Plugin } from "vite";
import {
  rehypeModelSwap,
  transformerModelSwap,
} from "./src/lib/rehype-model-swap";
import { remarkLanguageTabs } from "./src/lib/remark-language-tabs";
import { getPageImageUrl } from "./src/lib/shared";
import { buildReference, DEFAULT_PATHS } from "./typescript_reference";

const catalogFile = new URL(
  "../crates/borril-providers/data/models.default.json",
  import.meta.url,
);

function catalogModels(): Plugin {
  const id = "virtual:borril-models";
  const resolved = `\0${id}`;
  return {
    name: "borril-catalog-models",
    resolveId: (source) => (source === id ? resolved : undefined),
    load(source) {
      if (source !== resolved) return;
      this.addWatchFile(catalogFile.pathname);
      const catalog = JSON.parse(readFileSync(catalogFile, "utf8")) as {
        providers: Record<
          string,
          { models?: Record<string, { deprecated?: boolean }> }
        >;
      };
      const models = Object.fromEntries(
        Object.entries(catalog.providers).map(([provider, info]) => [
          provider,
          Object.entries(info.models ?? {})
            .filter(([, model]) => !model.deprecated)
            .map(([model]) => model),
        ]),
      );
      return `export default ${JSON.stringify(models)};`;
    },
  };
}

function pythonReference(): Plugin {
  const generator = resolve("python_reference.py");
  const sdk = resolve("../sdk/python/borril");
  const docs = resolve("content/docs/reference/python");
  let pages: Record<string, string> | undefined;
  return {
    name: "borril-python-reference",
    watchChange(file) {
      if (file === generator || file.startsWith(sdk) || file.startsWith(docs)) {
        pages = undefined;
      }
    },
    transform: {
      order: "pre",
      filter: { id: /\/content\/docs\/reference\/python\/[^/]+\.mdx(?:\?|$)/ },
      handler(_, id) {
        this.addWatchFile(generator);
        for (const file of globSync([`${sdk}/*.py`, `${docs}/*.mdx`])) {
          this.addWatchFile(file);
        }
        pages ??= JSON.parse(
          execFileSync("python3", ["-B", generator], {
            encoding: "utf8",
            maxBuffer: 4 * 1024 * 1024,
          }),
        ) as Record<string, string>;
        return pages[id.split("?")[0].slice(docs.length + 1)];
      },
    },
  };
}

function typescriptReference(): Plugin {
  const { source, pages: docs } = DEFAULT_PATHS;
  let pages: Promise<Record<string, string>> | undefined;
  return {
    name: "borril-typescript-reference",
    watchChange(file) {
      if (file.startsWith(source) || file.startsWith(docs)) pages = undefined;
    },
    transform: {
      order: "pre",
      filter: {
        id: /\/content\/docs\/reference\/typescript\/[^/]+\.mdx(?:\?|$)/,
      },
      async handler(_, id) {
        for (const file of globSync([`${source}/*.ts`, `${docs}/*.mdx`])) {
          this.addWatchFile(file);
        }
        pages ??= buildReference();
        return (await pages)[id.split("?")[0].slice(docs.length + 1)];
      },
    },
  };
}

const ogImageRoutes = globSync("**/*.{md,mdx}", { cwd: "content/docs" }).map(
  (file) => getPageImageUrl({ slugs: getSlugs(file) }).url,
);

export default defineConfig({
  server: {
    port: 3000,
  },
  plugins: [
    pythonReference(),
    typescriptReference(),
    fumadocsMdx({
      globalOptions: {
        mdxOptions: {
          remarkPlugins: (plugins) => [
            remarkLanguageTabs,
            ...plugins,
            remarkMdxMermaid,
          ],
          rehypeCodeOptions: {
            ...rehypeCodeDefaultOptions,
            transformers: [
              ...(rehypeCodeDefaultOptions.transformers ?? []),
              transformerModelSwap(),
            ],
          },
          rehypePlugins: (plugins) => [...plugins, rehypeModelSwap],
        },
      },
    }),
    catalogModels(),
    tailwindcss(),
    tanstackStart(),
    react(),
    nitro({
      prerender: { routes: ogImageRoutes, failOnError: true },
    }),
  ],
  resolve: {
    tsconfigPaths: true,
    alias: {
      tslib: "tslib/tslib.es6.js",
    },
  },
});
