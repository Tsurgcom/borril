"""Picks the CPU cores of a run, so that every row uses the same number of the same kind."""

import os
import sys
from pathlib import Path

FLEET_CORES = 4
CLASSES = ("cpu_atom", "cpu_core")


def parse(cpus: str) -> list[int]:
    chosen: list[int] = []
    for part in cpus.split(","):
        first, _, last = part.partition("-")
        chosen += range(int(first), int(last or first) + 1)
    return chosen


def spell(cpus: list[int]) -> str:
    return ",".join(str(cpu) for cpu in cpus)


def core_classes() -> dict[str, list[int]]:
    """The processor's kinds of core. Processors with one kind have one class."""
    found = {}
    for name in CLASSES:
        listed = Path(f"/sys/devices/{name}/cpus")
        if listed.exists():
            found[name] = parse(listed.read_text().strip())
    return found or {"cpu": list(range(os.cpu_count() or 1))}


def default_cores() -> tuple[str, str]:
    """The last four cores of one class for the fleet, another class for the model."""
    classes = list(core_classes().values())
    fleet = classes[0][-FLEET_CORES:]
    rest = [cpu for cpu in classes[-1] if cpu not in fleet]
    return spell(fleet), spell(rest or fleet)


def check_cores(cpus: str, sim_cpus: str) -> None:
    fleet = set(parse(cpus))
    if not any(fleet <= set(cores) for cores in core_classes().values()):
        sys.exit(f"--cpus {cpus} mixes kinds of core, so rows would not be comparable")
    if fleet & set(parse(sim_cpus)):
        print("The simulated model shares cores with the fleet.", file=sys.stderr)
