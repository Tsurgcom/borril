import { asMarkdown } from "fumadocs-core/server";
import { llms } from "fumadocs-core/source";
import type { ReactNode } from "react";
import { type Language, languageParam, parseLanguage } from "./language";
import { source } from "./source";

function ChildrenOnly({ children }: { children?: ReactNode }) {
  return asMarkdown() ? children : null;
}

function createLlms(language?: Language) {
  const props = language
    ? { language, components: { Language: ChildrenOnly } }
    : {};
  return llms(source, {
    renderPage: async (page) => {
      const { data } = source.getPage(page.slugs, { props }) ?? page;
      const text = await data.getText("processed");
      return `# ${data.title} (${page.url})

${text.replace(/\n(?:[ \t]*\n){2,}/g, "\n\n")}`;
    },
  });
}

export const docsLlms = createLlms();

export async function serveMarkdown(url: URL, pathname = url.pathname) {
  const language = parseLanguage(url.searchParams.get(languageParam));
  return (language ? createLlms(language) : docsLlms).serve(pathname);
}

export async function serveLlms({ request }: { request: Request }) {
  return (
    (await serveMarkdown(new URL(request.url))) ??
    new Response(null, { status: 404 })
  );
}
