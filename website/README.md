# borril.com

The Borril website and documentation, built with [Fumadocs](https://fumadocs.dev) on TanStack Start and run with Bun. Development and builds also need Python 3.10 or later on `PATH` as `python3` to read the local Python SDK. The deployed site only needs Bun.

```sh
bun install
bun run dev          # http://localhost:3000
bun run build        # production build
bun run start        # serve the production build
python3 -m unittest test_python_reference
bun test
bun run types:check
bun run lint
```

## Layout

| Path                                                              | What it holds                                                                                                           |
| ----------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `content/docs/`                                                   | The documentation pages, as MDX. See [Sections](#sections).                                                             |
| `src/routes/index.tsx`                                            | The landing page at `/`.                                                                                                |
| `src/routes/docs/`                                                | The documentation layout and page renderer.                                                                             |
| `src/routes/llms[.]txt.ts`, `llms-full[.]txt.ts`, `{$}[.]md.ts`   | Plain-text versions of the docs for language models. Any page is also available as Markdown by adding `.md` to its URL. |
| `src/routes/changelog.tsx`                                        | The [changelog](#changelog) at `/changelog`.                                                                            |
| `src/routes/skills/$.ts`                                          | Serves the agent skills in the repository's `skills/` folder at `/skills/...`.                                          |
| `src/routes/og/docs/$.ts`                                         | Open Graph images for each page, generated with [Takumi](https://takumi.kane.tw).                                       |
| `src/routes/api/search.ts`, `robots[.]txt.ts`, `sitemap[.]xml.ts` | Search, sitemap and robots endpoints.                                                                                   |
| `src/lib/`                                                        | Shared site metadata, the Fumadocs source and layout options.                                                           |
| `src/components/`                                                 | Homepage animations, diagrams and MDX components.                                                                       |
| [`DESIGN.md`](DESIGN.md)                                          | The visual guide for typography, colour, artwork, diagrams and motion.                                                  |
| `WRITING.md`                                                      | The style guide. Read it before writing or editing a page.                                                              |

## Sections

The docs have four sections, listed in the menu above the sidebar. Each is a folder whose `meta.json` sets `"root": true`, so the sidebar shows only that section's pages:

| Section     | Folder                    | URL               |
| ----------- | ------------------------- | ----------------- |
| Get started | `content/docs/(start)/`   | `/docs`           |
| Guides      | `content/docs/guides/`    | `/docs/guides`    |
| CLI         | `content/docs/cli/`       | `/docs/cli`       |
| Reference   | `content/docs/reference/` | `/docs/reference` |

A folder name in parentheses groups pages without adding to their URL. Every page must sit inside one of these folders; a page outside them would get a sidebar with every section in it. Inside a section, each subfolder is a collapsible group in the sidebar; a group in parentheses, such as `guides/(build)/`, keeps its pages' URLs unchanged. Each folder's `meta.json` lists its pages in sidebar order and sets the group's title and icon (a [Lucide](https://lucide.dev/icons) name). A section's landing page sets `sidebarTitle: Overview` in its frontmatter, so the sidebar doesn't repeat the section's name.

## Changelog

`/changelog` is the repository's [`CHANGELOG.md`](../CHANGELOG.md), read by `changelog.ts` at build time, so an entry is only ever written there. The page, search, the sitemap, `llms.txt` and `/changelog.md` all follow from it.

- `## [1.2.3] - 2026-01-31` starts a version. `/changelog#1.2.3` links to it, and `/changelog#1.2.3-fixed` to one of its groups. The page sorts versions, newest first.
- `## [Unreleased]` and `## [1.2.3] - Unreleased` stay off the page. A version without a date is shown without one.
- `### Added`, `Changed`, `Deprecated`, `Removed`, `Fixed` and `Security` are the groups. An empty one is left out.
- Links to `https://borril.com` become internal, and a path in the repository links to GitHub.
- Anything else at these heading levels, a repeated version or group, and raw HTML stop the build with the line number.

## Languages

Readers pick Python, TypeScript or Rust under the title of a page that differs by language, or on its code blocks. In Reference the choice is under the section menu, and the sidebar lists only that language's SDK. It is kept in the `borril-language` cookie, which the server reads, so a page arrives in the right language. `?lang=typescript` in a URL sets it. Under `/docs/reference/python/`, `typescript/` and `rust/` the URL decides. The homepage sample uses the same choice. A language in front of a plain-text path, as in `/typescript/docs/quickstart.md`, `/typescript/llms.txt` and `/typescript/llms-full.txt`, gives that language alone, leaves out the other references and links to pages in the same language. `?lang=` does the same, and the MCP tools take `language`. In front of a docs page, it redirects to the page with `?lang=`.

| Path                                    | What it does                                                                                                |
| --------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `src/lib/language.ts`                   | The languages, the cookie and URL names, and the matching page in another reference.                        |
| `src/lib/language-choice.tsx`           | The reader's language in React, shared between tabs.                                                        |
| `src/lib/remark-languages.ts`           | Turns `<Language>` and language tabs into Fumadocs `<show>` conditions, which contents and headings follow. |
| `src/components/language-select.tsx`    | The switch on pages, the menu in the references, and the section list for a language.                       |
| `src/lib/llms.tsx`, `src/lib/search.ts` | Markdown and search results for one language, or for all of them.                                           |

## Writing

Follow [`WRITING.md`](WRITING.md). Every code example must run against the current release, and every name, flag and default must match the source. A new page needs an entry in its folder's `meta.json` to appear in the sidebar.

## Deploying

The site is a TanStack Start server app built with Vite and Nitro: the search API, the docs MCP server at `/api/mcp`, the Markdown negotiation in `src/start.ts`, the `.md` routes and the `/skills` route need a server. The Open Graph images are prerendered at build time, one per page in `content/docs/` and one for the changelog. Nitro picks its output from the build environment: on Vercel it writes a Vercel deployment, elsewhere a Node server that `bun run start` serves behind a reverse proxy. Build it from this folder inside the repository, because `/skills` bundles `../skills` at build time.

Production runs at `https://borril.com`. The URL is set in `src/lib/shared.ts` and used for metadata, the sitemap and `robots.txt`.
