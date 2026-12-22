import { createFileRoute, notFound, useLocation } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import type { TOCItemType } from "fumadocs-core/toc";
import {
  DocsBody,
  DocsDescription,
  DocsPage,
  DocsTitle,
  MarkdownCopyButton,
  ViewOptionsPopover,
} from "fumadocs-ui/layouts/spacious/page";
import { Suspense, use, useEffect } from "react";
import { LanguageSwitch } from "@/components/language-select";
import { getMDXComponents } from "@/components/mdx";
import { ModelSwap } from "@/components/model-picker";
import { NotFoundContent } from "@/components/not-found";
import {
  inReference,
  languageParam,
  languages,
  referenceLanguage,
  variesByLanguage,
} from "@/lib/language";
import { useLanguage } from "@/lib/language-choice";
import { appName, getPageImageUrl, gitConfig, siteUrl } from "@/lib/shared";
import { docsClient, source } from "@/lib/source";

export const Route = createFileRoute("/docs/$")({
  component: PageComponent,
  notFoundComponent: NotFoundContent,
  loader: async ({ params }) => {
    const slugs = params._splat?.split("/").filter(Boolean) ?? [];
    const data = await serverLoader({ data: slugs });
    await Promise.all([
      docsClient.getPage(data.path)?.preload(),
      ...languages.map(({ id }) =>
        docsClient.getPage(data.path, { language: id })?.preload(),
      ),
    ]);
    return data;
  },
  head: ({ loaderData }) => {
    if (!loaderData) return {};
    const title = `${loaderData.title} · ${appName}`;
    const imageUrl = `${siteUrl}${loaderData.imageUrl}`;
    const meta = [
      { title },
      { property: "og:title", content: title },
      { property: "og:image", content: imageUrl },
      { name: "twitter:card", content: "summary_large_image" },
      { name: "twitter:title", content: title },
      { name: "twitter:image", content: imageUrl },
    ];
    if (loaderData.description) {
      meta.push(
        { name: "description", content: loaderData.description },
        { property: "og:description", content: loaderData.description },
        { name: "twitter:description", content: loaderData.description },
      );
    }
    return {
      meta,
      links: [{ rel: "canonical", href: `${siteUrl}${loaderData.url}` }],
    };
  },
});

const serverLoader = createServerFn({
  method: "GET",
})
  .validator((slugs: string[]) => slugs)
  .handler(async ({ data: slugs }) => {
    const page = source.getPage(slugs);
    if (!page) throw notFound();

    return {
      path: page.path,
      title: page.data.title,
      description: page.data.description,
      full: page.data.full,
      intro: page.slugs.length === 0,
      url: page.url,
      varies:
        !referenceLanguage(page.url) &&
        variesByLanguage(await page.data.getText("processed")),
      imageUrl: getPageImageUrl(page).url,
    };
  });

function useHiddenHeading(headings: TOCItemType[]) {
  const hash = useLocation({ select: (location) => location.hash });
  useEffect(() => {
    if (!hash || document.getElementById(hash)) return;
    const index = headings.findIndex(({ url }) => url === `#${hash}`);
    headings
      .slice(0, index + 1)
      .map(({ url }) => document.getElementById(url.slice(1)))
      .findLast((heading) => heading !== null)
      ?.scrollIntoView();
  }, [hash, headings]);
}

function Content({
  path,
  title,
  description,
  full,
  intro,
  url,
  varies,
}: {
  path: string;
  title: string;
  description?: string;
  full?: boolean;
  intro: boolean;
  url: string;
  varies: boolean;
}) {
  const language = useLanguage();
  const page = docsClient.getPage(path);
  if (!page) throw new Error(`unknown page: ${path}`);

  const { toc: everyHeading } = use(page.load());
  const variants = languages
    .map(({ id }) => docsClient.getPage(path, { language: id })?.load())
    .map((loading) => loading && use(loading));
  const toc =
    variants[languages.findIndex(({ id }) => id === language)]?.toc ?? [];
  const MDX = page.body;
  const markdownUrl = `${varies ? `/${language}` : ""}${url}.md`;
  const query = varies ? `?${languageParam}=${language}` : "";
  useHiddenHeading(everyHeading);

  return (
    <DocsPage toc={toc} full={full} breadcrumb={{ enabled: !intro }}>
      <header className={intro ? "docs-intro" : "border-b pb-5"}>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <DocsTitle>{title}</DocsTitle>
          <div className="flex items-center gap-2">
            <MarkdownCopyButton markdownUrl={markdownUrl} />
            <ViewOptionsPopover
              markdownUrl={markdownUrl}
              pageUrl={`${siteUrl}${url}${query}`}
              githubUrl={`https://github.com/${gitConfig.user}/${gitConfig.repo}/blob/${gitConfig.branch}/website/content/docs/${encodeURI(path)}`}
            />
          </div>
        </div>
        {!intro && (
          <DocsDescription className="mt-3 mb-0 max-w-[74ch] text-pretty">
            {description}
          </DocsDescription>
        )}
        {varies && !inReference(url) && <LanguageSwitch />}
      </header>
      <DocsBody>
        <MDX components={getMDXComponents()} language={language} />
        <ModelSwap />
      </DocsBody>
    </DocsPage>
  );
}

function PageComponent() {
  const data = Route.useLoaderData();

  return (
    <Suspense>
      <Content {...data} />
    </Suspense>
  );
}
