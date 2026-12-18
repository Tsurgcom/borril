import { RootProvider } from "fumadocs-ui/provider/next";
import type { Metadata } from "next";
import { Finlandica_Text, Jersey_10, JetBrains_Mono } from "next/font/google";
import { appName, siteDescription, siteUrl } from "@/lib/shared";
import "./global.css";

const sans = Finlandica_Text({
  subsets: ["latin"],
  variable: "--font-finlandica",
  adjustFontFallback: false,
  fallback: ["Arial", "sans-serif"],
});
const display = Jersey_10({
  subsets: ["latin"],
  weight: "400",
  variable: "--font-jersey",
});
const mono = JetBrains_Mono({
  subsets: ["latin"],
  variable: "--font-jetbrains",
});

export const metadata: Metadata = {
  metadataBase: new URL(siteUrl),
  title: {
    default: `${appName}: durable agents for your product`,
    template: `%s · ${appName}`,
  },
  description: siteDescription,
  openGraph: {
    siteName: appName,
    type: "website",
    url: siteUrl,
    description: siteDescription,
  },
  twitter: { card: "summary_large_image" },
};

export default function Layout({ children }: LayoutProps<"/">) {
  return (
    <html
      lang="en"
      className={`${sans.variable} ${display.variable} ${mono.variable}`}
      suppressHydrationWarning
    >
      <body className="flex flex-col min-h-screen">
        <RootProvider>{children}</RootProvider>
      </body>
    </html>
  );
}
