import { readdir, readFile } from "node:fs/promises";
import path from "node:path";
import { notFound } from "next/navigation";

export const revalidate = false;
export const dynamicParams = false;

const skillsRoot = path.join(process.cwd(), "..", "skills");

async function listFiles(dir: string): Promise<string[]> {
  const entries = await readdir(dir, { withFileTypes: true }).catch(() => []);
  const nested = await Promise.all(
    entries.map(async (entry) => {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) return listFiles(full);
      return entry.name.endsWith(".md") ? [full] : [];
    }),
  );
  return nested.flat();
}

export async function generateStaticParams() {
  const files = await listFiles(skillsRoot);
  return files.map((file) => ({
    path: path.relative(skillsRoot, file).split(path.sep),
  }));
}

export async function GET(
  _req: Request,
  { params }: RouteContext<"/skills/[...path]">,
) {
  const { path: segments } = await params;
  const file = path.join(skillsRoot, ...segments);
  if (!file.startsWith(skillsRoot + path.sep) || !file.endsWith(".md"))
    notFound();
  const text = await readFile(file, "utf8").catch(() => null);
  if (text === null) notFound();
  return new Response(text, {
    headers: { "Content-Type": "text/markdown; charset=utf-8" },
  });
}
