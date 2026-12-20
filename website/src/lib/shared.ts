import { createGetUrl } from "fumadocs-core/source";
import { version } from "../../package.json";

export const appName = "Borril";
export const appVersion = `v${version}`;
export const siteUrl = "https://borril.com";
export const siteTitle = `${appName}: durable agents for your product`;
export const siteDescription =
  "Durable agents you embed in your product. Borril runs each turn so it survives restarts, hibernates idle agents and works with any model provider, from Python or Rust.";
export const docsRoute = "/docs";
export const docsImageRoute = "/og/docs";

export const gitConfig = {
  user: "Tsurgcom",
  repo: "borril",
  branch: "master",
};

export const githubUrl = `https://github.com/${gitConfig.user}/${gitConfig.repo}`;

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, "image.png"];

  return { segments, url: getImageUrl(segments, page.locale) };
}
