import { createFileRoute } from "@tanstack/react-router";
import { siteUrl } from "@/lib/shared";
import { source } from "@/lib/source";

function escapeXml(value: string) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&apos;");
}

export const Route = createFileRoute("/sitemap.xml")({
  server: {
    handlers: {
      GET: async () => {
        const entries = [
          { url: siteUrl, priority: 1 },
          ...source
            .getPages()
            .map((page) => ({ url: `${siteUrl}${page.url}`, priority: 0.8 })),
        ];
        const body = entries
          .map(
            ({ url, priority }) =>
              `<url>\n<loc>${escapeXml(url)}</loc>\n<priority>${priority}</priority>\n</url>`,
          )
          .join("\n");
        return new Response(
          `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${body}\n</urlset>\n`,
          {
            headers: { "Content-Type": "application/xml; charset=utf-8" },
          },
        );
      },
    },
  },
});
