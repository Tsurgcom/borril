# Designing for Borril

The homepage shows the runtime at work. The docs help a developer follow a turn, inspect a protocol or copy a working example. Both should feel like the same place, even when the landscape disappears.

Use [WRITING.md](WRITING.md) for copy and the [site guide](README.md) for routes and local development.

## Wordmark and type

Use **Borril** in Jersey 10 with a capital B and lowercase remaining letters. Render the name as text in the [navigation](src/lib/layout.shared.tsx) and homepage. The [favicon](public/icon.svg) uses the capital B outline so it can render independently of the site fonts.

| Role                                        | Typeface             | Treatment                                          |
| ------------------------------------------- | -------------------- | -------------------------------------------------- |
| Wordmark, page title, section heading       | Jersey 10            | Regular 400, normal tracking, tight line height    |
| One word of the homepage tagline            | Jersey 10            | Teal, inside a sentence set in Finlandica Text     |
| Prose, navigation, buttons, diagram labels  | Finlandica Text      | Regular for reading, medium for emphasis           |
| Code, keys, commands, protocol fields       | JetBrains Mono       | Preserve case, punctuation and spacing             |
| Changing counts and aligned numeric columns | Surrounding typeface | Apply `tabular-nums` so adjacent labels stay still |

Load fonts in [src/styles/app.css](src/styles/app.css) and link the stylesheet and metadata in [src/routes/__root.tsx](src/routes/__root.tsx). Use `font-display` for display type. The [global stylesheet](src/styles/app.css) already styles documentation titles and top-level H2s. Keep smaller headings and diagram steps in Finlandica Text. At a glance, the reader should be able to find the next section without mistaking a step for a heading.

## Colour and light

Keep large surfaces close to paper or charcoal. The slight blue-green cast is easiest to see beside a neutral surface. Concentrate the stronger teal in links, focus indicators, active paths and the primary action.

| Token in src/styles/app.css   | Light                | Dark                 |
| ----------------------------- | -------------------- | -------------------- |
| `--color-fd-background`       | `#f6f8f7`            | `#121618`            |
| `--color-fd-foreground`       | `#18252b`            | `#e3edef`            |
| `--color-fd-muted-foreground` | `#4a6069`            | `#b1bcbe`            |
| `--color-fd-primary`          | `hsl(175, 84%, 26%)` | `hsl(172, 66%, 50%)` |
| `--color-fd-border`           | `#59727d38`          | `#8ca7af38`          |

Use the semantic tokens in components. Pair filled actions with `fd-primary-foreground`. Let SVGs inherit `currentColor`. A completed step can fill its marker and change its label so the state remains legible without colour.

## Landscape and layout

The [homepage](src/routes/index.tsx) has three horizons. Each one has a job.

- [Relay](public/relay.png) grounds the introduction. Mirror it so the tower sits to the right. Leave clear sky behind the copy and the benchmark, and keep the ridge below both.
- [Signal](public/signal.png) gives the eye a rest between explanations. Let it span the viewport.
- [Tide](public/tide.png) closes the page. Reserve space below the footer links for the sun and the water.

[Landscape](src/components/landscape.tsx) uses luminance masks tinted with the theme’s primary colour. Start at 20% opacity for the ridge and signal, 24% for the sea. Preserve the dither pattern. If text crosses a busy patch on a phone, adjust the crop or reserve more space for the image.

The [repository banner](../.github/assets/borril.png) uses a tighter crop of Relay on a dark background. Keep the wordmark alone in the sky. Badges and links belong below the image.

Use the homepage’s `max-w-7xl` content width and shared gutters. Pair one short explanation with one figure, alternate the sides, and stack them in reading order on narrow screens. Give the growth chart and the code sample the full width. Separate sections with space or a fine rule. Keep the docs reading column clear of landscape art.

Panels on the homepage follow Fumadocs: `rounded-xl border bg-fd-card`, tabs with a thin teal underline, and header or footer strips divided by a rule. The components in [ui](src/components/ui) come from shadcn/ui and use the `fd-*` tokens. In the introduction, the left column and the benchmark panel start and end on the same lines.

[InstallCommand](src/components/install-command.tsx) appears in the introduction and above the footer. Mark a command that does not work yet as coming soon and leave out its copy button.

## Diagrams

Choose the component by the question the reader needs answered.

