import defaultMdxComponents from "fumadocs-ui/mdx";
import {
  type ComponentProps,
  createContext,
  type ReactNode,
  useContext,
} from "react";
import { docsRoute } from "./shared";

const DefaultLink = defaultMdxComponents.a;
const PagePathContext = createContext("");

function dirname(filePath: string) {
  const index = filePath.lastIndexOf("/");
  return index === -1 ? "" : filePath.slice(0, index);
}

function joinPath(...paths: string[]) {
  const output: string[] = [];
  for (const item of paths) {
    for (const segment of item.split("/")) {
      if (segment === "..") output.pop();
      else if (segment !== "" && segment !== ".") output.push(segment);
    }
  }
  return output.join("/");
}

function pathToUrl(filePath: string) {
  const segments = filePath.split("/").filter(Boolean);
  const last = segments[segments.length - 1]?.replace(/\.[^./]+$/, "");
  if (last === undefined) return docsRoute;
  if (last === "index") segments.pop();
  else segments[segments.length - 1] = last;
  const slugs = segments.filter(
    (segment) => !(segment.startsWith("(") && segment.endsWith(")")),
  );
  return slugs.length === 0 ? docsRoute : `${docsRoute}/${slugs.join("/")}`;
}

function resolveHref(href: string | undefined, pagePath: string) {
  if (!href || !(href.startsWith("./") || href.startsWith("../"))) return href;
  const match = /^([^?#]*)(.*)$/s.exec(href);
  if (!match) return href;
  const [, target, suffix] = match;
  let decoded = target;
  try {
    decoded = decodeURIComponent(target);
  } catch {}
  const targetPath = joinPath(dirname(pagePath), decoded);
  return `${pathToUrl(targetPath)}${suffix}`;
}

export function PagePathProvider({
  path,
  children,
}: {
  path: string;
  children: ReactNode;
}) {
  return <PagePathContext value={path}>{children}</PagePathContext>;
}

export function RelativeLink({
  href,
  ...props
}: ComponentProps<typeof DefaultLink>) {
  const pagePath = useContext(PagePathContext);
  return <DefaultLink href={resolveHref(href, pagePath)} {...props} />;
}
