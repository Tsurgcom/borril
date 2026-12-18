import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { appName, githubUrl } from "./shared";

export function Logo() {
  return (
    <span className="flex items-center gap-2 font-semibold tracking-tight">
      {/* biome-ignore lint/performance/noImgElement: static SVG mark */}
      <img src="/logo.svg" alt="" width={22} height={22} />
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
