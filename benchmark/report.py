"""Turns the recorded samples, turns and requests of a row into its figures and table row."""

import json
from pathlib import Path

SETTLED_TURNS = 3

HEADERS = {
    "fleet": """| Row | Memory | Per agent | CPU per turn | Median turn | Turns per agent | Failed turns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |""",
    "context": """| Row | Context sent | Memory | Per agent | CPU per turn | Outside the model | Failed turns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |""",
}


def lines(path: Path) -> list[dict[str, object]]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line]


def median(values: list[float]) -> float | None:
    ordered = sorted(values)
    return ordered[len(ordered) // 2] if ordered else None


def cpu_at(samples: list[dict[str, float]], at_ms: float) -> float:
    before = [s["usage_usec"] for s in samples if s["at_ms"] <= at_ms]
    return before[-1] if before else 0


def settled(done: list[dict[str, object]], agents: int) -> float | None:
    """When the fleet had finished `SETTLED_TURNS` turns per agent, or None if it never did.

    Agents hold more history with every turn, so memory only compares at equal work.
    """
    ended = sorted(t["ended_ms"] for t in done)
    needed = SETTLED_TURNS * agents
    return ended[needed - 1] if len(ended) >= needed else None


def derive(result: dict[str, object], agents: int, record: Path) -> dict[str, object]:
    """Works out a row's figures from its files, in bytes and milliseconds.

    Where a history was built up first, only the turns after it count.
    """
    samples = lines(record / "samples.jsonl")
    turns = lines(record / "turns.jsonl")
    requests = lines(record / "requests.jsonl")
    if not samples:
        return {}
    filled = [t["ended_ms"] for t in turns if t["fill"]]
    begin = max(filled) if filled else 0
    done = [
        t for t in turns if not t["fill"] and not t["failure"] and t["ended_ms"] > begin
    ]
    end = max((t["ended_ms"] for t in done), default=samples[-1]["at_ms"])
    if not filled:
        end = samples[-1]["at_ms"]
    driver = result.get("driver_mib", 0) * 1048576
    window = [s for s in samples if begin <= s["at_ms"] <= end] or samples
    peak = max(s["anon"] for s in window) + max(s["kernel"] for s in window) - driver
    settled_ms = settled(done, agents)
    early = [s for s in window if settled_ms and s["at_ms"] <= settled_ms]
    cpu_ms = (cpu_at(samples, end) - cpu_at(samples, begin)) / 1000
    calls = [
        r for r in requests if r["received_ms"] >= begin and r["outcome"] == "completed"
    ]
    took = [t["ended_ms"] - t["sent_ms"] for t in done]
    model_ms = busy_ms(done, requests) if agents == 1 else 0
    return {
        "measured_from_ms": begin,
        "measured_to_ms": end,
        "turns": len(done),
        "failed_turns": sum(bool(t["failure"]) for t in turns),
        "peak_bytes": peak,
        "bytes_per_agent": peak / agents,
        "settled_ms": settled_ms,
        "settled_peak_bytes": max(s["anon"] for s in early)
        + max(s["kernel"] for s in early)
        - driver
        if early
        else None,
        "cpu_ms_per_turn": cpu_ms / len(done) if done else None,
        "turn_ms": {
            "median": median(took),
            "min": min(took, default=None),
            "max": max(took, default=None),
        },
        "ms_outside_model_per_turn": (sum(took) - model_ms) / len(done)
        if done and agents == 1
        else None,
        "context_tokens_median": median([r["context_tokens"] for r in calls]),
        "context_tokens_max": max((r["context_tokens"] for r in requests), default=0),
        "request_bytes_median": median([r["bytes_in"] for r in calls]),
    }


def busy_ms(turns: list[dict[str, object]], requests: list[dict[str, object]]) -> float:
    """The time within the turns when at least one model call was running."""
    total = 0.0
    for turn in turns:
        reached = turn["sent_ms"]
        for call in sorted(requests, key=lambda r: r["received_ms"]):
            start = max(reached, call["received_ms"])
            end = min(turn["ended_ms"], call["finished_ms"])
            if end > start:
                total += end - start
                reached = end
    return total


def table_row(name: str, result: dict[str, object], suite: str) -> str:
    derived = result.get("derived")
    unusable = result.get("stopped") or result.get("invalid")
    if unusable or not derived or not derived["turns"]:
        why = result.get("stopped") or result.get("invalid") or result.get("failures")
        why = why or result.get("stderr") or "no turn finished"
        columns = HEADERS[suite].splitlines()[1].count("|") - 2
        return f"| {name} | {' '.join(str(why).split())[:200]} |" + " |" * (columns - 1)
    agents = derived["peak_bytes"] / derived["bytes_per_agent"]
    peak = derived["peak_bytes"]
    if suite == "fleet":
        peak = derived["settled_peak_bytes"] or peak
    cells = [
        f"{peak / 1048576:.1f} MiB",
        f"{peak / agents / 1048576:.2f} MiB",
        f"{derived['cpu_ms_per_turn']:.0f} ms",
    ]
    if suite == "context":
        outside = derived["ms_outside_model_per_turn"]
        cells.insert(0, f"{derived['context_tokens_median'] / 1000:,.0f}k")
        cells.append("" if outside is None else f"{outside:.0f} ms")
    else:
        cells.append(f"{derived['turn_ms']['median'] / 1000:.1f} s")
        cells.append(f"{derived['turns'] / agents:.1f}")
    return "| " + " | ".join([name, *cells, str(derived["failed_turns"])]) + " |"
