import finlandica400 from "@fontsource/finlandica-text/files/finlandica-text-latin-400-normal.woff2?url";
import finlandica500 from "@fontsource/finlandica-text/files/finlandica-text-latin-500-normal.woff2?url";
import finlandica600 from "@fontsource/finlandica-text/files/finlandica-text-latin-600-normal.woff2?url";
import jersey400 from "@fontsource/jersey-10/files/jersey-10-latin-400-normal.woff2?url";
import jetbrainsMono from "@fontsource-variable/jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2?url";
import {
  createRootRoute,
  HeadContent,
  Outlet,
  Scripts,
} from "@tanstack/react-router";
import { RootProvider } from "fumadocs-ui/provider/tanstack";
import { siteDescription, siteTitle } from "@/lib/shared";
import appCss from "@/styles/app.css?url";

export const Route = createRootRoute({
  head: () => ({
    meta: [
      { charSet: "utf-8" },
      { name: "viewport", content: "width=device-width, initial-scale=1" },
      { title: siteTitle },
      { name: "description", content: siteDescription },
      { name: "twitter:card", content: "summary_large_image" },
    ],
    links: [
      { rel: "icon", href: "/icon.svg", sizes: "any", type: "image/svg+xml" },
      ...[
        jersey400,
        finlandica400,
        finlandica500,
        finlandica600,
        jetbrainsMono,
      ].map((href) => ({
        rel: "preload",
        href,
        as: "font",
        type: "font/woff2",
        crossOrigin: "anonymous" as const,
      })),
      { rel: "stylesheet", href: appCss },
    ],
  }),
  component: RootComponent,
});

function RootComponent() {
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <HeadContent />
      </head>
      <body className="flex min-h-screen flex-col">
        <RootProvider>
          <Outlet />
        </RootProvider>
        <Scripts />
      </body>
    </html>
  );
}
