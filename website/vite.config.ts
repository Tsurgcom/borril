import { globSync } from "node:fs";
import tailwindcss from "@tailwindcss/vite";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { getSlugs } from "fumadocs-core/source";
import { fumadocsMdx } from "fumadocs-mdx/vite";
import { nitro } from "nitro/vite";
import { defineConfig } from "vite";
import { getPageImageUrl } from "./src/lib/shared";

const ogImageRoutes = globSync("**/*.{md,mdx}", { cwd: "content/docs" }).map(
  (file) => getPageImageUrl({ slugs: getSlugs(file) }).url,
);

export default defineConfig({
  server: {
    port: 3000,
  },
  plugins: [
    fumadocsMdx(),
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
