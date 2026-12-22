import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

const SDK = new URL("../../src/index.ts", import.meta.url).href;

export function writeFiles(root: string, files: Readonly<Record<string, string>>): string {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

export function skillFile(name: string, description: string, body: string): string {
  return `---\nname: ${name}\ndescription: ${description}\n---\n${body}`;
}

export function noteToolFile(prefix: string): string {
  return `import { s, tool } from ${JSON.stringify(SDK)};

export const addNote = tool({
  name: "add_note",
  description: "Save a note.",
  params: { text: s.string("The note.") },
  run: ({ text }) => ${JSON.stringify(prefix)} + text,
});
`;
}
