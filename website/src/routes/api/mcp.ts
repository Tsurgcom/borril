import { createFileRoute } from "@tanstack/react-router";
import { mcpHandler } from "@/lib/mcp";

const handle = ({ request }: { request: Request }) => mcpHandler.fetch(request);

export const Route = createFileRoute("/api/mcp")({
  server: {
    handlers: {
      GET: handle,
      POST: handle,
      DELETE: handle,
    },
  },
});
