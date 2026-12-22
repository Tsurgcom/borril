import { createFromSource } from "fumadocs-core/search/server";
import {
  type Language,
  languageParam,
  languages,
  parseLanguage,
} from "./language";
import { languageSource, source } from "./source";

const everyLanguage = createFromSource(source);

function createLanguageSearch(language: Language) {
  const pages = languageSource(language);
  return createFromSource({
    ...pages,
    getPages: () =>
      pages
        .getPages()
        .flatMap(
          ({ slugs }) => source.getPage(slugs, { props: { language } }) ?? [],
        ),
  });
}

const languageSearch = new Map(
  languages.map(({ id }) => [id, createLanguageSearch(id)]),
);

export function searchServer(language?: Language) {
  return (language && languageSearch.get(language)) ?? everyLanguage;
}

export function serveSearch({ request }: { request: Request }) {
  const { searchParams } = new URL(request.url);
  const language = parseLanguage(searchParams.get(languageParam));
  return searchServer(language).GET(request);
}
