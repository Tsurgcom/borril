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
| `content/docs/`                                     | The documentation pages, as MDX. Each folder's `meta.json` sets the order of its sidebar.                               |
| `app/(home)/`                                       | The landing page at `/`.                                                                                                |
| `app/docs/`                                         | The documentation layout and page renderer.                                                                             |
| `app/llms.txt`, `app/llms-full.txt`, `app/llms.mdx` | Plain-text versions of the docs for language models. Any page is also available as Markdown by adding `.md` to its URL. |
| `app/skills/`                                       | Serves the agent skills in the repository's `skills/` folder at `/skills/...`.                                          |
| `app/og/`                                           | Open Graph images for each page.                                                                                        |
| `WRITING.md`                                        | The style guide. Read it before writing or editing a page.                                                              |

## Writing

Follow [`WRITING.md`](WRITING.md). Every code example must run against the current release, and every name, flag and default must match the source. A new page needs an entry in its folder's `meta.json` to appear in the sidebar.

## Deploying

The site is a Next.js server app: the search API, the Markdown negotiation in `proxy.ts` and the `.md` rewrites need a Node-compatible host such as Vercel, or `bun run build && bun run start` behind a reverse proxy. Build it from this folder inside the repository, because `/skills` reads `../skills` at build time.

Production runs at `https://borril.com`. The URL is set in `lib/shared.ts` and used for metadata, the sitemap and `robots.txt`.
