import { createFileRoute, notFound } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import {
  AnchorProvider,
  ScrollProvider,
  TOCItem,
  type TOCItemType,
} from "fumadocs-core/toc";
import { Heading } from "fumadocs-ui/components/heading";
import { InlineTOC } from "fumadocs-ui/components/inline-toc";
import { HomeLayout } from "fumadocs-ui/layouts/home";
import { type ComponentProps, Suspense, useMemo, useRef } from "react";
import { getMDXComponents } from "@/components/mdx";
import { baseOptions } from "@/lib/layout.shared";
import { pageHead } from "@/lib/page-head";
import { changelogRoute, getPageImageUrl } from "@/lib/shared";
import { changelogClient, source } from "@/lib/source";

export const Route = createFileRoute("/changelog")({
  component: ChangelogPage,
  loader: async () => {
    const data = await serverLoader();
    await changelogClient.get(data.path)?.preload();
    return data;
  },
  head: ({ loaderData }) => (loaderData ? pageHead(loaderData) : {}),
});

const serverLoader = createServerFn({ method: "GET" }).handler(async () => {
  const page = source.getPageByUrl(changelogRoute);
  if (!page) throw notFound();
  const { headings } = await page.data.structuredData();
  return {
    path: page.path,
    title: page.data.title,
    description: page.data.description,
    url: page.url,
    imageUrl: getPageImageUrl(page).url,
    releases: headings
      .filter(({ id, content }) => content.startsWith(id))
      .map(({ content }) => content),
  };
});

const dateFormat = new Intl.DateTimeFormat("en-US", {
  dateStyle: "medium",
  timeZone: "UTC",
});

function splitRelease(release: string) {
  const [version = "", date] = release.split(" - ");
  return { version, date };
}

function Release({ children }: { children: string }) {
  const { version, date } = splitRelease(children);
  return (
    <>
      <span>{version}</span>{" "}
      {date && (
        <time
          dateTime={date}
          className="ms-2 whitespace-nowrap text-sm font-normal text-fd-muted-foreground [font-family:var(--font-finlandica)]"
        >
          {dateFormat.format(new Date(date))}
        </time>
      )}
    </>
  );
}

function ReleaseHeading({ children, ...props }: ComponentProps<"h2">) {
  return (
    <Heading as="h2" className="not-first:border-t not-first:pt-10" {...props}>
      <Release>{String(children)}</Release>
    </Heading>
  );
}

const components = getMDXComponents({ h2: ReleaseHeading });

function Versions({ items }: { items: TOCItemType[] }) {
  const container = useRef<HTMLElement>(null);
  return (
    <nav
      ref={container}
      aria-label="Versions"
      className="sticky top-14 max-h-[calc(100dvh-3.5rem)] overflow-y-auto overscroll-contain py-12 max-lg:hidden"
    >
      <ScrollProvider containerRef={container}>
        {items.map(({ url, title }) => (
          <TOCItem
            key={url}
            href={url}
            className="flex items-baseline justify-between rounded-md px-3 py-1.5 font-medium tabular-nums transition-colors hover:bg-fd-accent data-[active=true]:text-fd-primary"
          >
            {title}
          </TOCItem>
        ))}
      </ScrollProvider>
    </nav>
  );
}

function Content() {
  const { path, title, releases } = Route.useLoaderData();
  const items = useMemo(
    () =>
      releases.map((release) => ({
        title: <Release>{release}</Release>,
        url: `#${splitRelease(release).version}`,
        depth: 2,
      })),
    [releases],
  );
  const MDX = changelogClient.get(path)?.body;
  if (!MDX) throw new Error(`unknown page: ${path}`);

  return (
    <AnchorProvider toc={items} single>
      <div className="mx-auto grid w-full max-w-5xl items-start gap-x-16 px-6 lg:grid-cols-[14rem_minmax(0,1fr)]">
        <Versions items={items} />
        <article id="nd-page" className="min-w-0 py-12">
          <h1>{title}</h1>
          <InlineTOC items={items} className="mt-6 lg:hidden">
            Versions
          </InlineTOC>
          <div className="prose mt-6 wrap-anywhere">
            <MDX components={components} />
          </div>
        </article>
      </div>
    </AnchorProvider>
  );
}

function ChangelogPage() {
  return (
    <HomeLayout {...baseOptions()}>
      <Suspense>
        <Content />
      </Suspense>
    </HomeLayout>
  );
}
