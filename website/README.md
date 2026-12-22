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
| `src/routes/skills/$.ts`                                          | Serves the agent skills in the repository's `skills/` folder at `/skills/...`.                                          |
| `src/routes/og/docs/$.ts`                                         | Open Graph images for each page, generated with [Takumi](https://takumi.kane.tw).                                       |
| `src/routes/api/search.ts`, `robots[.]txt.ts`, `sitemap[.]xml.ts` | Search, sitemap and robots endpoints.                                                                                   |
| `src/lib/`                                                        | Shared site metadata, the Fumadocs source and layout options.                                                           |
| `src/components/`                                                 | Homepage animations, diagrams and MDX components.                                                                       |
| [`DESIGN.md`](DESIGN.md)                                          | The visual guide for typography, colour, artwork, diagrams and motion.                                                  |
| `WRITING.md`                                                      | The style guide. Read it before writing or editing a page.                                                              |

## Sections

The docs have eight sections, shown as tabs above each page. Each is a folder whose `meta.json` sets `"root": true`, so the sidebar shows only that section's pages:

| Section        | Folder                               | URL                          |
| -------------- | ------------------------------------ | ---------------------------- |
| Get started    | `content/docs/(start)/`              | `/docs`                      |
| Guides         | `content/docs/guides/`               | `/docs/guides`               |
| CLI            | `content/docs/cli/`                  | `/docs/cli`                  |
| Python SDK     | `content/docs/reference/python/`     | `/docs/reference/python`     |
| TypeScript SDK | `content/docs/reference/typescript/` | `/docs/reference/typescript` |
| Rust           | `content/docs/reference/rust/`       | `/docs/reference/rust`       |
| Reference      | `content/docs/reference/(spec)/`     | `/docs/reference`            |
| Internals      | `content/docs/internals/`            | `/docs/internals`            |

A folder name in parentheses groups pages without adding to their URL. Every page must sit inside one of these folders; a page outside them would get a sidebar with every section in it. Inside a section, each subfolder is a collapsible group in the sidebar; a group in parentheses, such as `guides/(build)/`, keeps its pages' URLs unchanged. Each folder's `meta.json` lists its pages in sidebar order and sets the group's title and icon (a [Lucide](https://lucide.dev/icons) name). A section's landing page sets `sidebarTitle: Overview` in its frontmatter, so the sidebar doesn't repeat the section's name.

## Languages

Readers pick Python, TypeScript or Rust under the title of a page that differs by language, or on its code blocks. In the SDK references the choice is under the section menu. It is kept in the `borril-language` cookie, which the server reads, so a page arrives in the right language. `?lang=typescript` in a URL sets it. Under `/docs/reference/python/`, `typescript/` and `rust/` the URL decides, and the section menu lists only the reference of the chosen language. The homepage sample uses the same choice. A language in front of a plain-text path, as in `/typescript/docs/quickstart.md`, `/typescript/llms.txt` and `/typescript/llms-full.txt`, gives that language alone, leaves out the other references and links to pages in the same language. `?lang=` does the same, and the MCP tools take `language`. In front of a docs page, it redirects to the page with `?lang=`.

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

The site is a TanStack Start server app built with Vite and Nitro: the search API, the docs MCP server at `/api/mcp`, the Markdown negotiation in `src/start.ts`, the `.md` routes and the `/skills` route need a server. The Open Graph images are prerendered at build time, one per page in `content/docs/`. Nitro picks its output from the build environment: on Vercel it writes a Vercel deployment, elsewhere a Node server that `bun run start` serves behind a reverse proxy. Build it from this folder inside the repository, because `/skills` bundles `../skills` at build time.

Production runs at `https://borril.com`. The URL is set in `src/lib/shared.ts` and used for metadata, the sitemap and `robots.txt`.
