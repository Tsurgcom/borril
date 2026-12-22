"""Records the machine, the source and the versions a run was measured with."""

import hashlib
import os
import platform
import subprocess
from pathlib import Path

from harnesses import CODEX, EVE_APP, FX, HOST, MODULES, MSB_HOME, ROOT


def output(*command: str) -> str | None:
    try:
        done = subprocess.run(
            command, cwd=ROOT, capture_output=True, text=True, timeout=20, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    return done.stdout.strip() or done.stderr.strip() or None


def sha256(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None


def package_version(name: str, root: Path = MODULES) -> str | None:
    manifest = root / "node_modules" / name / "package.json"
    return output("node", "-p", f"require({str(manifest)!r}).version")


def environment() -> dict[str, object]:
    cpu = [
        line.split(":", 1)[1].strip()
        for line in Path("/proc/cpuinfo").read_text().splitlines()
        if line.startswith("model name")
    ]
    return {
        "cpu": cpu[0] if cpu else None,
        "cpu_threads": os.cpu_count(),
        "memory_bytes": os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"),
        "kernel": platform.release(),
        "commit": output("git", "rev-parse", "HEAD"),
        "uncommitted": (output("git", "status", "--short") or "").splitlines(),
        "sha256": {
            "fleet_host": sha256(HOST),
            "sim_model": sha256(HOST.with_name("sim_model")),
        },
        "versions": {
            "rustc": output("rustc", "--version"),
            "node": output("node", "--version"),
            "bubblewrap": output("bwrap", "--version"),
            "codex": output(CODEX, "--version"),
            "opencode": output("/usr/bin/opencode", "--version"),
            "pi": package_version("@earendil-works/pi-coding-agent"),
            "pi-durable": package_version("@earendil-works/pi-durable"),
            "fx": output(str(FX), "--version"),
            "eve": package_version("eve", EVE_APP),
            "microsandbox": output(str(MSB_HOME / "bin/msb"), "--version"),
        },
    }
