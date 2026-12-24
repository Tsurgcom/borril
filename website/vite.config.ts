import { globSync, readFileSync } from "node:fs";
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
import { changelog } from "./changelog";
import { pythonReference, typescriptReference } from "./sdk_reference";
import {
  rehypeModelSwap,
  transformerModelSwap,
} from "./src/lib/rehype-model-swap";
import { keepComponent, remarkLanguages } from "./src/lib/remark-languages";
import { changelogSlug, getPageImageUrl } from "./src/lib/shared";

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

const ogImageRoutes = [
  [changelogSlug],
  ...globSync("**/*.{md,mdx}", { cwd: "content/docs" }).map((file) =>
    getSlugs(file),
  ),
].map((slugs) => getPageImageUrl({ slugs }).url);

export default defineConfig({
  server: {
    port: 3000,
  },
  plugins: [
    pythonReference(),
    typescriptReference(),
    changelog(),
    fumadocsMdx({
      globalOptions: {
        mdxOptions: {
          remarkPlugins: (plugins) => [
            remarkLanguages,
            ...plugins,
            remarkMdxMermaid,
          ],
          remarkStructureOptions: { filterElement: keepComponent },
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