| Reader’s question                 | Component                                               | Content                                             |
| --------------------------------- | ------------------------------------------------------- | --------------------------------------------------- |
| How do the parts connect?         | [ArchitectureDiagram](src/components/diagrams.tsx)      | The two ways into the runtime, and what it talks to |
| What happens in a turn?           | [ChatDemo](src/components/chat-demo.tsx)                | A chat whose turn survives a restart, then many     |
| How does this flow or branch?     | [Mermaid](src/components/mermaid.tsx)                   | A diagram written in the page                       |
| How much, next to something else? | [BarChart and LineChart](src/components/benchmarks.tsx) | Measured figures                                    |

Keep identifiers selectable and allow long names to wrap. Reserve fenced blocks for code and terminal output. Style components with Tailwind utilities rather than separate stylesheets.

## Benchmarks

The introduction pairs the wordmark with a [tabbed panel](src/components/benchmarks.tsx) of measurements. The [Benchmarks docs](<content/docs/(start)/benchmarks/index.mdx>) use the same charts and explain them. Link the homepage there, not to GitHub.

- Keep every figure in [benchmarks.ts](src/lib/benchmarks.ts) and take it from [the benchmark results](../benchmark/results.md).
- Draw line charts with [Recharts](https://recharts.github.io). It draws nothing on the server, so bar charts are plain markup and are there on the first paint.
- In bar charts Borril is solid teal, the others are dithered over a faint tint of the same grey.
- Draw every dot from one definition: a 4px cell with a soft-edged dot about 1.4px in radius at 60% of the colour's strength. Use `bg-dots` (from `src/styles/app.css`) on HTML and `DotPattern` (from `src/components/dots.tsx`) in SVG; tint with `text-*` and dim with `opacity-*` on the existing tokens. Size dithered areas in whole cells so no dot is cut at an edge; `bg-dots` repeats whole cells only.
- Show one number per bar and no labels inside a line chart. Everything else goes in the tooltip.
- In the docs each chart sits in a card. Its title does the work of a heading, and the text around it never restates its figures.
- Show the results where another harness is as good. A single `fx` agent is as light as a single Borril agent.

## Words on the page

Before adding a line of text, ask what a visitor would miss without it. Leave it out when it:

- explains the control, command or picture beside it, or repeats its number
- narrates an animation, or names a speaker the layout already shows
- describes how Borril or this site is built rather than what the visitor can do
- sits above a heading or a figure as a small label

A note stays when the figure would mislead without it, such as two harnesses using different sandboxes.

## Motion

Use motion to reveal a relationship. In the 100-user comparison, both sides receive the same activity. The changing count of resident agents explains the difference. In a workflow, a branch can finish while its neighbours keep running. Show the join waiting for those neighbours.

Follow the [homepage animations](src/components/home-animations.tsx) for playback and accessibility.

- Start from a deterministic frame on the server and client. Read viewport and motion preferences after mount.
- Play while visible. Provide a keyboard-accessible pause button and a meaningful still frame for reduced motion.
- Let visitors drag a marker that moves through time. Use `Scrubber`, a native range input laid over the drawing, so keys and touch work and a finger can still scroll the page.
- Keep labels fixed as values change. Provide a short text equivalent and hide individual moving marks from assistive technology.
- Identify simulations and link measured results to their source.

The chat under “What does Borril do?” is a phone-shaped panel (9:19, `rounded-[2.75rem]`) below the section’s text, with no status bar or device chrome. Its scripted turn fits without scrolling, and its log clips at the top rather than scrolling, so the page always scrolls under the pointer. Once the answer has been readable for a moment, the camera pulls back: the same phone shrinks into its place in a field of other chats, which fade in outward from it, and the field then drifts slowly sideways. The field is one canvas drawn by [ChatField](src/components/chat-field.ts) from the `fd-*` tokens: real text close up, bars further out, plain bubbles at the smallest size. Its conversations live in [chat-fleet.ts](src/components/chat-fleet.ts); keep them specific and varied. Focusing or sending in the phone, or clicking the field, brings the close-up back. Show no counts or captions over the field.

## Review a change

Check a narrow phone and a wide desktop in both themes. Read headings alone to check the hierarchy. Tab through links and playback controls, then try reduced motion. At 200% zoom, confirm that prose and diagrams reflow and wide code samples scroll within their own bounds.
