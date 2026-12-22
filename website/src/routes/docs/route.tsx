import { createFileRoute, Outlet } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import { useFumadocsLoader } from "fumadocs-core/source/client";
import { DocsLayout } from "fumadocs-ui/layouts/spacious";
import { useLanguageNavigation } from "@/components/language-select";
import { baseOptions } from "@/lib/layout.shared";
import { source } from "@/lib/source";

export const Route = createFileRoute("/docs")({
  component: Layout,
  loader: () => serverLoader(),
  staleTime: Infinity,
  headers: () => ({ Vary: "Accept, Cookie" }),
});

const serverLoader = createServerFn({
  method: "GET",
}).handler(async () => ({
  pageTree: await source.serializePageTree(source.getPageTree()),
}));

function Layout() {
  const { pageTree } = useFumadocsLoader(Route.useLoaderData());
  const { tree, tabs } = useLanguageNavigation(pageTree);

  return (
    <DocsLayout {...baseOptions()} links={[]} tree={tree} tabs={tabs}>
      <Outlet />
    </DocsLayout>
  );
}
