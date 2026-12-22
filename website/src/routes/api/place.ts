import { createFileRoute } from "@tanstack/react-router";
import { visitorPlace } from "@/lib/visitor-place";

const headers = { "Cache-Control": "private, no-store" };

export const Route = createFileRoute("/api/place")({
  server: {
    handlers: {
      GET: ({ request }) => {
        const place = visitorPlace(request.headers);
        return place
          ? Response.json(place, { headers })
          : new Response(null, { status: 204, headers });
      },
    },
  },
});
