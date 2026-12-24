import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { getTableOfContents } from "fumadocs-core/content/toc";
import { buildChangelog } from "./changelog";

const real = readFileSync(
  new URL("../CHANGELOG.md", import.meta.url),
  "utf8",
).replaceAll("\r\n", "\n");

test("the repository's changelog has every released version, newest first", () => {
  const page = buildChangelog(real);
  const listed = [...real.matchAll(/^## \[(\d[^\]]*)\] - (\d.*)$/gm)].map(
    ([, version, date]) => ({ version, date }),
  );
  assert.ok(listed.length >= 2);
  const releases = getTableOfContents(page).filter(({ depth }) => depth === 2);
  assert.deepEqual(
    releases,
    listed.map(({ version, date }) => ({
      title: `${version} - ${date}`,
      url: `#${version}`,
      depth: 2,
    })),
  );
  assert.doesNotMatch(page, /Unreleased|Keep a Changelog|^\[/m);
});

test("the repository's changelog keeps every released entry", () => {
  const released = real.slice(real.search(/^## \[\d/m));
  const entries = released.match(/^- .+$/gm) ?? [];
  assert.ok(entries.length > 0);
  const page = buildChangelog(real);
  for (const entry of entries) {
    if (!/https:\/\/borril\.com|\]\((?!https?:)/.test(entry)) {
      assert.ok(page.includes(entry), entry);
    }
  }
});

test("groups, versions without a date and link references", () => {
  const page = buildChangelog(`# Changelog

Intro.

## [Unreleased]

### Added

- Not yet.

## [0.5.0] - Unreleased

### Added

- Not yet either.

## [0.2.0]

One paragraph.

### Added

### Changed

- First, see [the notes][notes].

  \`\`\`toml
  ## [9.9.9] - 2026-01-01
  \`\`\`
  - Nested

### Fixed

<!-- nothing yet -->

## 0.1.0 - 2026-01-31

[Unreleased]: https://github.com/Tsurgcom/borril/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Tsurgcom/borril/releases/tag/v0.2.0
[notes]: https://borril.com/docs/notes#new
`);
  assert.equal(
    page,
    `## 0.2.0 [#0.2.0]

One paragraph.

### Changed [#0.2.0-changed]

- First, see [the notes][notes].

  \`\`\`toml
  ## [9.9.9] - 2026-01-01
  \`\`\`
  - Nested

## 0.1.0 - 2026-01-31 [#0.1.0]

[notes]: /docs/notes#new
`,
  );
});

test("versions are sorted, with a pre-release below its release", () => {
  const versions = ["0.9.0", "0.10.0-rc.2", "0.10.0", "0.10.0-rc.10", "0.10.1"];
  const page = buildChangelog(
    versions.map((version) => `## [${version}] - 2026-01-31\n`).join("\n"),
  );
  assert.deepEqual(
    [...page.matchAll(/^## (\S+)/gm)].map(([, version]) => version),
    ["0.10.1", "0.10.0", "0.10.0-rc.10", "0.10.0-rc.2", "0.9.0"],
  );
});

test("links to the site are internal and repository paths go to GitHub", () => {
  const links = `- [Docs](https://borril.com/docs/cli?lang=rust#a "Title"), https://borril.com/docs and <https://borril.com/changelog>.
- [Guide](DEVELOPING.md#tests), [other](https://borril.computer/docs) and \`https://borril.com/docs\`.`;
  assert.equal(
    buildChangelog(`## 0.1.0 - 2026-01-31\n\n${links}\n`),
    `## 0.1.0 - 2026-01-31 [#0.1.0]

- [Docs](/docs/cli?lang=rust#a "Title"), [https://borril.com/docs](/docs) and [https://borril.com/changelog](/changelog).
- [Guide](https://github.com/Tsurgcom/borril/blob/master/DEVELOPING.md#tests), [other](https://borril.computer/docs) and \`https://borril.com/docs\`.
`,
  );
});

test("a changelog that can't be read stops the build and names the line", () => {
  const release = "## [0.1.0] - 2026-01-31\n";
  for (const [source, message] of [
    ["", /^CHANGELOG\.md: no released version$/],
    ["## [Unreleased]\n", /no released version/],
    ["## Version one\n", /^CHANGELOG\.md:1: can't read the version/],
    ["\n## [0.1.0] - 31 Jan 2026\n", /^CHANGELOG\.md:2: can't read/],
    ["## [0.1.0] - 2026-02-30\n", /can't read the version/],
    [`${release}${release}`, /:2: 0\.1\.0 is listed twice/],
    [`${release}### Fixd\n`, /:2: "Fixd" is not one of Added, Changed/],
    [`${release}### Fixed\n### Fixed\n`, /:3: 0\.1\.0 has "Fixed" twice/],
    [`### Fixed\n${release}`, /:1: "Fixed" is above the first version/],
    [`${release}# Older\n`, /:2: "Older" is a title below/],
    [`${release}- Reads <name>.\n`, /:2: put <name> in code formatting/],
  ] as const) {
    assert.throws(() => buildChangelog(source), { message });
  }
});
