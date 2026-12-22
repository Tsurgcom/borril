"""Runs the fleet comparison in `results.md` and prints it as a table.

Every row runs in its own cgroup the size of a small server, against a simulated model that
runs outside it. Harnesses that are not installed are skipped. `methodology.md` says how to
install them.

    python3 benchmark/run.py                                  # every row, one at a time
    python3 benchmark/run.py --rows borril-1 borril-100
    python3 benchmark/run.py --slots 26,27 24,25 --sim-cpus 0-15   # two rows at a time
"""

import argparse
import concurrent.futures
import json
import os
import queue
from pathlib import Path

from harnesses import ROOT, build, prepare
from measure import measure
from report import HEADER, table_row
from rows import ROWS


def main() -> None:
    last = (os.cpu_count() or 4) - 1
    parser = argparse.ArgumentParser(
        description="Compare agent fleets on a small server."
    )
    parser.add_argument("--rows", nargs="+", choices=list(ROWS), default=list(ROWS))
    parser.add_argument("--memory", default="3584M")
    parser.add_argument("--slots", nargs="+", default=[f"{last - 1},{last}"])
    parser.add_argument("--sim-cpus", default=f"0-{max(0, last - 2)}")
    parser.add_argument("--out", type=Path, default=ROOT / "target/bench-results.json")
    parser.add_argument("--no-build", action="store_true")
    args = parser.parse_args()
    if not args.no_build:
        build()
    prepare()
    free: queue.Queue[tuple[str, int]] = queue.Queue()
    for n, cpus in enumerate(args.slots):
        free.put((cpus, 8100 + n))
    results: dict[str, dict[str, object]] = {}

    def run(name: str) -> None:
        slot = free.get()
        try:
            results[name] = measure(name, *slot, args.sim_cpus, args.memory)
        finally:
            free.put(slot)
        print(table_row(name, results[name]), flush=True)

    print(HEADER, flush=True)
    with concurrent.futures.ThreadPoolExecutor(len(args.slots)) as pool:
        list(pool.map(run, args.rows))
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(results, indent=1) + "\n")
    print(f"\nFull measurements: {args.out}")


if __name__ == "__main__":
    main()
