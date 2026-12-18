# Writing the Borril docs

This guide is for anyone who writes or edits a page under `content/docs`. Read it before your first page, and come back to it when a page feels hard to write. Most of the time, that means the page is trying to do two jobs.

## Who reads these docs

Assume the reader is a capable developer who has never heard of Borril. They know Python or Rust and have called a model API before. They don't know what a turn is, why a tool call is persisted, or what `borrild` does. Every page has to work for someone who arrived from a search engine and skipped everything before it.

They are also busy. They came for one task, such as adding a tool, asking a person for approval or deploying the daemon. Give them that task first and the theory afterwards.

## Kinds of page

Every page is one of four kinds. Decide which before you write the first line, and don't mix them.

| Kind      | Answers                                  | Shape                                                                                                           |
| --------- | ---------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| Tutorial  | "Teach me Borril."                       | One path from nothing to a working result. Every step runs. No alternatives, no asides.                         |
| Guide     | "How do I do X?"                         | Starts from a working agent and solves one problem. Code first, then what it does and the choices you can make. |
| Concept   | "How does X work, and why?"              | Explains a mechanism and its guarantees. Short examples, links out to guides and reference.                     |
| Reference | "What exactly does X accept and return?" | Complete and dry. Every parameter, default, error and limit, in a consistent layout.                            |

Internals pages are concept pages for people who work on Borril itself or need to reason about its guarantees in depth. They explain how Borril is built, not how to use it.

## Voice

Write the way a senior engineer explains their system to a new colleague: plainly, precisely and without selling.

- Use the second person and the present tense. "Borril stores the call before it runs the tool", not "the call will be stored".
- Use the active voice and name the actor. Say who does what: the host, the runtime, the model, the person.
- Prefer short, common words. Write "use", not "leverage"; "start", not "spin up"; "lets you", not "empowers you to".
- Put one idea in each sentence. If a sentence needs a semicolon, it is usually two sentences.
- State facts without hedging. Write "Borril retries the call three times", not "Borril will typically attempt to retry".
- Be specific. Give the default, the limit, the unit and the name of the flag.

### Words and phrases we don't use

These make a page sound generated or promotional, and readers stop trusting it:

- Filler openers: "In this guide, we will…", "Let's dive in", "It's worth noting that", "Simply", "Just", "Note that". Start with the point.
- Hype: "powerful", "seamless", "robust", "blazing", "effortless", "cutting-edge", "game-changing", "world-class", "enterprise-grade", "magic".
- Throat-clearing summaries: "In summary", "In conclusion", "As we've seen". A page ends when the content ends.
- Rhetorical questions as headings or openers ("Ever wondered how…?").
- Emoji, exclamation marks and decorative bold.
- Em dashes as a style tic. Use a comma, a colon, parentheses or a new sentence. Reserve the em dash for a genuine interruption, and use one per page at most.
- Lists of three adjectives. Pick the one that is true.
- "Easy", "obvious" and "of course". What is easy for you may not be easy for the reader.

## Page structure

Every page starts with frontmatter:

```mdx
---
title: Approvals
description: Pause a turn until a person approves a tool call, then resume it where it stopped.
---
```

- `title` is short and in sentence case. Guides and tutorials name the task ("Stream a turn to a web page"). Concepts and reference pages name the thing ("Sessions", "borrild").
- `description` is one sentence that says what the reader can do or learn, without repeating the title. It appears under the title, in search results and in link previews.
- Don't repeat the title as an `#` heading. Fumadocs renders it.

The first paragraph after the frontmatter says what the page covers and why it matters, in two or three sentences. On guides, show working code within the first screen.

Use `##` for sections and `###` for subsections. Don't go deeper. Headings are in sentence case and name the content or task ("Approve a call from your app"), not a vague theme ("Approval handling").

End guides with a short "Next steps" list of two to four links that follow naturally. Don't add one to reference pages.

## Code

Code is most of what readers copy, so it has to be right.

