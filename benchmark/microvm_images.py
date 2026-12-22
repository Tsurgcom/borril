"""Builds one microVM image per harness from the programs installed here, and loads them.

    python3 benchmark/microvm_images.py             # every harness
    python3 benchmark/microvm_images.py pi eve

The images hold the same binaries and packages that the other rows run on the host.
"""

import os
import subprocess
import sys

from harnesses import CODEX, EVE_APP, FX, HARNESS, MICROVM, MODULES, MSB_HOME, ROOT

CONTEXTS = {
    "bin": "/usr/bin",
    "codex": os.path.dirname(CODEX),
    "fx": str(FX.parent),
    "pi": "/usr/lib/pi-coding-agent",
    "opencode": "/usr/lib/opencode",
    "pi-durable": str(MODULES),
    "eve": str(EVE_APP),
}


def main() -> None:
    scratch = ROOT / "target/tmp"
    scratch.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "HOME": str(MSB_HOME), "MSB_HOME": str(MSB_HOME)}
    for harness in sys.argv[1:] or MICROVM:
        tag, archive = f"borril-bench/{harness}:bench", scratch / f"{harness}.tar"
        command = ["docker", "build", "-q", "-t", tag, "--target", harness]
        for name, folder in CONTEXTS.items():
            command += ["--build-context", f"host-{name}={folder}"]
        file = str(HARNESS / "microvm.Dockerfile")
        subprocess.run([*command, "-f", file, str(HARNESS)], check=True)
        try:
            subprocess.run(["docker", "save", "-o", str(archive), tag], check=True)
            load = [str(MSB_HOME / "bin/msb"), "load", "-i", str(archive)]
            subprocess.run(load, env=env, check=True)
        finally:
            archive.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
