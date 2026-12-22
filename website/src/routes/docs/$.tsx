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
import { getMDXComponents } from "@/components/mdx";
import { ModelSwap } from "@/components/model-picker";
import { NotFoundContent } from "@/components/not-found";
import { languageParam, languages } from "@/lib/language";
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
}: {
  path: string;
  title: string;
  description?: string;
  full?: boolean;
  intro: boolean;
  url: string;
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
  const query = `?${languageParam}=${language}`;
  useHiddenHeading(everyHeading);

  return (
    <DocsPage toc={toc} full={full} breadcrumb={{ enabled: !intro }}>
      <noscript>
        <nav aria-label="Language" className="flex gap-4 text-sm">
          {languages.map(({ id, name }) => (
            <a
              key={id}
              href={`${url}?${languageParam}=${id}`}
              aria-current={id === language || undefined}
              className="text-fd-muted-foreground underline underline-offset-4 aria-current:text-fd-primary"
            >
              {name}
            </a>
          ))}
        </nav>
      </noscript>
      <header className={intro ? "docs-intro" : "border-b pb-5"}>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <DocsTitle>{title}</DocsTitle>
          <div className="flex items-center gap-2">
            <MarkdownCopyButton markdownUrl={`${url}.md${query}`} />
            <ViewOptionsPopover
              markdownUrl={`${url}.md${query}`}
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
