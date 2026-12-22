import { redirect } from "@tanstack/react-router";
import {
  createCsrfMiddleware,
  createMiddleware,
  createStart,
} from "@tanstack/react-start";
import { isMarkdownPreferred } from "fumadocs-core/negotiation";
import { docsRoute } from "@/lib/shared";

const csrfMiddleware = createCsrfMiddleware({
  filter: (ctx) => ctx.handlerType === "serverFn",
});

const legacyRedirects: Record<string, string> = {
  "/docs/guides/skills-and-plugins": "/docs/guides/skills",
  "/docs/why/alternatives": "/docs/why/compared",
  "/docs/why/research": "/docs/why",
  "/docs/why/vs": "/docs/why/compared",
  ...Object.fromEntries(
    [
      "eve",
      "langgraph",
      "openai-agents-sdk",
      "claude-agent-sdk",
      "pydantic-ai",
      "crewai",
      "microsoft-agent-framework",
      "mastra",
      "letta",
      "vercel-ai-sdk",
      "temporal",
      "restate",
      "dbos",
    ].map((tool) => [`/docs/why/vs/${tool}`, "/docs/why/compared"]),
  ),
};

const requestMiddleware = createMiddleware().server(
  async ({ next, request }) => {
    const url = new URL(request.url);
    const destination = legacyRedirects[url.pathname];
    if (destination) {
      url.pathname = destination;
      throw redirect({ href: url.href, statusCode: 308 });
    }

    if (
      (url.pathname === docsRoute ||
        url.pathname.startsWith(`${docsRoute}/`)) &&
      !/\.(md|txt)$/.test(url.pathname) &&
      isMarkdownPreferred(request)
    ) {
      const { docsLlms } = await import("@/lib/source");
      const markdownPath = `${url.pathname.replace(/\/$/, "")}.md`;
      const response = await docsLlms.serve(markdownPath);
      if (response) {
        response.headers.set("Vary", "Accept");
        return response;
      }
    }

    return next();
  },
);

export const startInstance = createStart(() => ({
  requestMiddleware: [csrfMiddleware, requestMiddleware],
}));
