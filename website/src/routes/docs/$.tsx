import { createFileRoute, notFound } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import {
  DocsBody,
  DocsDescription,
  DocsPage,
  DocsTitle,
  MarkdownCopyButton,
  ViewOptionsPopover,
} from "fumadocs-ui/layouts/spacious/page";
import { Suspense, use } from "react";
import { getMDXComponents } from "@/components/mdx";
import { ModelSwap } from "@/components/model-picker";
import { NotFoundContent } from "@/components/not-found";
import { appName, getPageImageUrl, gitConfig, siteUrl } from "@/lib/shared";
import { docsClient, source } from "@/lib/source";

export const Route = createFileRoute("/docs/$")({
  component: PageComponent,
  notFoundComponent: NotFoundContent,
  loader: async ({ params }) => {
    const slugs = params._splat?.split("/").filter(Boolean) ?? [];
    const data = await serverLoader({ data: slugs });
    await docsClient.getPage(data.path)?.preload();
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
    return { meta };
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
      markdownUrl: `${page.url}.md`,
      imageUrl: getPageImageUrl(page).url,
    };
  });

function Content({
  path,
  title,
  description,
  full,
  intro,
  markdownUrl,
}: {
  path: string;
  title: string;
  description?: string;
  full?: boolean;
  intro: boolean;
  markdownUrl: string;
}) {
  const page = docsClient.getPage(path);
  if (!page) throw new Error(`unknown page: ${path}`);

  const { toc } = use(page.load());
  const MDX = page.body;

  return (
    <DocsPage toc={toc} full={full} breadcrumb={{ enabled: !intro }}>
      <header className={intro ? "docs-intro" : "border-b pb-5"}>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <DocsTitle>{title}</DocsTitle>
          <div className="flex items-center gap-2">
            <MarkdownCopyButton markdownUrl={markdownUrl} />
            <ViewOptionsPopover
              markdownUrl={markdownUrl}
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
        <MDX components={getMDXComponents()} />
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
