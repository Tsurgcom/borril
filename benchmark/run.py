"""Runs the benchmarks in `results.md`, prints them as tables and records everything.

Rows run strictly one at a time, each in its own cgroup the size of a small server and always on
the same CPU cores, against a simulated model that runs outside it on other cores. Harnesses that
are not installed are skipped. `methodology.md` says how to install them, and what the files in
`benchmark/.results/` hold.

    python3 benchmark/run.py                                  # every row
    python3 benchmark/run.py --suite context                  # 100k, 250k and 500k tokens
    python3 benchmark/run.py --rows borril-1 borril-100
    python3 benchmark/run.py --rows pi-microvm-14             # any number of microVMs up to 40
"""

import argparse
import fcntl
import json
import socket
import time

from cores import check_cores, default_cores
from environment import environment
from harnesses import ROOT, build, prepare
from measure import measure
from report import HEADERS, table_row
from rows import DEFAULT_ROWS, ROWS, SUITES

SETTLE_S = 3


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def main() -> None:
    cpus, sim_cpus = default_cores()
    parser = argparse.ArgumentParser(description="Compare agents on a small server.")
    parser.add_argument("--suite", choices=list(SUITES))
    parser.add_argument("--rows", nargs="+", choices=list(ROWS), metavar="ROW")
    parser.add_argument("--memory", default="3584M")
    parser.add_argument("--cpus", default=cpus)
    parser.add_argument("--sim-cpus", default=sim_cpus)
    parser.add_argument("--no-build", action="store_true")
    args = parser.parse_args()
    check_cores(args.cpus, args.sim_cpus)
    (ROOT / "target/tmp").mkdir(parents=True, exist_ok=True)
    lock = open(ROOT / "target/tmp/machine.lock", "w")  # noqa: SIM115
    fcntl.flock(lock, fcntl.LOCK_EX)
    if not args.no_build:
        build()
    prepare()
    folder = (
        ROOT / "benchmark/.results" / time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    )
    folder.mkdir(parents=True)
    settings = {"arguments": vars(args), "environment": environment()}
    (folder / "environment.json").write_text(json.dumps(settings, indent=1) + "\n")
    fcntl.flock(lock, fcntl.LOCK_UN)
    results: dict[str, dict[str, object]] = {}

    def show(line: str) -> None:
        print(line, flush=True)
        with open(folder / "tables.md", "a") as tables:
            tables.write(line + "\n")

    suites = [args.suite] if args.suite else list(DEFAULT_ROWS)
    names = args.rows or [name for suite in suites for name in DEFAULT_ROWS[suite]]
    for suite, header in HEADERS.items():
        chosen = [name for name in names if name in SUITES[suite]]
        if chosen:
            show(header)
        for name in chosen:
            time.sleep(SETTLE_S)
            fcntl.flock(lock, fcntl.LOCK_EX)
            time.sleep(SETTLE_S)
            results[name] = measure(
                name, args.cpus, free_port(), args.sim_cpus, args.memory, folder / name
            )
            fcntl.flock(lock, fcntl.LOCK_UN)
            show(table_row(name, results[name], suite))
            (folder / "summary.json").write_text(json.dumps(results, indent=1) + "\n")
        if chosen:
            show("")
    print(f"Recorded in {folder}")


if __name__ == "__main__":
    main()
