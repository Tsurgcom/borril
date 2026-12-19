"""Run the SDK test suite with one test method per job across worker processes.

Usage: python sdk/python/tests/run_parallel.py [-j JOBS] [-v]

Every test isolates its daemon, sockets, ports and directories, so tests can run
concurrently. The exit status is nonzero when any test fails or errors.
"""

from __future__ import annotations

import argparse
import io
import multiprocessing
import os
import sys
import time
import unittest
from pathlib import Path

TESTS = Path(__file__).resolve().parent


def _ids(suite: unittest.TestSuite) -> list[str]:
    ids: list[str] = []
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            ids.extend(_ids(item))
        else:
            ids.append(item.id())
    return ids


def _init() -> None:
    sys.path.insert(0, str(TESTS))


def _run(test_id: str) -> tuple[str, int, int, int, int, float, str]:
    stream = io.StringIO()
    started = time.monotonic()
    suite = unittest.defaultTestLoader.loadTestsFromName(test_id)
    result = unittest.TextTestRunner(stream=stream, verbosity=2).run(suite)
    return (
        test_id,
        result.testsRun,
        len(result.failures),
        len(result.errors),
        len(result.skipped),
        time.monotonic() - started,
        stream.getvalue(),
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("-j", "--jobs", type=int, default=min(os.cpu_count() or 1, 12))
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args()

    _init()
    loader = unittest.defaultTestLoader
    ids = _ids(loader.discover(str(TESTS), top_level_dir=str(TESTS)))
    started = time.monotonic()
    ran = failed = errored = skipped = 0
    context = multiprocessing.get_context("spawn")
    with context.Pool(args.jobs, initializer=_init) as pool:
        for test_id, n, f, e, s, seconds, output in pool.imap_unordered(_run, ids):
            ran += n
            failed += f
            errored += e
            skipped += s
            if f or e or args.verbose:
                sys.stdout.write(f"== {test_id} ({seconds:.1f}s)\n{output}")
                sys.stdout.flush()
    elapsed = time.monotonic() - started
    print(
        f"Ran {ran} tests in {elapsed:.1f}s: "
        f"{failed} failed, {errored} errors, {skipped} skipped"
    )
    return 1 if failed or errored or ran == 0 else 0


if __name__ == "__main__":
    sys.exit(main())
