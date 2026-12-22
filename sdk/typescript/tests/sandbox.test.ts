import assert from "node:assert/strict";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { Sandbox } from "../src/sandbox.ts";
import { BorrilValueError } from "../src/wire.ts";

test("settings become daemon flags", () => {
  assert.deepEqual(new Sandbox().toArgs(), []);
  const args = new Sandbox({
    network: true,
    cpuSecs: 30,
    memoryMib: 512,
    maxProcs: 64,
    maxFileMib: 10,
    maxOpenFiles: 256,
    quotaMib: 0,
    expireDays: 3,
    cgroup: "/sys/fs/cgroup/borril",
    root: pathToFileURL("/srv/ws"),
    bwrap: "/usr/bin/bwrap",
  }).toArgs();
  assert.deepEqual(args, [
    "--sandbox-network",
    ...["--sandbox-cpu-secs", "30"],
    ...["--sandbox-memory-mib", "512"],
    ...["--sandbox-max-procs", "64"],
    ...["--sandbox-max-file-mib", "10"],
    ...["--sandbox-max-open-files", "256"],
    ...["--sandbox-quota-mib", "0"],
    ...["--sandbox-expire-days", "3"],
    ...["--sandbox-cgroup", "/sys/fs/cgroup/borril"],
    ...["--sandbox-root", "/srv/ws"],
    ...["--sandbox-bwrap", "/usr/bin/bwrap"],
  ]);
});

test("limits out of range are refused", () => {
  assert.throws(() => new Sandbox({ cpuSecs: -1 }), {
    name: "BorrilValueError",
    message: "cpuSecs must not be negative (0 means no limit)",
  });
  assert.throws(() => new Sandbox({ maxProcs: 2 ** 32 }), /maxProcs must be at most 4294967295/);
  assert.throws(() => new Sandbox({ cpuSecs: 2 ** 64 }), BorrilValueError);
  assert.throws(() => new Sandbox({ memoryMib: 1.5 }), TypeError);
  assert.throws(() => new Sandbox({ quotaMib: true as unknown as number }), TypeError);
  assert.throws(() => new Sandbox({ network: "yes" as unknown as boolean }), TypeError);
  assert.throws(() => new Sandbox({ root: "" }), /root must not be empty/);
  assert.throws(() => new Sandbox({ root: 3 as unknown as string }), /root must be a path/);
});

test("read-only paths are absolute and outside what the sandbox mounts", () => {
  for (const bad of [
    "",
    "relative/dir",
    "/",
    "//",
    "/tmp",
    "/tmp/",
    "//tmp/.",
    "/tmp/../etc",
    "/proc/1",
    "/dev",
    "/workspace/x",
  ]) {
    assert.throws(() => new Sandbox({ readOnlyPaths: [bad] }), BorrilValueError, bad);
  }
  assert.throws(() => new Sandbox({ readOnlyPaths: ["/tmp/../etc"] }), {
    message: "read-only path '/tmp/../etc' must not contain '..'",
  });
  for (const bad of ["/opt", new URL("file:///opt")]) {
    const readOnlyPaths = bad as unknown as string[];
    assert.throws(() => new Sandbox({ readOnlyPaths }), /readOnlyPaths must be a list of paths/);
  }
  const sandbox = new Sandbox({
    readOnlyPaths: ["/opt//a/", pathToFileURL("/tmp/b c"), "/devices", "/process"],
  });
  assert.deepEqual(sandbox.readOnlyPaths, ["/opt/a", "/tmp/b c", "/devices", "/process"]);
  assert.deepEqual(sandbox.toArgs().slice(0, 2), ["--sandbox-read-only", "/opt/a"]);
});
