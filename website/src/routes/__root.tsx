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
import { createServerFn } from "@tanstack/react-start";
import {
  getCookie,
  getRequestUrl,
  setCookie,
} from "@tanstack/react-start/server";
import { RootProvider } from "fumadocs-ui/provider/tanstack";
import type { ReactNode } from "react";
import {
  defaultLanguage,
  languageCookie,
  languageCookieAge,
  languageParam,
  parseLanguage,
  referenceLanguage,
} from "@/lib/language";
import { LanguageProvider, useLanguage } from "@/lib/language-choice";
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
  loader: () => readLanguage(),
  staleTime: Infinity,
  component: RootComponent,
});

const readLanguage = createServerFn({ method: "GET" }).handler(() => {
  const { pathname, searchParams } = getRequestUrl();
  const stored = parseLanguage(getCookie(languageCookie));
  const picked =
    parseLanguage(searchParams.get(languageParam)) ??
    (stored ? undefined : referenceLanguage(pathname));
  if (picked) {
    setCookie(languageCookie, picked, {
      path: "/",
      maxAge: languageCookieAge,
      sameSite: "lax",
    });
  }
  return picked ?? stored ?? defaultLanguage;
});

function Providers({ children }: { children: ReactNode }) {
  const api = `/api/search?${languageParam}=${useLanguage()}`;
  return <RootProvider search={{ options: { api } }}>{children}</RootProvider>;
}

function RootComponent() {
  const language = Route.useLoaderData();
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <HeadContent />
      </head>
      <body className="flex min-h-screen flex-col">
        <LanguageProvider initial={language}>
          <Providers>
            <Outlet />
          </Providers>
        </LanguageProvider>
        <Scripts />
      </body>
    </html>
  );
}
