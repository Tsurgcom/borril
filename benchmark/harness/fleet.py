"""Runs a fleet of agents in a cgroup the size of a small server, against `sim_model`.

The model simulator runs outside the cgroup, on other CPUs. Everything the fleet starts,
sandboxes and virtual machines included, counts towards its limits.

    python3 benchmark/harness/fleet.py --memory 3584M --cpus 26,27 -- \\
        target/release/examples/fleet_host --agents 1000 --seconds 40 --dir {dir} \\
        --base-url {url}

`{dir}` is an empty scratch directory, `{url}` the simulator's base URL and `{record}` the
directory given with `--record`. That directory receives every memory and CPU sample, every
model request, the fleet's output and the command, unrounded.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MEMORY = (
    "anon",
    "kernel",
    "file",
    "shmem",
    "kernel_stack",
    "pagetables",
    "slab",
    "sock",
)


def keyed(path: Path) -> dict[str, int]:
    try:
        return {
            k: int(v)
            for k, v in (line.split() for line in path.read_text().splitlines())
        }
    except OSError:
        return {}


def mib(value: int) -> float:
    return round(value / 1048576, 1)


def available_mib() -> int:
    for line in Path("/proc/meminfo").read_text().splitlines():
        if line.startswith("MemAvailable"):
            return int(line.split()[1]) // 1024
    return 0


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--memory", default="3584M")
    parser.add_argument("--cpus", default="26,27")
    parser.add_argument("--sim-cpus", default="4-19")
    parser.add_argument("--sim-args", default="")
    parser.add_argument("--port", type=int, default=8100)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--scratch", default=str(ROOT / "target/tmp"))
    parser.add_argument("--timeout", type=float, default=150)
    parser.add_argument("--record", type=Path)
    parser.add_argument("command", nargs="+")
    args = parser.parse_args()
    count = sum(
        int(p.split("-")[-1]) - int(p.split("-")[0]) + 1 for p in args.cpus.split(",")
    )
    os.makedirs(args.scratch, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="fleet-", dir=args.scratch))
    record = args.record or scratch / "record"
    record.mkdir(parents=True, exist_ok=True)
    sim = subprocess.Popen(
        [
            "taskset",
            "-c",
            args.sim_cpus,
            str(ROOT / "target/release/examples/sim_model"),
        ]
        + ["--port", str(args.port), "--host", args.host, *args.sim_args.split()]
        + ["--log", str(record / "requests.jsonl")],
        stdout=subprocess.PIPE,
        text=True,
    )
    unit = f"borril-fleet-{os.getpid()}"
    result: dict[str, object] = {}
    peak = {"anon": 0, "kernel": 0, "current": 0}
    samples = []
    stopped = None
    try:
        assert sim.stdout is not None
        if not sim.stdout.readline():
            sys.exit("the simulated model could not start")
        base = f"http://{args.host}:{args.port}"
        fill = {"dir": str(scratch), "url": f"{base}/v1"}
        command = [
            part.replace("{dir}", fill["dir"])
            .replace("{url}", fill["url"])
            .replace("{record}", str(record))
            for part in args.command
        ]
        started = time.monotonic()
        settings = {
            k: str(v) if isinstance(v, Path) else v for k, v in vars(args).items()
        }
        settings["command"] = command
        settings["started_ms"] = time.time() * 1000
        (record / "run.json").write_text(json.dumps(settings, indent=1) + "\n")
        with open(record / "stderr.txt", "w") as errors:
            fleet = subprocess.Popen(
                ["systemd-run", "--user", "--scope", "-q", "--unit", unit]
                + ["-p", f"MemoryMax={args.memory}", "-p", "MemorySwapMax=0"]
                + ["-p", f"CPUQuota={count * 100}%", "-p", "TasksMax=infinity"]
                + ["taskset", "-c", args.cpus, *command],
                stdout=subprocess.PIPE,
                stderr=errors,
                text=True,
            )
        group = None
        cpu = {}
        sample_log = open(record / "samples.jsonl", "w", buffering=1)  # noqa: SIM115
        while fleet.poll() is None:
            time.sleep(0.1)
            if group is None:
                show = [
                    "systemctl",
                    "--user",
                    "show",
                    "-P",
                    "ControlGroup",
                    f"{unit}.scope",
                ]
                path = subprocess.run(
                    show, check=False, capture_output=True, text=True
                ).stdout.strip()
                if path:
                    group = Path("/sys/fs/cgroup" + path)
                continue
            stat = keyed(group / "memory.stat")
            if not stat:
                continue
            cpu = keyed(group / "cpu.stat") or cpu
            now = {
                "anon": stat["anon"],
                "kernel": stat["kernel"],
                "current": int((group / "memory.current").read_text()),
            }
            peak = {k: max(peak[k], now[k]) for k in peak}
            sample = {
                "at_ms": time.time() * 1000,
                "current": now["current"],
                "peak": int((group / "memory.peak").read_text()),
                **{k: stat[k] for k in MEMORY if k in stat},
                **cpu,
            }
            sample_log.write(json.dumps(sample) + "\n")
            samples.append(
                (
                    time.monotonic() - started,
                    now["anon"] + now["kernel"],
                    cpu["usage_usec"],
                )
            )
            events = keyed(group / "memory.events")
            if events.get("oom_kill"):
                stopped = "out of memory"
            elif available_mib() < 1200:
                stopped = "host memory guard"
            elif time.monotonic() - started > args.timeout:
                stopped = "timeout"
            if stopped:
                subprocess.run(
                    ["systemctl", "--user", "kill", "-s", "KILL", f"{unit}.scope"],
                    check=False,
                )
                break
        assert fleet.stdout is not None
        output = fleet.stdout.read()
        (record / "stdout.txt").write_text(output)
        fleet.wait()
        for line in output.splitlines():
            if line.startswith("{"):
                result = json.loads(line)
        if stopped:
            result["stopped"] = stopped
        elif fleet.returncode:
            result["exit"] = fleet.returncode
        if not output or stopped or fleet.returncode:
            result["stderr"] = (record / "stderr.txt").read_text()[-600:]
        used = sorted(s[1] for s in samples)
        elapsed = samples[-1][0] if samples else 0
        middle = [s for s in samples if elapsed * 0.4 <= s[0] <= elapsed * 0.85]
        result["cgroup"] = {
            "peak_anon_mib": mib(peak["anon"]),
            "peak_kernel_mib": mib(peak["kernel"]),
            "peak_with_cache_mib": mib(peak["current"]),
            "median_anon_kernel_mib": mib(used[len(used) // 2]) if used else 0,
            "cpu_s": round(cpu.get("usage_usec", 0) / 1e6, 1),
            "steady_cpu_cores": round(
                (middle[-1][2] - middle[0][2]) / 1e6 / (middle[-1][0] - middle[0][0]), 2
            )
            if len(middle) > 1
            else None,
        }
        with urllib.request.urlopen(f"{base}/stats") as reply:
            result["model"] = json.load(reply)
        if not result["model"]["requests"]:
            result["invalid"] = "the fleet never reached the model"
    finally:
        sim.terminate()
        shutil.rmtree(scratch, ignore_errors=True)
    if args.record:
        (record / "result.json").write_text(json.dumps(result, indent=1) + "\n")
    json.dump(result, sys.stdout)
    print()


if __name__ == "__main__":
    main()
