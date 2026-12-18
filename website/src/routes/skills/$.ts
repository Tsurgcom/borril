import { createFileRoute } from "@tanstack/react-router";

const skillFiles = import.meta.glob("../../../../skills/**/*.md", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

const skills = new Map(
  Object.entries(skillFiles).map(([file, text]) => [
    file.replace(/^.*?\/skills\//, ""),
    text,
  ]),
);

export const Route = createFileRoute("/skills/$")({
  server: {
    handlers: {
      GET: ({ params }) => {
        const key = params._splat;
        const text = key ? skills.get(key) : undefined;
        if (text === undefined) return new Response(null, { status: 404 });
        return new Response(text, {
          headers: { "Content-Type": "text/markdown; charset=utf-8" },
        });
      },
    },
  },
});
