import { redirect } from "@tanstack/react-router";
import {
  createCsrfMiddleware,
  createMiddleware,
  createStart,
} from "@tanstack/react-start";
import { isMarkdownPreferred } from "fumadocs-core/negotiation";
import {
  languageParam,
  languageUrl,
  parseLanguage,
  referenceLanguage,
  splitLanguage,
} from "@/lib/language";
import { changelogRoute, changelogSlug, docsRoute } from "@/lib/shared";

const csrfMiddleware = createCsrfMiddleware({
  filter: (ctx) => ctx.handlerType === "serverFn",
});

const legacyRedirects: Record<string, string> = {
  [`${docsRoute}/${changelogSlug}`]: changelogRoute,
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

    const prefixed = splitLanguage(url.pathname);
    if (prefixed.language) {
      if (/\.(md|txt)$/.test(prefixed.pathname)) {
        const { serveMarkdown } = await import("@/lib/llms");
        const response = await serveMarkdown(
          url,
          prefixed.pathname,
          prefixed.language,
        );
        return response ?? new Response(null, { status: 404 });
      }
      if (/^\/docs(\/|$)/.test(prefixed.pathname)) {
        url.pathname = prefixed.pathname;
        url.searchParams.set(languageParam, prefixed.language);
        throw redirect({ href: url.href, statusCode: 308 });
      }
    }

    const language = parseLanguage(url.searchParams.get(languageParam));
    const reference = referenceLanguage(url.pathname);
    if (language && reference && language !== reference) {
      const { source } = await import("@/lib/source");
      if (source.getPageByUrl(url.pathname)) {
        url.pathname = languageUrl(url.pathname, language, (page) =>
          Boolean(source.getPageByUrl(page)),
        );
        throw redirect({ href: url.href, statusCode: 307 });
      }
    }

    if (
      (url.pathname === docsRoute ||
        url.pathname.startsWith(`${docsRoute}/`)) &&
      !/\.(md|txt)$/.test(url.pathname) &&
      isMarkdownPreferred(request)
    ) {
      const { serveMarkdown } = await import("@/lib/llms");
      const markdownPath = `${url.pathname.replace(/\/$/, "")}.md`;
      const response = await serveMarkdown(url, markdownPath);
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
