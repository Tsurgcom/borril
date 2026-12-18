import { DocsLayout } from "fumadocs-ui/layouts/docs";
import { baseOptions } from "@/lib/layout.shared";
import { appVersion } from "@/lib/shared";
import { source } from "@/lib/source";

export default function Layout({ children }: LayoutProps<"/docs">) {
  return (
    <DocsLayout
      tree={source.getPageTree()}
      {...baseOptions()}
      links={[]}
      sidebar={{
        banner: (
          <div className="rounded-md border bg-fd-card px-3 py-2 font-mono text-xs text-fd-muted-foreground">
            Borril <span className="text-fd-primary">{appVersion}</span>{" "}
            documentation
          </div>
        ),
      }}
    >
      {children}
    </DocsLayout>
  );
}
