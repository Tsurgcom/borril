import assert from "node:assert/strict";
import { test } from "node:test";
import { linkLanguage, splitLanguage, variesByLanguage } from "./language";

test("a language prefix comes off the path", () => {
  assert.deepEqual(splitLanguage("/typescript/docs/quickstart.md"), {
    language: "typescript",
    pathname: "/docs/quickstart.md",
  });
  assert.deepEqual(splitLanguage("/rust/llms.txt"), {
    language: "rust",
    pathname: "/llms.txt",
  });
  for (const pathname of ["/docs/quickstart", "/python", "/pythonic/docs"]) {
    assert.deepEqual(splitLanguage(pathname), {
      language: undefined,
      pathname,
    });
  }
});

test("links between pages keep the language", () => {
  assert.equal(
    linkLanguage(
      'See [tools](/docs/guides/tools#errors), [setup](/docs/installation?lang=rust#rust-crates), [docs](/docs) and <Card href="/docs/cli">.',
      "typescript",
    ),
    'See [tools](/typescript/docs/guides/tools.md#errors), [setup](/rust/docs/installation.md#rust-crates), [docs](/typescript/docs.md) and <Card href="/typescript/docs/cli.md">.',
  );
  const elsewhere = "[a](https://example.com/docs/a) [b](#here) [c](/skills)";
  assert.equal(linkLanguage(elsewhere, "python"), elsewhere);
});

test("only language content makes a page vary", () => {
  assert.ok(variesByLanguage('Use <Language only="rust">x</Language>'));
  assert.ok(variesByLanguage('```ts tab="TypeScript"'));
  assert.ok(!variesByLanguage('```sh tab="pip"'));
});
