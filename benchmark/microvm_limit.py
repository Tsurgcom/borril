"""Finds how many agents fit on the server when each has its own microVM.

    python3 benchmark/microvm_limit.py               # every harness
    python3 benchmark/microvm_limit.py pi=18 eve=9   # start near a known answer

A number fits when every VM starts, no turn fails, nothing runs out of memory and the median
turn is at most twice as long as an unloaded one. The search goes one agent at a time from the
start value until one number fits and the next does not.
"""

import json
import subprocess
import sys

from harnesses import MICROVM, ROOT

START = {"codex": 12, "opencode": 7, "pi": 18, "pi-durable": 17, "fx": 34, "eve": 12}
SLOWEST_TURN_MS = 29_000


def fits(harness: str, agents: int) -> bool:
    name = f"{harness}-microvm-{agents}"
    command = [sys.executable, str(ROOT / "benchmark/run.py"), "--no-build"]
    done = subprocess.run(
        [*command, "--rows", name], check=True, capture_output=True, text=True
    )
    print(done.stdout.splitlines()[2], flush=True)
    folder = done.stdout.strip().splitlines()[-1].removeprefix("Recorded in ")
    with open(f"{folder}/summary.json") as summary:
        result = json.load(summary)[name]
    derived = result.get("derived") or {}
    if result.get("stopped") or result.get("failures") or not derived.get("turns"):
        return False
    return derived["turn_ms"]["median"] <= SLOWEST_TURN_MS


def limit(harness: str, agents: int) -> int:
    if fits(harness, agents):
        while fits(harness, agents + 1):
            agents += 1
        return agents
    while agents > 1:
        agents -= 1
        if fits(harness, agents):
            return agents
    return 0


def main() -> None:
    given = dict(argument.split("=") for argument in sys.argv[1:])
    starts = {name: int(agents) for name, agents in given.items()} or START
    for harness in MICROVM:
        if harness in starts:
            print(f"{harness}: {limit(harness, starts[harness])}", flush=True)


if __name__ == "__main__":
    main()
