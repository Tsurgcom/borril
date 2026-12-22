import { asMarkdown } from "fumadocs-core/server";
import { llms } from "fumadocs-core/source";
import type { ReactNode } from "react";
import {
  type Language,
  languageParam,
  languages,
  linkLanguage,
  parseLanguage,
  variesByLanguage,
} from "./language";
import { docsRoute } from "./shared";
import { languageSource, source } from "./source";

function ChildrenOnly({ children }: { children?: ReactNode }) {
  return asMarkdown() ? children : null;
}

function createLlms(language?: Language) {
  const props = language
    ? { language, components: { Language: ChildrenOnly } }
    : {};
  return llms(language ? languageSource(language) : source, {
    renderUrl: ({ url }) =>
      language && (url.startsWith(docsRoute) || url.endsWith(".txt"))
        ? `/${language}${url}`
        : url,
    renderPage: async (page) => {
      const { data } = source.getPage(page.slugs, { props }) ?? page;
      const processed = await data.getText("processed");
      const text = language ? linkLanguage(processed, language) : processed;
      return `# ${data.title} (${page.url})

${text.replace(/\n(?:[ \t]*\n){2,}/g, "\n\n")}`;
    },
  });
}

const everyLanguage = createLlms();

const languageLlms = new Map(languages.map(({ id }) => [id, createLlms(id)]));

export function docsLlms(language?: Language) {
  return (language && languageLlms.get(language)) ?? everyLanguage;
}

export async function serveMarkdown(
  url: URL,
  pathname = url.pathname,
  language = parseLanguage(url.searchParams.get(languageParam)),
) {
  const response = await docsLlms(language).serve(pathname);
  if (!response || language) return response;
  const text = await response.text();
  const varies = pathname.endsWith(".txt") || variesByLanguage(text);
  const links = languages.map(({ id, name }) => `[${name}](/${id}${pathname})`);
  return new Response(
    varies ? `> One language only: ${links.join(", ")}\n\n${text}` : text,
    { headers: response.headers },
  );
}

export async function serveLlms({ request }: { request: Request }) {
  return (
    (await serveMarkdown(new URL(request.url))) ??
    new Response(null, { status: 404 })
  );
}
