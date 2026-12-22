"""Turns raw measurements into the figures and table of `results.md`."""

HEADER = """| Row | Memory | Per agent | CPU per turn | Median turn | Failed turns |
| --- | ---: | ---: | ---: | ---: | ---: |"""


def derive(result: dict[str, object], agents: int) -> dict[str, object]:
    group = result["cgroup"]
    assert isinstance(group, dict)
    peak = (
        group["peak_anon_mib"] + group["peak_kernel_mib"] - result.get("driver_mib", 0)
    )
    turns = result.get("turns")
    return {
        "peak_mib": round(peak, 1),
        "mib_per_agent": round(peak / agents, 2),
        "cpu_ms_per_turn": round(group["cpu_s"] * 1000 / turns, 1) if turns else None,
    }


def table_row(name: str, result: dict[str, object]) -> str:
    derived = result.get("derived")
    if (
        result.get("stopped")
        or not isinstance(derived, dict)
        or not result.get("turns")
    ):
        why = result.get("stopped") or result.get("invalid") or result.get("failures")
        why = why or result.get("stderr") or "no turn finished"
        return f"| {name} | {' '.join(str(why).split())[:200]} | | | | |"
    failures = sum(result["failures"].values())
    median = result["turn_ms"]["p50"] / 1000
    return (
        f"| {name} | {derived['peak_mib']} MiB | {derived['mib_per_agent']} MiB "
        f"| {derived['cpu_ms_per_turn']} ms | {median:.1f} s | {failures} |"
    )
