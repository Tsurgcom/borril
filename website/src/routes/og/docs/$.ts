import { createFileRoute } from "@tanstack/react-router";
import { pageImage } from "@/lib/og";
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

        const image = pageImage(page.data.title, page.slugs);
        image.headers.set(
          "Cache-Control",
          "public, max-age=86400, s-maxage=31536000",
        );
        return image;
      },
    },
  },
});
