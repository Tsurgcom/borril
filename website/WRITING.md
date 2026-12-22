# Writing the Borril docs

Pages follow the Fumadocs writing guide. Print it in `website/` before you write or edit a page:

```bash
npx @fumadocs/cli@latest agent write
```

After you change pages, build the site and fix every hint the second command prints for those pages:

```bash
bun run build
npx @fumadocs/cli@latest agent
```

The rest of this file is only what is specific to Borril.

## SDK references

`content/docs/reference/python/` and `content/docs/reference/typescript/` are filled in from the SDKs while the site builds. Edit signatures, parameters and descriptions in the docstrings of `sdk/python/borril` and the doc comments of `sdk/typescript/src`. Both references have the same pages.

A new public name appears by itself, next to its neighbours in the source file, or at the end of the "Types and errors" page when its file is new. A public name without a docstring or doc comment stops the build, and so does a TypeScript option without a description. A test fails when a page or skill links to a heading that does not exist in the references.

Write in the pages what the code can't say: introductions, groups, order and links. A heading such as ``### `ModelRef` `` or ``#### `ProviderSpec.scripted()` ``, with `()` on everything callable, decides where that name is described, and text under it follows the description. Under its class, a method's heading can leave the class name out. The first mention of a public name in code formatting becomes a link.

- `<Exports />` lists every name by page.
- `<EventFields />` describes the fields all events share.
- In TypeScript doc comments, `@param`, `@returns`, `@throws {Type}`, `@example`, `@deprecated` and `{@link Name}` work, and any other tag stops the build. `@internal` hides a member.
- In Python docstrings, `Args`, `Attributes`, `Returns`, `Yields`, `Raises`, `Note` and `Examples` work.

`python_reference.py` and `typescript_reference.ts` read the SDKs, and `sdk_reference.ts` arranges the pages. Check them in `website/`:

```bash
python3 -m unittest test_python_reference
bun test typescript_reference.test.ts
```

## Readers

A developer who knows Python, TypeScript or Rust and has called a model API before, but has never used Borril. They don't know what a turn is or what `borrild` does.

Internals pages are for people who work on Borril itself or need its guarantees in depth. They explain how Borril is built, which the guides leave out.

## Languages

Readers pick Python, TypeScript or Rust under a page's title or on any code block, and every page shows only that language. The SDK references have the choice at the top of the sidebar instead. Each topic has one source page.

- Put `tab="Python"`, `tab="TypeScript"` and `tab="Rust"` on adjacent code blocks, in that order, then `tab="CLI"`. The page shows the block in the reader's language, with tabs that switch the whole page. With `tab="CLI"` in the set, the tabs are the reader's language and the CLI.
- When a set has no block in the reader's language, the page shows the first block, under its language's tab.
- Wrap text, headings, tables and lists that apply to some languages in `<Language only="python">`. `only` takes `python`, `typescript` and `rust`, separated by spaces. Leave a blank line after the opening tag and before the closing one.
- Use the same tag inside a sentence, list item or table cell for a name that differs: `<Language only="python">fallback_model</Language><Language only="typescript">fallbackModel</Language>`.
- Keep shared text outside. Give a heading the same words in every language where you can, so that its link works for all readers. A link to a heading the reader's language doesn't have opens the closest heading above it.
- Rust embeds the runtime directly and doesn't cover everything. Where it has no counterpart, say so once and link to what exists.
- Add `?lang=typescript` to a link to open a page in that language. A `.md` URL contains every language; `/typescript/docs/quickstart.md` has one.

## Code

- Every Python block has a TypeScript one with the same behaviour. Show plain JavaScript only where it differs.
- In TypeScript blocks, tool parameters and result fields keep the snake_case names of the Python block, such as `order_id`, so that output, permission rules and approvals read the same in both. Everything else is camelCase.
- Don't use `await using`: Node.js 22 can't parse it. Call `await agent.close()`.
- The example model is `openai/gpt-6.3-astra`. Readers pick their own provider and model on the quickstart, and the site swaps three exact strings in code for their choice: `openai/gpt-6.3-astra`, `export OPENAI_API_KEY=sk-...` and `borril connect openai`. Write them exactly so. Where an Anthropic-compatible provider is set up differently, also show Anthropic with `anthropic/claude-opus-5-5`.
- Take other model IDs from the built-in catalog in `crates/borril-providers/data/models.default.json`.
- `borril agent` is in beta. The `borril` command never reads API keys from environment variables: show `borril connect`, and `--model` or `[agent] model` for the model.
- Examples are realistic Borril apps: a support desk, a tutor, a release-notes writer.
- Placeholders for personal data: `~/projects/support-desk`, `user-42`.

## Components

Besides the Fumadocs components, every page can use these:

- `<Accordions>` and `<Accordion title>`
- `<Files>`, `<Folder>` and `<File>`
- `<TypeTable>`
- `<Language only>`, described in [Languages](#languages)
- `<ArchitectureDiagram />`, `<BarChart chart />` and `<LineChart chart />`, from `src/components/`

## Terms

Use these words with one meaning each, on every page.

| Term      | Meaning                                                                                                                                                                            |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Agent     | A definition: model, instructions, tools, skills and plugins. `Agent` in Python and TypeScript, `AgentDef` in Rust. Its `name` identifies it across restarts.                      |
| Session   | One durable conversation between an agent and one user or scope, named by a key you choose, usually a user ID.                                                                     |
| Key       | The string that names a session, such as `"user-42"`. The same key always reaches the same session.                                                                                |
| Instance  | The stored state behind a session: history, approvals, schedules and memory. Use this word only where the API or protocol does (`InstanceId`, `instance.watch`), and say so.       |
| Turn      | One message in, the agent's work on it, and one outcome.                                                                                                                           |
| Step      | One model call within a turn, together with the tool calls it asked for.                                                                                                           |
| Tool      | A function the model can call, with a typed schema.                                                                                                                                |
| Host      | Your application: the process that registers agents and runs their tools.                                                                                                          |
| Runtime   | The Rust engine that runs turns, `BorrilRuntime`.                                                                                                                                  |
| Daemon    | `borrild`, the runtime as a separate process that Python, TypeScript and other languages talk to.                                                                                  |
| Hibernate | Unload an idle session from memory. It costs nothing until its next message.                                                                                                       |
| Suspend   | Pause a turn durably, for an approval, a question to a person or a long wait, and resume it later, even after a restart.                                                           |
| Outcome   | How a turn ended: completed, suspended or failed. A failure carries a code such as `Cancelled` or `RecoveryRequired`. The full table is in [Turns](/docs/concepts/turns#outcomes). |

Write "Borril" in prose, and `borril` and `borrild` in code formatting for the commands. Write "the model", not "the AI" or "the LLM", and "provider" for a model vendor such as Anthropic or OpenAI.

## What stays out

- Anything not in the released code: future features, ideas and roadmaps.
- Work in progress, internal branches and instructions for contributors, unless the page is about contributing.
- Comparisons with other products by name, outside the Why Borril and Benchmarks pages and the homepage benchmark.
