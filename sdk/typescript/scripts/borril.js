#!/usr/bin/env node
// @ts-check
import { createRequire } from "node:module";

const INSTALL = "https://borril.com/install.sh";

/**
 * Finds the native `borril` binary of this platform's package.
 *
 * @returns {string | null} Its path, or `null` when no such package is installed.
 */
function nativeBinary() {
  try {
    return createRequire(import.meta.url).resolve(
      `@borril/${process.platform}-${process.arch}/bin/borril`,
    );
  } catch {
    return null;
  }
}

const args = process.argv.slice(2);
const binary = nativeBinary();
const separate = args.some((arg) => /^(?:--prefix(?:=.*)?|--help|-h)$/.test(arg));

if (binary === null) {
  console.error(
    `borril: no @borril/${process.platform}-${process.arch} package is installed. Reinstall ` +
      `borril with optional dependencies, or install the command with \`curl -fsSL ${INSTALL} | sh\``,
  );
  process.exitCode = 1;
} else if (args[0] === "upgrade" && !separate) {
  console.error(
    "borril: this borril came with the borril npm package; upgrade the package with " +
      "`npm install borril@latest`, or pass --prefix DIR to upgrade a separate install",
  );
  process.exitCode = 1;
} else if (process.execve === undefined) {
  console.error("borril: this command needs Node.js 22.18 or later");
  process.exitCode = 1;
} else {
  process.execve(binary, [binary, ...args], process.env);
}
