import { appName, siteUrl } from "./shared";

export function pageHead(page: {
  title: string;
  description?: string;
  url: string;
  imageUrl: string;
}) {
  const title = `${page.title} · ${appName}`;
  const imageUrl = `${siteUrl}${page.imageUrl}`;
  const meta = [
    { title },
    { property: "og:title", content: title },
    { property: "og:image", content: imageUrl },
    { name: "twitter:card", content: "summary_large_image" },
    { name: "twitter:title", content: title },
    { name: "twitter:image", content: imageUrl },
  ];
  if (page.description) {
    meta.push(
      { name: "description", content: page.description },
      { property: "og:description", content: page.description },
      { name: "twitter:description", content: page.description },
    );
  }
  return {
    meta,
    links: [{ rel: "canonical", href: `${siteUrl}${page.url}` }],
  };
}
