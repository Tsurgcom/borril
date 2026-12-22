import { cpSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { writeMainPackage } from "./platform-packages.ts";

const PACKAGE = resolve(import.meta.dirname, "..");

/** The examples beside an installed copy of the SDK, as an application would have them. */
export interface StagedExamples {
  /** The directory that holds the examples. */
  readonly examples: string;
  /** The SDK the examples import. */
  readonly sdk: typeof import("borril");
  /** Imports an example or one of its modules, such as `gateway/core.ts`. */
  load(path: string): Promise<unknown>;
  /** Deletes the copy. */
  remove(): void;
}

/**
 * Compiles the SDK from `src` and installs it next to a copy of the examples.
 *
 * Their `import ... from "borril"` then resolves to a build of the current
 * source, never to an old `dist`.
 *
 * @returns The staged copy; call `remove()` when you are done with it.
 */
export async function stageExamples(): Promise<StagedExamples> {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "borril-examples-")));
  const examples = join(root, "examples");
  const installed = join(root, "node_modules/borril");
  try {
    writeMainPackage(installed, []);
    cpSync(join(PACKAGE, "examples"), examples, { recursive: true });
    return {
      examples,
      sdk: await import(pathToFileURL(join(installed, "dist/index.js")).href),
      load: (path) => import(pathToFileURL(join(examples, path)).href),
      remove: () => rmSync(root, { recursive: true, force: true }),
    };
  } catch (error) {
    rmSync(root, { recursive: true, force: true });
    throw error;
  }
}
