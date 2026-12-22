import { createFromSource } from "fumadocs-core/search/server";
import {
  type Language,
  languageParam,
  languages,
  parseLanguage,
  referenceLanguage,
} from "./language";
import { source } from "./source";

export const searchServer = createFromSource(source);

function createLanguageSearch(language: Language) {
  return createFromSource({
    ...source,
    getPages: () =>
      source.getPages().flatMap((page) => {
        const reference = referenceLanguage(page.url);
        if (reference && reference !== language) return [];
        return source.getPage(page.slugs, { props: { language } }) ?? [];
      }),
  });
}

const languageSearch = new Map(
  languages.map(({ id }) => [id, createLanguageSearch(id)]),
);

export function serveSearch({ request }: { request: Request }) {
  const language = parseLanguage(
    new URL(request.url).searchParams.get(languageParam),
  );
  const server = (language && languageSearch.get(language)) ?? searchServer;
  return server.GET(request);
}
