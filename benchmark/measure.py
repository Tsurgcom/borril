"""Runs one row in its own cgroup, against its own simulated model."""

import json
import subprocess
from pathlib import Path

from harnesses import HARNESS, NEEDS, ROOT, fleet_command
from report import derive
from rows import ROWS


def measure(
    name: str, cpus: str, port: int, sim_cpus: str, memory: str, record: Path
) -> dict[str, object]:
    harness, agents, options = ROWS[name]
    if not NEEDS[harness].exists():
        return {"stopped": f"skipped: {NEEDS[harness]} is missing"}
    command = ["python3", str(HARNESS / "fleet.py"), "--memory", memory, "--cpus", cpus]
    command += ["--sim-cpus", sim_cpus, "--port", str(port), "--timeout", "420"]
    command += ["--record", str(record)]
    if harness.endswith("-microvm"):
        command += ["--host", "0.0.0.0"]
    if harness == "borril-chat":
        command += ["--sim-args=--steps 0"]
    command += ["--", *fleet_command(harness, agents, options, port)]
    done = subprocess.run(
        command, cwd=ROOT, capture_output=True, text=True, check=False
    )
    if done.returncode or not done.stdout.strip():
        return {"stopped": f"benchmark error: {done.stderr.strip()[-300:]}"}
    result: dict[str, object] = json.loads(done.stdout.strip().splitlines()[-1])
    result["derived"] = derive(result, agents, record)
    return result
