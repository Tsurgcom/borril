import { execFileSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { parseArgs } from "node:util";

const PACKAGE = resolve(import.meta.dirname, "..");
const TSC = join(PACKAGE, "node_modules/typescript/bin/tsc");
const ELF_ARCH: Record<number, Architecture> = { 62: "x64", 183: "arm64" };
const MACHO_ARCH: Record<number, Architecture> = { 16777223: "x64", 16777228: "arm64" };
const BINARIES = ["borrild", "borril"] as const;

const USAGE = `Builds the npm packages of the SDK from release binaries.

Usage: node scripts/platform-packages.ts --binaries DIR [--binaries DIR ...] --out DIR

Each --binaries DIR holds the borrild and borril of one platform, which becomes the
package @borril/<platform>-<arch>. The borril package itself is compiled from src and
depends on exactly those platform packages, at the same version.

  --allow-unstripped  accept binaries with a symbol table, such as debug builds for tests`;

type Architecture = "x64" | "arm64";

/** A mistake in what the packages are built from. */
export class PackageError extends Error {
  override name = "PackageError";
}

/** The platform a native binary runs on. */
export interface Platform {
  /** The value of Node's `process.platform` there. */
  os: "linux" | "darwin";
  /** The value of Node's `process.arch` there. */
  cpu: Architecture;
  /** The oldest glibc or macOS version it runs on, as `[major, minor]`. */
  minimum: [number, number];
}

function elfPlatform(data: Buffer, allowUnstripped: boolean): Platform {
  if (data[4] !== 2 || data[5] !== 1) {
    throw new PackageError("only 64-bit little-endian ELF binaries are supported");
  }
  const machine = data.readUInt16LE(18);
  const cpu = ELF_ARCH[machine];
  if (cpu === undefined) {
    throw new PackageError(`unsupported ELF machine 0x${machine.toString(16)}`);
  }
  const programHeaders = Number(data.readBigUInt64LE(32));
  const sectionHeaders = Number(data.readBigUInt64LE(40));
  const programHeaderSize = data.readUInt16LE(54);
  const programHeaderCount = data.readUInt16LE(56);
  const sectionHeaderSize = data.readUInt16LE(58);
  const sectionHeaderCount = data.readUInt16LE(60);
  let interpreter = "";
  for (let i = 0; i < programHeaderCount; i++) {
    const base = programHeaders + i * programHeaderSize;
    if (data.readUInt32LE(base) !== 3) continue;
    const offset = Number(data.readBigUInt64LE(base + 8));
    const size = Number(data.readBigUInt64LE(base + 32));
    interpreter = data.toString("latin1", offset, offset + size).replace(/\0+$/, "");
  }
  for (let i = 0; i < sectionHeaderCount && !allowUnstripped; i++) {
    if (data.readUInt32LE(sectionHeaders + i * sectionHeaderSize + 4) === 2) {
      throw new PackageError("the binary has a symbol table; strip it first");
    }
  }
  if (interpreter.includes("ld-musl")) {
    throw new PackageError(
      "the binary is linked against musl; the npm packages carry glibc builds",
    );
  }
  if (!interpreter.includes("ld-linux")) {
    throw new PackageError(
      `unknown ELF interpreter ${JSON.stringify(interpreter)}; expected glibc`,
    );
  }
  const minors = [...data.toString("latin1").matchAll(/GLIBC_2\.(\d+)/g)].map((m) => Number(m[1]));
  const newest = minors.reduce((a, b) => Math.max(a, b), 0);
  return { os: "linux", cpu, minimum: [2, newest === 0 ? 17 : newest] };
}

function machoPlatform(data: Buffer): Platform {
  const cpuType = data.readUInt32LE(4);
  const cpu = MACHO_ARCH[cpuType];
  if (cpu === undefined) {
    throw new PackageError(`unsupported Mach-O CPU type 0x${cpuType.toString(16)}`);
  }
  let offset = 32;
  let minimum: [number, number] | undefined;
  for (let i = 0; i < data.readUInt32LE(16); i++) {
    const command = data.readUInt32LE(offset);
    const field = command === 0x32 ? 12 : command === 0x24 ? 8 : 0;
    if (field > 0) {
      const version = data.readUInt32LE(offset + field);
      minimum = [version >>> 16, (version >>> 8) & 0xff];
    }
    offset += data.readUInt32LE(offset + 4);
  }
  if (minimum === undefined) {
    throw new PackageError("the Mach-O binary names no minimum macOS version");
  }
  return { os: "darwin", cpu, minimum };
}

/**
 * Reads from a native binary which platform it runs on.
 *
 * @param data - The contents of the binary.
 * @param allowUnstripped - Accept an ELF binary that still has its symbol table.
 * @returns The platform, with the oldest glibc or macOS version the binary needs.
 * @throws {PackageError} If no package can carry the binary.
 */
export function binaryPlatform(data: Buffer, allowUnstripped = false): Platform {
  const magic = data.toString("hex", 0, 4);
  if (magic === "7f454c46") return elfPlatform(data, allowUnstripped);
  if (magic === "cffaedfe") return machoPlatform(data);
  throw new PackageError("not a 64-bit ELF or Mach-O executable");
}

function directoryPlatform(directory: string, allowUnstripped: boolean): Platform {
  const [daemon, cli] = BINARIES.map((name) => {
    const path = join(directory, name);
    if (!existsSync(path)) throw new PackageError(`${path} does not exist`);
    try {
      return binaryPlatform(readFileSync(path), allowUnstripped);
    } catch (error) {
      if (error instanceof PackageError) throw new PackageError(`${path}: ${error.message}`);
      throw error;
    }
  }) as [Platform, Platform];
  if (daemon.os !== cli.os || daemon.cpu !== cli.cpu) {
    throw new PackageError(`borril and borrild in ${directory} are built for different platforms`);
  }
  const [older, newer] = [daemon, cli].sort(
    (a, b) => a.minimum[0] - b.minimum[0] || a.minimum[1] - b.minimum[1],
  ) as [Platform, Platform];
  return { ...older, minimum: newer.minimum };
}

/**
 * Names the npm package that carries a platform's binaries.
 *
 * @param platform - The platform.
 * @returns A name such as `@borril/linux-x64`.
 */
export function packageName(platform: Platform): string {
  return `@borril/${platform.os}-${platform.cpu}`;
}

function manifest(): Record<string, unknown> & { version: string } {
  return JSON.parse(readFileSync(join(PACKAGE, "package.json"), "utf8"));
}

function writeJson(path: string, value: unknown): void {
  writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
}

function writePlatformPackage(directory: string, binaries: string, platform: Platform): void {
  const name = packageName(platform);
  const { version, license, homepage, bugs, repository } = manifest();
  const system = platform.os === "linux" ? "Linux" : "macOS";
  const needs = `${platform.os === "linux" ? "glibc" : "macOS"} ${platform.minimum.join(".")}`;
  mkdirSync(join(directory, "bin"), { recursive: true });
  for (const binary of BINARIES) {
    copyFileSync(join(binaries, binary), join(directory, "bin", binary));
    chmodSync(join(directory, "bin", binary), 0o755);
  }
  copyFileSync(join(PACKAGE, "LICENSE"), join(directory, "LICENSE"));
  writeFileSync(
    join(directory, "README.md"),
    `# ${name}\n\nThe \`borrild\` and \`borril\` binaries for ${system} on ${platform.cpu}, ` +
      `for ${needs} or later. The \`borril\` package installs this one where it fits; ` +
      "install that instead.\n",
  );
  writeJson(join(directory, "package.json"), {
    name,
    version,
    description: `The borrild and borril binaries for ${system} ${platform.cpu} (${needs} or later)`,
    homepage,
    bugs,
    repository,
    license,
    os: [platform.os],
    cpu: [platform.cpu],
    ...(platform.os === "linux" ? { libc: ["glibc"] } : {}),
    preferUnplugged: true,
    files: ["bin"],
  });
}

/**
 * Compiles the SDK and lays out the `borril` package as it is published.
 *
 * @param directory - The directory to fill; it is created if needed.
 * @param platforms - Names of the platform packages it depends on.
 */
export function writeMainPackage(directory: string, platforms: readonly string[]): void {
  const { devDependencies: _, scripts: __, files, ...published } = manifest();
  mkdirSync(join(directory, "bin"), { recursive: true });
  for (const file of ["LICENSE", "README.md", "src", "tsconfig.json", "tsconfig.build.json"]) {
    cpSync(join(PACKAGE, file), join(directory, file), { recursive: true });
  }
  copyFileSync(join(import.meta.dirname, "borril.js"), join(directory, "bin/borril.js"));
  chmodSync(join(directory, "bin/borril.js"), 0o755);
  writeJson(join(directory, "package.json"), {
    ...published,
    bin: { borril: "bin/borril.js" },
    files: [...(files as string[]), "bin"],
    optionalDependencies: Object.fromEntries(
      platforms.map((name) => [name, published.version] as const),
    ),
  });
  symlinkSync(join(PACKAGE, "node_modules"), join(directory, "node_modules"));
  try {
    execFileSync(process.execPath, [TSC, "-p", "tsconfig.build.json"], {
      cwd: directory,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch (error) {
    const output = (error as { stdout?: string }).stdout ?? "";
    throw new PackageError(`the SDK does not compile\n${output}`.trimEnd());
  } finally {
    for (const file of ["node_modules", "tsconfig.json", "tsconfig.build.json"]) {
      rmSync(join(directory, file));
    }
  }
}

function pack(directory: string, out: string): string {
  const { name, version } = JSON.parse(readFileSync(join(directory, "package.json"), "utf8")) as {
    name: string;
    version: string;
  };
  execFileSync("npm", ["pack", "--ignore-scripts", "--silent", "--pack-destination", out], {
    cwd: directory,
    stdio: ["ignore", "ignore", "inherit"],
  });
  const tarball = join(out, `${name.replace("@", "").replace("/", "-")}-${version}.tgz`);
  if (!existsSync(tarball)) throw new PackageError(`npm pack did not write ${tarball}`);
  return tarball;
}

/**
 * Builds the npm tarball of each platform and of the `borril` package that depends on them.
 *
 * Nothing is left in `out` when one of them fails.
 *
 * @param options.binaries - Directories that each hold one platform's `borrild` and `borril`.
 * @param options.out - The directory for the tarballs; it is created if needed.
 * @param options.allowUnstripped - Accept binaries that still have a symbol table.
 * @returns The paths of the tarballs, `borril` last.
 * @throws {PackageError} If a binary does not fit a package, or the SDK does not compile.
 */
export function buildPackages(options: {
  binaries: readonly string[];
  out: string;
  allowUnstripped?: boolean;
}): string[] {
  const platforms = new Map<string, { directory: string; platform: Platform }>();
  for (const directory of options.binaries) {
    const platform = directoryPlatform(directory, options.allowUnstripped ?? false);
    const name = packageName(platform);
    const other = platforms.get(name);
    if (other !== undefined) {
      throw new PackageError(`${other.directory} and ${directory} both hold ${name}`);
    }
    platforms.set(name, { directory, platform });
  }
  if (platforms.size === 0) throw new PackageError("no --binaries directory was given");
  const out = resolve(options.out);
  mkdirSync(out, { recursive: true });
  const work = mkdtempSync(join(tmpdir(), "borril-npm-"));
  const packed = join(work, "packed");
  mkdirSync(packed);
  try {
    const tarballs: string[] = [];
    for (const [name, { directory, platform }] of platforms) {
      const stage = join(work, name);
      writePlatformPackage(stage, directory, platform);
      tarballs.push(pack(stage, packed));
    }
    const main = join(work, "borril");
    writeMainPackage(main, [...platforms.keys()].sort());
    tarballs.push(pack(main, packed));
    return tarballs.map((tarball) => {
      const target = join(out, tarball.slice(packed.length + 1));
      copyFileSync(tarball, `${target}.part`);
      renameSync(`${target}.part`, target);
      return target;
    });
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

function main(): void {
  const { values } = parseArgs({
    options: {
      binaries: { type: "string", multiple: true, default: [] },
      out: { type: "string" },
      "allow-unstripped": { type: "boolean", default: false },
      help: { type: "boolean", default: false },
    },
  });
  if (values.help) {
    console.log(USAGE);
    return;
  }
  try {
    if (values.out === undefined) throw new PackageError("--out DIR is required");
    const tarballs = buildPackages({
      binaries: values.binaries,
      out: values.out,
      allowUnstripped: values["allow-unstripped"],
    });
    for (const tarball of tarballs) console.log(tarball);
  } catch (error) {
    if (!(error instanceof PackageError)) throw error;
    console.error(`platform-packages: ${error.message}`);
    process.exitCode = 1;
  }
}

if (
  process.argv[1] !== undefined &&
  import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href
) {
  main();
}
