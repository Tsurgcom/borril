import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { appName, githubUrl } from "./shared";

function Logo() {
  return (
    <span className="font-display text-4xl leading-none text-fd-foreground">
      {appName}
    </span>
  );
}

export function baseOptions(): BaseLayoutProps {
  return {
    nav: {
      title: <Logo />,
    },
    links: [{ text: "Docs", url: "/docs", active: "nested-url" }],
    githubUrl,
  };
}
