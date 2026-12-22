"""Runs the benchmarks in `results.md`, prints them as tables and records everything.

Every row runs in its own cgroup the size of a small server, against a simulated model that
runs outside it. Harnesses that are not installed are skipped. `methodology.md` says how to
install them, and what the files in `benchmark/.results/` hold.

    python3 benchmark/run.py                                  # every row, one at a time
    python3 benchmark/run.py --suite context                  # 100k, 250k and 500k tokens
    python3 benchmark/run.py --rows borril-1 borril-100
    python3 benchmark/run.py --slots 26,27 24,25 --sim-cpus 0-15   # two rows at a time
"""

import argparse
import concurrent.futures
import json
import os
import queue
import socket
import time

from environment import environment
from harnesses import ROOT, build, prepare
from measure import measure
from report import HEADERS, table_row
from rows import ROWS, SUITES


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def main() -> None:
    last = (os.cpu_count() or 4) - 1
    parser = argparse.ArgumentParser(description="Compare agents on a small server.")
    parser.add_argument("--suite", choices=list(SUITES), default="all")
    parser.add_argument("--rows", nargs="+", choices=list(ROWS), metavar="ROW")
    parser.add_argument("--memory", default="3584M")
    parser.add_argument("--slots", nargs="+", default=[f"{last - 1},{last}"])
    parser.add_argument("--sim-cpus", default=f"0-{max(0, last - 2)}")
    parser.add_argument("--no-build", action="store_true")
    args = parser.parse_args()
    if not args.no_build:
        build()
    prepare()
    folder = (
        ROOT / "benchmark/.results" / time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    )
    folder.mkdir(parents=True)
    settings = {"arguments": vars(args), "environment": environment()}
    (folder / "environment.json").write_text(json.dumps(settings, indent=1) + "\n")
    free: queue.Queue[str] = queue.Queue()
    for cpus in args.slots:
        free.put(cpus)
    results: dict[str, dict[str, object]] = {}

    def run(name: str) -> None:
        slot = free.get()
        try:
            results[name] = measure(
                name, slot, free_port(), args.sim_cpus, args.memory, folder / name
            )
        finally:
            free.put(slot)

    def show(line: str) -> None:
        print(line, flush=True)
        with open(folder / "tables.md", "a") as tables:
            tables.write(line + "\n")

    names = args.rows or SUITES[args.suite]
    with concurrent.futures.ThreadPoolExecutor(len(args.slots)) as pool:
        for suite, header in HEADERS.items():
            chosen = [name for name in names if name in SUITES[suite]]
            if chosen:
                show(header)
            for name, _ in zip(chosen, pool.map(run, chosen), strict=True):
                show(table_row(name, results[name], suite))
                (folder / "summary.json").write_text(
                    json.dumps(results, indent=1) + "\n"
                )
            if chosen:
                show("")
    print(f"Recorded in {folder}")


if __name__ == "__main__":
    main()
