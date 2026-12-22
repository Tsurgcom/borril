import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { binaryPlatform, buildPackages, packageName } from "../scripts/platform-packages.ts";

const SDK = resolve(import.meta.dirname, "..");
const BUILT = resolve(SDK, "../../target/debug");
const GIVEN = process.env.BORRIL_TEST_NPM_PACKAGES;
const HOST = `${process.platform}-${process.arch}`;
const { version } = JSON.parse(readFileSync(join(SDK, "package.json"), "utf8")) as {
  version: string;
};

let work: string;

before(() => {
  work = mkdtempSync(join(tmpdir(), "borril-npm-test-"));
});

after(() => rmSync(work, { recursive: true, force: true }));

function elf(
  options: { machine?: number; interpreter?: string; glibc?: number[]; symbols?: boolean } = {},
): Buffer {
  const { machine = 62, glibc = [17, 34], symbols = false } = options;
  const interpreter = Buffer.from(`${options.interpreter ?? "/lib64/ld-linux-x86-64.so.2"}\0`);
  const header = Buffer.alloc(64);
  header.write("7f454c46020101", "hex");
  header.writeUInt16LE(machine, 18);
  header.writeBigUInt64LE(64n, 32);
  header.writeBigUInt64LE(120n, 40);
  header.writeUInt16LE(56, 54);
  header.writeUInt16LE(1, 56);
  header.writeUInt16LE(64, 58);
  header.writeUInt16LE(1, 60);
  const program = Buffer.alloc(56);
  program.writeUInt32LE(3, 0);
  program.writeBigUInt64LE(184n, 8);
  program.writeBigUInt64LE(BigInt(interpreter.length), 32);
  const section = Buffer.alloc(64);
  section.writeUInt32LE(symbols ? 2 : 3, 4);
  const versions = Buffer.from(glibc.map((minor) => `GLIBC_2.${minor}\0`).join(""));
  return Buffer.concat([header, program, section, interpreter, versions]);
}

function macho(options: { cpu?: number; minimum?: [number, number] | null } = {}): Buffer {
  const { cpu = 0x0100000c, minimum = [11, 0] } = options;
  const header = Buffer.alloc(32);
  header.write("cffaedfe", "hex");
  header.writeUInt32LE(cpu, 4);
  header.writeUInt32LE(2, 16);
  const other = Buffer.alloc(16);
  other.writeUInt32LE(0x1b, 0);
  other.writeUInt32LE(16, 4);
  const build = Buffer.alloc(24);
  build.writeUInt32LE(minimum === null ? 0x1d : 0x32, 0);
  build.writeUInt32LE(24, 4);
  if (minimum !== null) build.writeUInt32LE((minimum[0] << 16) | (minimum[1] << 8), 12);
  return Buffer.concat([header, other, build]);
}

function binaries(name: string, borrild: Buffer, borril: Buffer = borrild): string {
  const directory = join(work, name);
  mkdirSync(directory, { recursive: true });
  writeFileSync(join(directory, "borrild"), borrild);
  writeFileSync(join(directory, "borril"), borril);
  return directory;
}

function unpack(tarball: string): {
  manifest: Record<string, unknown>;
  modes: Map<string, string>;
} {
  const read = (...args: string[]) => execFileSync("tar", args, { encoding: "utf8" });
  const modes = new Map(
    read("-tvzf", tarball)
      .trim()
      .split("\n")
      .map((line) => [line.split(/\s+/).at(-1) ?? "", line.slice(0, 10)] as const),
  );
  return { manifest: JSON.parse(read("-xOzf", tarball, "package/package.json")), modes };
}

