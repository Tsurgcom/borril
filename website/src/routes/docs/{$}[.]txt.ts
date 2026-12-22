import { createFileRoute } from "@tanstack/react-router";
import { serveLlms } from "@/lib/llms";

export const Route = createFileRoute("/docs/{$}.txt")({
  server: {
    handlers: {
      GET: serveLlms,
    },
  },
});
