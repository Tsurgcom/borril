# Designing for Borril

The homepage shows the runtime at work. The docs help a developer follow a turn, inspect a protocol or copy a working example. Both should feel like the same place, even when the landscape disappears.

Use [WRITING.md](WRITING.md) for copy and the [site guide](README.md) for routes and local development.

## Wordmark and type

Use **Borril** in Jersey 10 with a capital B and lowercase remaining letters. Render the name as text in the [navigation](src/lib/layout.shared.tsx) and homepage. The [favicon](public/icon.svg) uses the capital B outline so it can render independently of the site fonts.

| Role                                        | Typeface             | Treatment                                          |
| ------------------------------------------- | -------------------- | -------------------------------------------------- |
| Wordmark, page title, section heading       | Jersey 10            | Regular 400, normal tracking, tight line height    |
| One word of the homepage headline           | Nothing You Could Do | Teal, tilted, one use on the whole site            |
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

The [homepage CSS](src/components/home.module.css) uses luminance masks tinted with the theme’s primary colour. Start at 20% opacity for the ridge and signal, 24% for the sea. Preserve the dither pattern. If text crosses a busy patch on a phone, adjust the crop or reserve more space for the image.

The [repository banner](../.github/assets/borril.png) uses a tighter crop of Relay on a dark background. Keep the wordmark alone in the sky. Badges and links belong below the image.

Use the homepage’s `max-w-6xl` content width and shared gutters. Pair one short explanation with one figure, then stack them in reading order on narrow screens. Separate sections with space or a fine rule. Keep the docs reading column clear of landscape art.

## Diagrams

Choose the component by the question the reader needs answered. See [flow.tsx](src/components/flow.tsx), [diagrams.tsx](src/components/diagrams.tsx) and [flow.module.css](src/components/flow.module.css).

| Reader’s question                          | Component                     | Content                                                 |
| ------------------------------------------ | ----------------------------- | ------------------------------------------------------- |
| What happens next?                         | `Flow`                        | An ordered list with a short action and its consequence |
| Which paths can run independently?         | `Branches`                    | An unordered list with parallel labels                  |
| How are the bytes arranged?                | `WireFrame` or `PackedResult` | Field names, sizes, encoding or bit ranges              |
| Which sessions belong to one agent?        | `SessionLifecycleDiagram`     | A compact timeline, capped at 28rem                     |
| Which part decides and which performs I/O? | `DecisionSplitDiagram`        | A boundary with labelled inputs and effects             |

Keep flow descriptions at 0.875rem and labels close to 0.94rem. Use the dotted connector for sequence. Keep identifiers selectable and allow long names to wrap. Reserve fenced blocks for code and terminal output.

## Benchmark

The introduction shows one measurement, [FleetMemory](src/components/benchmark.tsx), beside the copy. It compares many agents, because that is the headline's claim: a single `fx` agent is as light as a single Borril agent. Borril's bar is solid teal and the others are dithered like the landscape. Take every figure from [the benchmark results](../benchmark/results.md), link to them, and state in the caption what was measured and how the isolation differs. When a new result changes the order, change the headline too.

## Motion

Use motion to reveal a relationship. In the 100-user comparison, both sides receive the same activity. The changing count of resident agents explains the difference. In a workflow, a branch can finish while its neighbours keep running. Show the join waiting for those neighbours.

Follow the [homepage animations](src/components/home-animations.tsx) for playback and accessibility.

- Start from a deterministic frame on the server and client. Read viewport and motion preferences after mount.
- Play while visible. Provide a keyboard-accessible pause button and a meaningful still frame for reduced motion.
- Keep labels fixed as values change. Provide a short text equivalent and hide individual moving marks from assistive technology.
- Identify simulations and link measured results to their source. The 10,000-session replay uses scripted model replies. Its playback speed is illustrative.

## Review a change

Check a narrow phone and a wide desktop in both themes. Read headings alone to check the hierarchy. Tab through links and playback controls, then try reduced motion. At 200% zoom, confirm that prose and diagrams reflow and wide code samples scroll within their own bounds.