describe("reading a binary's platform", () => {
  test("ELF binaries name their architecture and the newest glibc they need", () => {
    assert.deepEqual(binaryPlatform(elf({ glibc: [17, 39, 4] })), {
      os: "linux",
      cpu: "x64",
      minimum: [2, 39],
    });
    const arm = elf({ machine: 183, interpreter: "/lib/ld-linux-aarch64.so.1", glibc: [] });
    assert.deepEqual(binaryPlatform(arm), { os: "linux", cpu: "arm64", minimum: [2, 17] });
  });

  test("Mach-O binaries name their architecture and minimum macOS version", () => {
    const arm = binaryPlatform(macho({ minimum: [14, 2] }));
    assert.deepEqual(arm, { os: "darwin", cpu: "arm64", minimum: [14, 2] });
    assert.equal(packageName(arm), "@borril/darwin-arm64");
    assert.equal(binaryPlatform(macho({ cpu: 0x01000007 })).cpu, "x64");
  });

  test("binaries no package can carry are refused", () => {
    const big = elf();
    big[5] = 2;
    const refused: [Buffer, RegExp][] = [
      [Buffer.from("#!/bin/sh\n"), /not a 64-bit ELF or Mach-O executable/],
      [Buffer.alloc(0), /not a 64-bit ELF or Mach-O executable/],
      [big, /only 64-bit little-endian ELF/],
      [elf({ machine: 243 }), /unsupported ELF machine 0xf3/],
      [elf({ interpreter: "/lib/ld-musl-x86_64.so.1" }), /linked against musl/],
      [elf({ interpreter: "/lib/other.so" }), /unknown ELF interpreter "\/lib\/other\.so"/],
      [elf({ symbols: true }), /has a symbol table; strip it first/],
      [macho({ cpu: 7 }), /unsupported Mach-O CPU type 0x7/],
      [macho({ minimum: null }), /names no minimum macOS version/],
    ];
    for (const [data, message] of refused) assert.throws(() => binaryPlatform(data), message);
    assert.equal(binaryPlatform(elf({ symbols: true }), true).cpu, "x64");
  });
});

describe("building the packages", () => {
  test("one package per platform, and a main package that pins them", () => {
    const out = join(work, "out");
    const tarballs = buildPackages({
      binaries: [
        binaries("linux-x64", elf({ glibc: [36] }), elf({ glibc: [38] })),
        binaries("darwin-arm64", macho()),
      ],
      out,
    });
    assert.deepEqual(
      tarballs.map((path) => basename(path)),
      [
        `borril-linux-x64-${version}.tgz`,
        `borril-darwin-arm64-${version}.tgz`,
        `borril-${version}.tgz`,
      ],
    );
    assert.deepEqual(readdirSync(out).sort(), tarballs.map((path) => basename(path)).sort());

    const [linux, darwin, main] = tarballs.map(unpack);
    assert.ok(linux && darwin && main);
    assert.equal(linux.manifest.name, "@borril/linux-x64");
    assert.equal(linux.manifest.version, version);
    assert.equal(linux.manifest.license, "MIT");
    for (const { manifest } of [linux, darwin, main]) {
      const { url } = manifest.repository as { url: string };
      assert.equal(url, "git+https://github.com/Tsurgcom/borril.git", String(manifest.name));
    }
    assert.deepEqual(
      [linux.manifest.os, linux.manifest.cpu, linux.manifest.libc],
      [["linux"], ["x64"], ["glibc"]],
    );
    assert.match(String(linux.manifest.description), /glibc 2\.38 or later/);
    assert.deepEqual([...linux.modes.keys()].sort(), [
      "package/LICENSE",
      "package/README.md",
      "package/bin/borril",
      "package/bin/borrild",
      "package/package.json",
    ]);
    assert.equal(linux.modes.get("package/bin/borrild"), "-rwxr-xr-x");
    assert.equal(linux.modes.get("package/bin/borril"), "-rwxr-xr-x");
    assert.deepEqual([darwin.manifest.os, darwin.manifest.cpu], [["darwin"], ["arm64"]]);
    assert.equal("libc" in darwin.manifest, false);

    assert.equal(main.manifest.name, "borril");
    assert.deepEqual(main.manifest.optionalDependencies, {
      "@borril/darwin-arm64": version,
      "@borril/linux-x64": version,
    });
    assert.deepEqual(main.manifest.bin, { borril: "bin/borril.js" });
    assert.equal(main.modes.get("package/bin/borril.js"), "-rwxr-xr-x");
    for (const field of ["dependencies", "devDependencies", "scripts"]) {
      assert.equal(field in main.manifest, false, field);
    }
    for (const file of ["dist/index.js", "dist/index.d.ts", "dist/clihost.js", "src/index.ts"]) {
      assert.ok(main.modes.has(`package/${file}`), file);
    }
    assert.ok(![...main.modes.keys()].some((path) => /node_modules|tsconfig|test/.test(path)));
  });

  test("a mistake in the binaries leaves no tarball behind", () => {
    const out = join(work, "failed");
    const good = binaries("good", elf());
    const wrong: [string[], RegExp][] = [
      [[], /no --binaries directory was given/],
      [[good, binaries("again", elf())], /both hold @borril\/linux-x64/],
      [[good, binaries("mixed", elf(), macho())], /are built for different platforms/],
      [[good, binaries("debug", elf(), elf({ symbols: true }))], /debug\/borril: .*strip it/],
      [[join(work, "absent")], /absent\/borrild does not exist/],
    ];
    for (const [directories, message] of wrong) {
      assert.throws(() => buildPackages({ binaries: directories, out }), message);
    }
    assert.equal(existsSync(out), false);
  });
});

