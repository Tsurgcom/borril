import { createFileRoute } from "@tanstack/react-router";
import { serveSearch } from "@/lib/search";

export const Route = createFileRoute("/api/search")({
  server: {
    handlers: {
      GET: serveSearch,
    },
  },
});
