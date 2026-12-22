"""Drives a burst of distinct sessions through borrild and the Python SDK.

Reproduces the 1.1.2 four-core measurements: `poll` waits with `wait_turn`, `stream`
follows every turn with `dispatch_stream`, and `barrier` holds every turn inside a host
tool until all of them are there. `kill` finishes that many turns, blocks as many in a tool,
queues one more behind each, kills the daemon with SIGKILL and reads every turn back from a
new daemon on the same database.

    uv run --project sdk/python python benchmarks/harness/burst.py poll 1000 --cpus 0,2,4,6
"""

import argparse
import asyncio
import collections
import contextlib
import json
import os
import shutil
import signal
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

from borril import Agent, BorrilClient, Permission, ProviderSpec, tool

ROOT = Path(__file__).resolve().parents[2]


def status(pid: int) -> dict[str, float]:
    out = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in ("VmRSS", "VmHWM", "RssAnon"):
            out[key] = round(int(value.split()[0]) / 1024, 2)
    return out


def cpu_seconds(pid: int) -> float:
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def percentile(values: list[float], p: float) -> float:
    ordered = sorted(values)
    return round(ordered[min(len(ordered) - 1, int(len(ordered) * p))] * 1000, 1)


async def run(args: argparse.Namespace) -> dict[str, object]:
    scratch = Path(tempfile.mkdtemp(prefix="burst-", dir=args.scratch))
    entered = 0
    everyone = asyncio.Event()

    @tool(permission=Permission.ALLOW, timeout_ms=300_000)
    async def hold() -> str:
        """Waits until every turn of the burst is running."""
        nonlocal entered
        entered += 1
        if entered == args.width:
            everyone.set()
        await everyone.wait()
        return "released"

    reply = "word " * args.words
    script: list[object] = []
    if args.mode == "barrier":
        script += [[("hold", {})]] * args.width
    script += [reply] * args.width
    agent = Agent(
        name="burst",
        model="scripted/m",
        provider=ProviderSpec.scripted("scripted", script),
        tools=[hold] if args.mode == "barrier" else [],
        db=scratch / "burst.db",
        borrild_bin=args.borrild,
    )
    result: dict[str, object] = {"mode": args.mode, "width": args.width}
    try:
        async with agent:
            client: BorrilClient = agent.client
            proc = client._managed_proc
            assert proc is not None
            pid = proc.pid
            await asyncio.sleep(1)
            result["base_mib"] = status(pid)["VmRSS"]
            cpu = cpu_seconds(pid)
            kinds: collections.Counter[str] = collections.Counter()
            latencies: list[float] = []
            started = time.perf_counter()

            async def one(i: int) -> None:
                session = f"burst:u{i}"
                sent = time.perf_counter()
                try:
                    if args.mode == "stream":
                        last = ""
                        async for event in client.dispatch_stream(
                            session, "chat", "go"
                        ):
                            last = event.type
                            if last == "turn.failed":
                                last += f": {json.dumps(event.data)[:300]}"
                            if event.type in ("stream.gap", "stream.lost"):
                                kinds[event.type] += 1
                        kinds[last] += 1
                    else:
                        turn = await client.dispatch(session, "chat", "go")
                        record = await client.wait_turn(session, turn, timeout=300)
                        kinds[record.type] += 1
                except Exception as exc:  # noqa: BLE001
                    kinds[f"{type(exc).__name__}: {str(exc)[:80]}"] += 1
                latencies.append(time.perf_counter() - sent)

            await asyncio.gather(*(one(i) for i in range(args.width)))
            elapsed = time.perf_counter() - started
            result |= {
                "seconds": round(elapsed, 3),
                "turns_per_s": round(args.width / elapsed, 1),
                "p50_ms": percentile(latencies, 0.5),
                "p95_ms": percentile(latencies, 0.95),
                "daemon_cpu_s": round(cpu_seconds(pid) - cpu, 2),
                "peak_mib": status(pid)["VmHWM"],
                "outcomes": dict(kinds),
            }
            for wait in args.settle:
                await asyncio.sleep(wait)
                stats = await client.daemon_stats()
                result[f"after_{wait}s_mib"] = status(pid)["VmRSS"]
                result[f"after_{wait}s_resident"] = stats.get("resident_instances")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return result


async def kill(args: argparse.Namespace) -> dict[str, object]:
    scratch = Path(tempfile.mkdtemp(prefix="kill-", dir=args.scratch))
    calls = 0
    everyone = asyncio.Event()

    @tool(permission=Permission.ALLOW, timeout_ms=300_000)
    async def hold() -> str:
        """Blocks until the daemon dies."""
        nonlocal calls
        calls += 1
        if calls == args.width:
            everyone.set()
        await asyncio.Event().wait()
        return "never"

    def agent(script: list[object]) -> Agent:
        return Agent(
            name="burst",
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", script),
            tools=[hold],
            db=scratch / "kill.db",
            borrild_bin=args.borrild,
        )

    async def outcomes(
        client: BorrilClient, turns: list[tuple[str, str]]
    ) -> dict[str, int]:
        records = await asyncio.gather(
            *(client.wait_turn(session, turn, timeout=60) for session, turn in turns)
        )
        return dict(collections.Counter(r.type for r in records))

    result: dict[str, object] = {"mode": "kill", "width": args.width}
    first = agent(["done"] * args.width + [[("hold", {})]] * args.width)
    try:
        await first.__aenter__()
        client = first.client
        proc = client._managed_proc
        assert proc is not None

        async def send(prefix: str) -> list[tuple[str, str]]:
            sessions = [f"burst:{prefix}{i}" for i in range(args.width)]
            turns = await asyncio.gather(
                *(client.dispatch(s, "chat", "go") for s in sessions)
            )
            return list(zip(sessions, turns, strict=True))

        finished = await send("done")
        result["finished_before"] = await outcomes(client, finished)
        blocked = await send("held")
        await asyncio.wait_for(everyone.wait(), 60)
        queued = await send("held")
        os.kill(proc.pid, signal.SIGKILL)
        killed = time.perf_counter()
        with contextlib.suppress(Exception):
            await asyncio.wait_for(first.__aexit__(None, None, None), 10)
        async with agent(["after"] * (args.width + 1)) as second:
            result["reopened_s"] = round(time.perf_counter() - killed, 3)
            result["finished"] = await outcomes(second.client, finished)
            result["blocked"] = await outcomes(second.client, blocked)
            result["queued"] = await outcomes(second.client, queued)
            result["settled_s"] = round(time.perf_counter() - killed, 3)
            result["tool_calls"] = calls
        with contextlib.closing(sqlite3.connect(scratch / "kill.db")) as db:
            result["integrity"] = db.execute("PRAGMA integrity_check").fetchone()[0]
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return result


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["poll", "stream", "barrier", "kill"])
    parser.add_argument("width", type=int)
    parser.add_argument("--words", type=int, default=20)
    parser.add_argument("--cpus", default="")
    parser.add_argument("--settle", type=int, nargs="*", default=[2, 15])
    parser.add_argument("--scratch", default=str(ROOT / "target/tmp"))
    parser.add_argument("--borrild", default=str(ROOT / "target/release/borrild"))
    args = parser.parse_args()
    if args.cpus:
        os.sched_setaffinity(0, {int(c) for c in args.cpus.split(",")})
    Path(args.scratch).mkdir(parents=True, exist_ok=True)
    json.dump(asyncio.run(kill(args) if args.mode == "kill" else run(args)), sys.stdout)
    print()


if __name__ == "__main__":
    main()