- Every example runs. Use real imports, real names and real model IDs from the built-in catalog, such as `anthropic/claude-sonnet-5-5`. Never invent an API, a flag or a default. If you can't verify something in the source, leave it out.
- Show complete programs in tutorials and quickstarts. In guides, show the smallest complete piece the reader needs, and keep the imports.
- Give each block a language (`python`, `rust`, `sh`, `toml`, `json`). Use a `title` when the file name matters: ` ```python title="support.py" `.
- Write shell commands without a leading `$`, so they paste cleanly. Show output in a separate block labelled `text`.
- Keep examples realistic: a support desk, a tutor, a release-notes writer. Not `foo`, `bar` and `my_tool`.
- When a feature exists in both Python and Rust, show both in `<Tabs items={['Python', 'Rust']}>`, Python first.
- Use comments in example code only where they tell the reader something the code can't.

## Components

The site uses Fumadocs MDX components. These are available on every page without an import:

- `<Callout>` for information the reader must not miss. Use `type="warn"` for data loss, security and cost, and `type="info"` for the rest. Use no more than two callouts on a page. If everything is a callout, nothing is.
- `<Tabs items={[...]}>` with `<Tab value="...">` for the same thing in different languages or package managers.
- `<Steps>` with `<Step>` for tutorials and installation sequences.
- `<Cards>` with `<Card title href>` for "next steps" grids on landing pages.
- `<Files>`, `<Folder>` and `<File>` to show a project layout.
- `<TypeTable>` for parameter tables in reference pages.

Use a Markdown table when you compare options across a few attributes. Use a list when the items are a sequence or have nothing to compare.

## Terms

Use these words with one meaning each, on every page.

| Term      | Meaning                                                                                                                                                                            |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Agent     | A definition: model, instructions, tools, skills and plugins. `Agent` in Python, `AgentDef` in Rust. Its `name` identifies it across restarts.                                     |
| Session   | One durable conversation between an agent and one user or scope, named by a key you choose, usually a user ID.                                                                     |
| Key       | The string that names a session, such as `"user-42"`. The same key always reaches the same session.                                                                                |
| Instance  | The stored state behind a session: history, approvals, schedules and memory. Use this word only where the API or protocol does (`InstanceId`, `instance.watch`), and say so.       |
| Turn      | One message in, the agent's work on it, and one outcome.                                                                                                                           |
| Step      | One model call within a turn, together with the tool calls it asked for.                                                                                                           |
| Tool      | A function the model can call, with a typed schema.                                                                                                                                |
| Host      | Your application: the process that registers agents and runs their tools.                                                                                                          |
| Runtime   | The Rust engine that runs turns, `BorrilRuntime`.                                                                                                                                  |
| Daemon    | `borrild`, the runtime as a separate process that Python and other languages talk to.                                                                                              |
| Hibernate | Unload an idle session from memory. It costs nothing until its next message.                                                                                                       |
| Suspend   | Pause a turn durably, for an approval, a question to a person or a long wait, and resume it later, even after a restart.                                                           |
| Outcome   | How a turn ended: completed, suspended or failed. A failure carries a code such as `Cancelled` or `RecoveryRequired`. The full table is in [Turns](/docs/concepts/turns#outcomes). |

Write "Borril", never "borril" in prose. Write `borril` and `borrild` in code formatting when you mean the commands. Write "the model", not "the AI" or "the LLM". Write "a person" or "the user" for the human. Write "provider" for a model vendor such as Anthropic or OpenAI.

## What stays out of the docs

- How the docs or the code were written, the state of work in progress, internal branches and plans. Document what ships.
- Anything not in the released code: future features, ideas and roadmaps.
- Repository-internal instructions for contributors, unless the page is about contributing.
- Local paths, user names, email addresses, tokens and other personal data. Use `~/projects/support-desk` and `user-42` style placeholders.
- Comparisons with other products by name.

## Checklist before you publish

1. The page is one kind: tutorial, guide, concept or reference.
2. The first paragraph says what the page is for.
3. Every code block runs as written against the current release.
4. Every name, flag, default and limit matches the source.
5. Every link resolves.
6. Read it aloud. Cut every sentence that a reader would skip.
