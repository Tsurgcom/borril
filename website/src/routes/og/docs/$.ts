import { createFileRoute } from "@tanstack/react-router";
import { generateOGImage } from "fumadocs-ui/og/takumi";
import { appName, appVersion } from "@/lib/shared";
import { source } from "@/lib/source";

export const Route = createFileRoute("/og/docs/$")({
  server: {
    handlers: {
      GET: ({ params }) => {
        const slugs = (params._splat?.split("/") ?? [])
          .filter((value) => value.length > 0)
          .slice(0, -1);
        const page = source.getPage(slugs);
        if (!page) return new Response(undefined, { status: 404 });

        const image = generateOGImage({
          title: page.data.title,
          description: page.data.description,
          site: `${appName} ${appVersion}`,
        });
        image.headers.set(
          "Cache-Control",
          "public, max-age=86400, s-maxage=31536000",
        );
        return image;
      },
    },
  },
});
