import { createGetUrl } from "fumadocs-core/source";

export const appName = "Borril";
export const appStage = "beta";
export const siteUrl = "https://borril.com";
export const siteTitle = `${appName}: durable agents for your product`;
export const siteDescription =
  "Embed durable AI agents directly in your product. Borril persists every turn across restarts, hibernates idle sessions, and works with any model provider from Python, TypeScript, or Rust.";
export const docsRoute = "/docs";
export const docsImageRoute = "/og/docs";

export const gitConfig = {
  user: "Tsurgcom",
  repo: "borril",
  branch: "master",
  releaseBranch: "release",
};

export const githubUrl = `https://github.com/${gitConfig.user}/${gitConfig.repo}`;

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, "image.png"];

  return { segments, url: getImageUrl(segments, page.locale) };
}
