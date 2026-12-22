import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import {
  compareSurfaces,
  type Exceptions,
  type Problem,
  type PythonExport,
  undocumented,
} from "./parity.ts";
import { typescriptSurface } from "./typescript-surface.ts";

const PACKAGE = resolve(import.meta.dirname, "..");

const USAGE = `Checks that the TypeScript SDK offers everything the Python SDK does.

Usage: node scripts/check-parity.ts [--python DIR] [--entry FILE] [--exceptions FILE]

  --python DIR       the borril Python package (default: ../python/borril)
  --entry FILE       the TypeScript entry module (default: src/index.ts)
  --exceptions FILE  the intentional differences (default: scripts/parity-exceptions.json)`;

function pythonSurface(directory: string): Record<string, PythonExport> {
  const script = join(import.meta.dirname, "python_surface.py");
  const output = execFileSync("python3", ["-I", script, directory], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  return JSON.parse(output) as Record<string, PythonExport>;
}

function print(problems: Problem[], missingDocs: string[]): void {
  const modules = [...new Set(problems.map(({ module }) => module))].sort();
  for (const module of modules) {
    console.error(`\n${module}`);
    for (const { path, problem } of problems.filter((item) => item.module === module)) {
      console.error(`  ${path} ${problem}`);
    }
  }
  if (missingDocs.length > 0) {
    console.error("\nno doc comment");
    for (const path of missingDocs) console.error(`  ${path}`);
  }
}

const { values } = parseArgs({
  options: {
    python: { type: "string", default: join(PACKAGE, "../python/borril") },
    entry: { type: "string", default: join(PACKAGE, "src/index.ts") },
    exceptions: { type: "string", default: join(import.meta.dirname, "parity-exceptions.json") },
    help: { type: "boolean", default: false },
  },
});

if (values.help) {
  console.log(USAGE);
} else {
  const python = pythonSurface(values.python);
  const typescript = typescriptSurface(values.entry, PACKAGE);
  const exceptions = JSON.parse(readFileSync(values.exceptions, "utf8")) as Exceptions;
  const problems = compareSurfaces(python, typescript, exceptions);
  const missingDocs = undocumented(typescript);
  print(problems, missingDocs);
  const count = problems.length + missingDocs.length;
  if (count > 0) {
    console.error(`\n${count} parity problem${count === 1 ? "" : "s"}`);
    process.exitCode = 1;
  } else {
    const allowed = Object.keys(exceptions.renamed).length + Object.keys(exceptions.omitted).length;
    console.log(
      `${Object.keys(python).length} Python names have a TypeScript counterpart, ` +
        `with ${allowed} listed exceptions`,
    );
  }
}