const canStrip = spawnSync("strip", ["--version"]).status === 0;
const hasBinaries = ["borrild", "borril"].every((name) => existsSync(join(BUILT, name)));

/**
 * Installs the packages into an empty project with no `borrild` on `PATH`.
 *
 * Set BORRIL_TEST_NPM_PACKAGES to a directory of tarballs to test ones built
 * elsewhere, such as a release's.
 */
describe("installing the packages", {
  skip:
    GIVEN !== undefined || (canStrip && hasBinaries)
      ? false
      : "build borrild and borril first, and install strip",
}, () => {
  const AGENT = `
      import { Agent, ProviderSpec } from "borril";
      const agent = new Agent({
        name: "packed",
        model: "scripted/model",
        provider: ProviderSpec.scripted("scripted", ["hello from the package"]),
      });
      console.log(await agent.ask("hi"));
      await agent.close();
    `;
  let project: string;

  before(() => {
    let packages = GIVEN;
    if (packages === undefined) {
      const stripped = join(work, "stripped");
      mkdirSync(stripped);
      for (const name of ["borrild", "borril"]) {
        copyFileSync(join(BUILT, name), join(stripped, name));
        execFileSync("strip", [join(stripped, name)]);
      }
      packages = join(work, "packages");
      buildPackages({ binaries: [stripped], out: packages });
    }
    project = join(work, "project");
    mkdirSync(project);
    writeFileSync(
      join(project, "package.json"),
      JSON.stringify({ name: "app", private: true, type: "module" }),
    );
    writeFileSync(join(project, "agent.js"), AGENT);
    const tarballs = [`borril-${version}.tgz`, `borril-${HOST}-${version}.tgz`].map((name) =>
      join(resolve(packages), name),
    );
    execFileSync(
      "npm",
      ["install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund", ...tarballs],
      { cwd: project, stdio: "pipe" },
    );
  });

  function run(command: string, args: string[], env: Record<string, string> = {}) {
    return spawnSync(command, args, {
      cwd: project,
      env: { HOME: work, PATH: "/usr/bin:/bin", ...env },
      encoding: "utf8",
      timeout: 120_000,
    });
  }

  function fakeDaemon(name: string): string {
    const directory = join(work, name);
    mkdirSync(directory);
    const path = join(directory, "borrild");
    writeFileSync(path, `#!/bin/sh\ntouch ${directory}/ran\nexit 3\n`);
    chmodSync(path, 0o755);
    return directory;
  }

  test("an agent turn runs with only the packages installed", () => {
    const done = run(process.execPath, ["agent.js"]);
    assert.equal(done.status, 0, done.stderr);
    assert.match(done.stdout, /hello from the package/);
  });

  test("the bundled daemon wins over another borrild on PATH", () => {
    const shadow = fakeDaemon("shadow");
    const done = run(process.execPath, ["agent.js"], { PATH: `${shadow}:/usr/bin:/bin` });
    assert.equal(done.status, 0, done.stderr);
    assert.equal(existsSync(join(shadow, "ran")), false);
  });

  test("BORRILD_BIN set by the user wins over the bundled daemon", () => {
    const own = fakeDaemon("own");
    const done = run(process.execPath, ["agent.js"], { BORRILD_BIN: join(own, "borrild") });
    assert.notEqual(done.status, 0);
    assert.equal(existsSync(join(own, "ran")), true);
  });

  test("the borril command runs the native binary", () => {
    const cli = join(project, "node_modules/.bin/borril");
    const path = `${resolve(process.execPath, "..")}:/usr/bin:/bin`;
    const shown = run(cli, ["--version"], { PATH: path });
    assert.equal(shown.status, 0, shown.stderr);
    assert.match(shown.stdout, new RegExp(`^borril ${version.replaceAll(".", "\\.")}\\b`));
    const wrong = run(cli, ["no-such-command"], { PATH: path });
    assert.equal(wrong.status, 2, wrong.stderr);
    const upgrade = run(cli, ["upgrade"], { PATH: path });
    assert.equal(upgrade.status, 1);
    assert.match(upgrade.stderr, /upgrade the package with `npm install borril@latest`/);
  });
});
