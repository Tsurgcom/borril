import assert from "node:assert/strict";
import { test } from "node:test";
import { compile, run } from "@mdx-js/mdx";
import {
  rehypeHeading,
  rehypeToc,
  remarkCodeTab,
  remarkGfm,
  remarkHeading,
  remarkShow,
  remarkStructure,
} from "fumadocs-core/mdx-plugins";
import { remarkLLMs } from "fumadocs-core/mdx-plugins/remark-llms";
import { asMarkdown, renderToMarkdown } from "fumadocs-core/server";
import { createElement, type ReactNode } from "react";
import * as runtime from "react/jsx-runtime";
import { renderToStaticMarkup } from "react-dom/server";
import { VFile } from "vfile";
import { type Language, languages } from "./language";
import { keepComponent, remarkLanguages } from "./remark-languages";

const Children = ({ children }: { children?: ReactNode }) => children;
const Unwrap = ({ children }: { children?: ReactNode }) =>
  asMarkdown() ? children : null;
const htmlComponents = {
  Language: Children,
  LanguageCode: ({ only, children }: Record<string, ReactNode>) =>
    createElement("section", { "data-only": only }, children),
  CodeBlockTabs: Children,
  CodeBlockTabsList: ({ children }: { children?: ReactNode }) =>
    createElement("nav", null, children),
  CodeBlockTabsTrigger: Children,
  CodeBlockTab: Children,
};

async function render(source: string, language?: Language) {
  const file = new VFile({
    value: source,
    data: { unstable_runtimeOutputs: true },
  });
  const code = await compile(file, {
    outputFormat: "function-body",
    baseUrl: import.meta.url,
    remarkPlugins: [
      remarkLanguages,
      remarkShow,
      remarkGfm,
      [remarkHeading, { generateToc: false }],
      remarkCodeTab,
      [
        remarkStructure,
        { exportAs: "structuredData", filterElement: keepComponent },
      ],
      remarkLLMs,
    ],
    rehypePlugins: [rehypeToc, rehypeHeading],
  });
  const module = await run(code, runtime as Parameters<typeof run>[1]);
  const props = { language };
  const toc = module.toc as (props: object) => { url: string }[];
  const records = module.structuredData as (
    props: object,
  ) => { content: ReactNode }[];
  const search = await Promise.all(
    records(props).map(({ content }) =>
      renderToMarkdown(content, { target: "search" }),
    ),
  );
  return {
    html: renderToStaticMarkup(
      createElement(module.default, { ...props, components: htmlComponents }),
    ).trim(),
    markdown: await renderToMarkdown(
      createElement(module._markdown as typeof module.default, {
        ...props,
        components: language ? { Language: Unwrap } : undefined,
      }),
    ),
    toc: toc(props).map(({ url }) => url),
    search: search.join("\n"),
  };
}

const prose = `Shared start.

<Language only="python">

## Install with uv

Use \`asyncio\`.

</Language>

<Language only="typescript rust">

## Install

| Tool | Use |
| ---- | --- |
| npm  | yes |

</Language>

<Language only="python">

## Install

Python again.

</Language>

- Set <Language only="python">\`fallback_model\`</Language><Language only="typescript">\`fallbackModel\`</Language> here.

  <Language only="rust">

  Rust in a list.

  </Language>

## Shared end
`;

test("prose shows for its languages only", async () => {
  const python = await render(prose, "python");
  assert.match(python.html, /asyncio/);
  assert.match(python.html, /<code>fallback_model<\/code> here/);
  assert.doesNotMatch(python.html, /fallbackModel|npm/);
  assert.deepEqual(python.toc, ["#install-with-uv", "#install", "#shared-end"]);
  assert.doesNotMatch(python.search, /fallbackModel/);

  const typescript = await render(prose, "typescript");
  assert.match(typescript.html, /npm/);
  assert.doesNotMatch(typescript.html, /asyncio/);
  assert.deepEqual(typescript.toc, ["#install", "#shared-end"]);

  const rust = await render(prose, "rust");
  assert.match(rust.html, /Rust in a list\./);
  assert.match(rust.html, /npm/);
});

test("Markdown for one language has no trace of the others", async () => {
  const { markdown } = await render(prose, "typescript");
  assert.equal(
    markdown.replace(/\n\s*\n/g, "\n\n"),
    `Shared start.

## Install [#install]

| Tool | Use |
| ---- | --- |
| npm  | yes |

- Set \`fallbackModel\` here.

## Shared end [#shared-end]`,
  );
});

test("Markdown without a language labels every variant", async () => {
  const { markdown, search } = await render(prose);
  assert.ok(
    markdown.includes(
      '<Language only="python">\n## Install with uv [#install-with-uv]',
    ),
  );
  assert.ok(
    markdown.includes(
      'Set <Language only="python">`fallback_model`</Language><Language only="typescript">`fallbackModel`</Language> here',
    ),
  );
  assert.doesNotMatch(search, /<Language/);
  assert.match(search, /Use `asyncio`\./);
});

const block = (tab: string) =>
  `\`\`\`text title="${tab}.txt" tab="${tab}"\n${tab} code\n\`\`\`\n`;

test("code in several languages shows one of them in a switch", async () => {
  const source = block("Python") + block("TypeScript");
  const python = await render(source, "python");
  const typescript = await render(source, "typescript");
  const rust = await render(source, "rust");
  assert.equal(
    typescript.html,
    '<section data-only="python typescript"><pre><code class="language-text">TypeScript code\n</code></pre></section>',
  );
  assert.match(python.html, /Python code/);
  assert.doesNotMatch(python.html, /TypeScript code/);
  assert.match(rust.html, /Python code/);
  assert.doesNotMatch(rust.html, /TypeScript code/);
  assert.equal(rust.markdown, block("Python").trim());
  assert.match((await render(source)).markdown, /tab="TypeScript"/);
});

test("a single block is labelled for readers of another language", async () => {
  const source = block("Python");
  const python = await render(source, "python");
  const rust = await render(source, "rust");
  assert.match(rust.html, /<section data-only="python">.*Python code/s);
  assert.match(python.html, /Python code/);
  assert.equal(rust.markdown, source.trim());
});

test("the CLI stays a visible choice beside the language", async () => {
  const source = block("Python") + block("TypeScript") + block("CLI");
  for (const [language, name] of [
    ["python", "Python"],
    ["typescript", "TypeScript"],
    ["rust", "Python"],
  ] as const) {
    const { html } = await render(source, language);
    assert.ok(html.includes(`<nav>${name}CLI</nav>`), html);
  }
});

test("tabs that are not languages are left alone", async () => {
  const source = block("pip") + block("uv");
  for (const { id } of languages) {
    assert.match((await render(source, id)).html, /<nav>pipuv<\/nav>/);
  }
});

test("a missing or misspelt language stops the build", async () => {
  await assert.rejects(render("<Language>x</Language>"), /needs `only`/);
  await assert.rejects(
    render('<Language only="pyhton">x</Language>'),
    /python, typescript, rust/,
  );
});
