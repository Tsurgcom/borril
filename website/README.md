# borril.com

The Borril website and documentation, built with [Fumadocs](https://fumadocs.dev) on Next.js and run with Bun.

```sh
bun install
bun run dev          # http://localhost:3000
bun run build        # production build
bun run types:check
bun run lint
```

## Layout

| Path                                                | What it holds                                                                                                           |
| --------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `content/docs/`                                     | The documentation pages, as MDX. See [Sections](#sections).                                                             |
| `app/(home)/`                                       | The landing page at `/`.                                                                                                |
| `app/docs/`                                         | The documentation layout and page renderer.                                                                             |
| `app/llms.txt`, `app/llms-full.txt`, `app/llms.mdx` | Plain-text versions of the docs for language models. Any page is also available as Markdown by adding `.md` to its URL. |
| `app/skills/`                                       | Serves the agent skills in the repository's `skills/` folder at `/skills/...`.                                          |
| `app/og/`                                           | Open Graph images for each page.                                                                                        |
| [`DESIGN.md`](DESIGN.md)                            | The visual guide for typography, colour, artwork, diagrams and motion.                                                  |
| `WRITING.md`                                        | The style guide. Read it before writing or editing a page.                                                              |

## Sections

The docs have seven sections, shown as tabs above each page. Each is a folder whose `meta.json` sets `"root": true`, so the sidebar shows only that section's pages:

| Section     | Folder                           | URL                      |
| ----------- | -------------------------------- | ------------------------ |
| Get started | `content/docs/(start)/`          | `/docs`                  |
| Guides      | `content/docs/guides/`           | `/docs/guides`           |
| CLI         | `content/docs/cli/`              | `/docs/cli`              |
| Python SDK  | `content/docs/reference/python/` | `/docs/reference/python` |
| Rust        | `content/docs/reference/rust/`   | `/docs/reference/rust`   |
| Reference   | `content/docs/reference/(spec)/` | `/docs/reference`        |
| Internals   | `content/docs/internals/`        | `/docs/internals`        |

A folder name in parentheses groups pages without adding to their URL. Every page must sit inside one of these folders; a page outside them would get a sidebar with every section in it. Inside a section, each subfolder is a collapsible group in the sidebar; a group in parentheses, such as `guides/(build)/`, keeps its pages' URLs unchanged. Each folder's `meta.json` lists its pages in sidebar order and sets the group's title and icon (a [Lucide](https://lucide.dev/icons) name). A section's landing page sets `sidebarTitle: Overview` in its frontmatter, so the sidebar doesn't repeat the section's name.

## Writing

Follow [`WRITING.md`](WRITING.md). Every code example must run against the current release, and every name, flag and default must match the source. A new page needs an entry in its folder's `meta.json` to appear in the sidebar.

## Deploying

The site is a Next.js server app: the search API, the Markdown negotiation in `proxy.ts` and the `.md` rewrites need a Node-compatible host such as Vercel, or `bun run build && bun run start` behind a reverse proxy. Build it from this folder inside the repository, because `/skills` reads `../skills` at build time.

Production runs at `https://borril.com`. The URL is set in `lib/shared.ts` and used for metadata, the sitemap and `robots.txt`.
