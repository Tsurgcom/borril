import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { type TestContext, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { resolveSkills, Skill } from "../src/skills.ts";

function tempDir(t: TestContext): string {
  const root = mkdtempSync(join(tmpdir(), "borril-skills-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function writeSkill(root: string, name: string, frontmatter: string, body: string): string {
  const dir = join(root, name);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "SKILL.md"), `---\n${frontmatter}\n---\n${body}`);
  return dir;
}

test("fromPath parses frontmatter", (t) => {
  const root = tempDir(t);
  const dir = writeSkill(
    root,
    "pdf-forms",
    "# comment\n" +
      'name: "pdf-forms"\n' +
      "description: >\n" +
      "  Fill in PDF forms: text fields and\n" +
      "  checkboxes. Use when given a form.\n" +
      "license: Apache-2.0\n" +
      "metadata:\n" +
      "  name: not-the-name\n" +
      "  description: nested",
    "\n# PDF forms\n\nRead every field before writing.\n",
  );
  const skill = Skill.fromPath(dir);
  assert.equal(skill.name, "pdf-forms");
  assert.equal(
    skill.description,
    "Fill in PDF forms: text fields and checkboxes. Use when given a form.",
  );
  assert.equal(skill.instructions, "# PDF forms\n\nRead every field before writing.");
  assert.equal(skill.version, "1.0.0");
  assert.deepEqual(Skill.fromPath(join(dir, "SKILL.md")), skill);
  assert.deepEqual(Skill.fromPath(pathToFileURL(dir)), skill);

  const plain = writeSkill(
    root,
    "notes",
    "name: notes\ndescription: 'Keep tidy notes, it''s easy' # trailing",
    "Write short notes.",
  );
  assert.equal(Skill.fromPath(plain).description, "Keep tidy notes, it's easy");
});

test("line endings, byte order marks and Unicode spaces are read as Python reads them", (t) => {
  const root = tempDir(t);
  const write = (name: string, text: string): Skill => {
    mkdirSync(join(root, name));
    writeFileSync(join(root, name, "SKILL.md"), text);
    return Skill.fromPath(join(root, name));
  };
  const crlf = write("crlf", "---\r\nname: crlf\r\ndescription: D.\r\n---\r\nBody\r\nmore\r\n");
  assert.equal(crlf.instructions, "Body\r\nmore");
  const bom = write("bom", "\ufeff---\nname: bom\ndescription: D.\n---\n\ufeffBody\u00a0\n");
  assert.equal(bom.instructions, "\ufeffBody");
  const dashes = write("dashes", "---\nname: dashes\ndescription: a\u2003 b\n---\nB\n---\nC\x85");
  assert.equal(dashes.instructions, "B\n---\nC");
  assert.equal(dashes.description, "a b");
});

test("the repository's example skill hashes as it does in Python", () => {
  const examples = fileURLToPath(new URL("../../python/examples/skills", import.meta.url));
  const [skill, ...rest] = Skill.discover(examples);
  assert.equal(rest.length, 0);
  assert.equal(skill?.name, "release-notes");
  assert.equal(skill?.sha256, "54a2b2072b9e839601aece1baff7b40465b202e46489d7a5e9ed19e0df2dd427");
});

test("discover finds one skill or a collection", (t) => {
  const root = tempDir(t);
  writeSkill(root, "beta", "name: beta\ndescription: Second.", "B.");
  writeSkill(root, "alpha", "name: alpha\ndescription: First.", "A.");
  mkdirSync(join(root, "not-a-skill"));
  const names = (path: string): string[] => Skill.discover(path).map((skill) => skill.name);
  assert.deepEqual(names(root), ["alpha", "beta"]);
  assert.deepEqual(names(join(root, "beta")), ["beta"]);
  assert.deepEqual(names(join(root, "beta", "SKILL.md")), ["beta"]);
  assert.throws(() => names(join(root, "not-a-skill")), /no SKILL\.md/);
  assert.throws(() => names(join(root, "absent")), /not a skill directory/);
  assert.throws(() => names("./absent"), {
    message: `${resolve("absent")}: not a skill directory`,
  });
  assert.throws(() => Skill.fromPath(join(root, "absent")), { name: "BorrilNotFoundError" });
});

test("invalid skill files are refused", (t) => {
  const root = tempDir(t);
  const cases: [string, string, string, RegExp][] = [
    ["wrong-dir", "name: other\ndescription: D.", "Body.", /name must match its directory/],
    ["Upper", "name: Upper\ndescription: D.", "Body.", /name must match its directory/],
    ["no-desc", "name: no-desc", "Body.", /description must contain/],
    ["long-desc", `name: long-desc\ndescription: ${"e".repeat(1025)}`, "B", /1-1024 characters/],
    ["empty-body", "name: empty-body\ndescription: D.", "\n", /instructions are empty/],
    ["colon", "name: colon\ndescription: Use when: asked.", "Body.", /quote the description/],
    ["no-colon", "name: no-colon\nwhat", "Body.", /invalid frontmatter line 'what'/],
    ["huge", "name: huge\ndescription: D.", "x".repeat(16 * 1024), /exceeds 16384 bytes/],
  ];
  for (const [name, frontmatter, body, message] of cases) {
    const dir = writeSkill(root, name, frontmatter, body);
    assert.throws(() => Skill.fromPath(dir), { name: "BorrilValueError", message });
  }
  const bare = writeSkill(root, "bare", "", "");
  writeFileSync(join(bare, "SKILL.md"), "name: bare\n");
  assert.throws(() => Skill.fromPath(bare), /expected YAML frontmatter/);
  writeFileSync(join(bare, "SKILL.md"), "---\nname: bare\n");
  assert.throws(() => Skill.fromPath(bare), /missing closing frontmatter/);
  writeFileSync(join(bare, "SKILL.md"), Buffer.from([0x2d, 0xff]));
  assert.throws(() => Skill.fromPath(bare), /must be UTF-8 text/);
});

test("text resources are read and everything else is left out", (t) => {
  const dir = writeSkill(tempDir(t), "pdf-forms", "name: pdf-forms\ndescription: Forms.", "Body.");
  const write = (path: string, data: string | Buffer): void => {
    mkdirSync(join(dir, path, ".."), { recursive: true });
    writeFileSync(join(dir, path), data);
  };
  write("references/fields.md", "FIELDS");
  write("references/UPPER.TXT", "\ufeffup");
  write("references/image.png", Buffer.from([0x89, 0x50]));
  write("references/.hidden.md", "hidden");
  write("references/tick`.md", "tick");
  write("assets/deep/data.json", "{}");
  write("other/skip.md", "skip");
  const skill = Skill.fromPath(dir);
  assert.deepEqual(Object.entries(skill.resources), [
    ["assets/deep/data.json", "{}"],
    ["references/UPPER.TXT", "\ufeffup"],
    ["references/fields.md", "FIELDS"],
  ]);
  assert.deepEqual(skill.toWire().resources, skill.resources);
  const plain = new Skill({ name: "plain", description: "d", instructions: "i" });
  assert.equal("resources" in plain.toWire(), false);

  symlinkSync(join(dir, "references/fields.md"), join(dir, "references/link.md"));
  assert.throws(() => Skill.fromPath(dir), /symlinked skill resources/);
});

test("resources outside the limits are refused", (t) => {
  const root = tempDir(t);
  const cases: [string, (dir: string) => void, RegExp][] = [
    [
      "deep",
      (dir) => mkdirSync(join(dir, "assets/a/b/c/d"), { recursive: true }),
      /nesting is too deep/,
    ],
    [
      "large",
      (dir) => {
        mkdirSync(join(dir, "assets"));
        writeFileSync(join(dir, "assets/a.md"), "x".repeat(64 * 1024 + 1));
      },
      /exceeds 65536 bytes/,
    ],
    [
      "many",
      (dir) => {
        mkdirSync(join(dir, "assets"));
        for (let index = 0; index < 65; index += 1) {
          writeFileSync(join(dir, `assets/${index}.md`), "x");
        }
      },
      /more than 64 resources/,
    ],
    [
      "quote",
      (dir) => {
        mkdirSync(join(dir, "assets"));
        writeFileSync(join(dir, 'assets/a".md'), "x");
      },
      /no double quotes/,
    ],
    [
      "binary",
      (dir) => {
        mkdirSync(join(dir, "assets"));
        writeFileSync(join(dir, "assets/a.md"), Buffer.from([0xff]));
      },
      /must be UTF-8 text/,
    ],
    ["linked", (dir) => symlinkSync(root, join(dir, "assets")), /must be a real directory/],
    ["file", (dir) => writeFileSync(join(dir, "assets"), "x"), /must be a real directory/],
  ];
  for (const [name, prepare, message] of cases) {
    const dir = writeSkill(root, name, `name: ${name}\ndescription: D.`, "Body.");
    prepare(dir);
    assert.throws(() => Skill.fromPath(dir), { name: "BorrilValueError", message });
  }
});

test("a skill made in code is checked", () => {
  const base = { name: "x", description: "D.", instructions: "I." };
  assert.throws(() => new Skill({ ...base, description: " " }), /description must not be empty/);
  const large = { "a.md": "x".repeat(64 * 1024 + 1) };
  assert.throws(() => new Skill({ ...base, resources: large }), /exceeds 65536 bytes/);
  const many = Object.fromEntries(Array.from({ length: 65 }, (_, i) => [`${i}.md`, "x"]));
  assert.throws(() => new Skill({ ...base, resources: many }), /more than 64 resources/);
  const wrong = { "a.md": 1 } as unknown as Record<string, string>;
  assert.throws(() => new Skill({ ...base, resources: wrong }), TypeError);
});

test("available and pinned skills are resolved together", (t) => {
  const root = tempDir(t);
  writeSkill(root, "alpha", "name: alpha\ndescription: First.", "A.");
  writeSkill(root, "beta", "name: beta\ndescription: Second.", "B.");
  const inline = new Skill({ name: "inline", description: "Inline.", instructions: "I." });
  const [available, pinned] = resolveSkills([root, inline, inline], join(root, "beta"));
  assert.deepEqual(
    available.map((skill) => skill.name),
    ["alpha", "inline"],
  );
  assert.deepEqual(
    pinned.map((skill) => skill.name),
    ["beta"],
  );
  const clash = new Skill({ name: "alpha", description: "Other.", instructions: "X." });
  assert.throws(() => resolveSkills([root, clash]), {
    name: "BorrilValueError",
    message:
      `two different skills are named 'alpha', from ${join(root, "alpha")} ` +
      "and from a Skill built in code",
  });
  assert.throws(() => resolveSkills([3 as unknown as string]), TypeError);
});

test("a skill made from a path points to fromPath", () => {
  const Bare = Skill as unknown as new (options?: unknown) => Skill;
  for (const options of [undefined, "./skills/review"]) {
    assert.throws(() => new Bare(options), { name: "TypeError", message: /Skill\.fromPath/ });
  }
});
