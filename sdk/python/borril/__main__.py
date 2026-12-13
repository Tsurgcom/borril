from __future__ import annotations

import argparse
import runpy
import sys
from pathlib import Path
from typing import Optional, Sequence

from .agent import Agent


def _load_agent(target: str) -> Agent:
    path_text, _, attr = target.partition(":")
    path = Path(path_text).resolve()
    if not path.is_file():
        raise SystemExit(f"borril: no such file: {path_text}")
    sys.path.insert(0, str(path.parent))
    namespace = runpy.run_path(str(path), run_name="__borril_repl__")
    if attr:
        found = namespace.get(attr)
        if not isinstance(found, Agent):
            raise SystemExit(f"borril: {attr!r} in {path_text} is not an Agent")
        return found
    agents = {k: v for k, v in namespace.items() if isinstance(v, Agent)}
    if len(agents) == 1:
        return next(iter(agents.values()))
    if not agents:
        raise SystemExit(
            f"borril: {path_text} defines no module-level Agent; "
            "create one at the top level, e.g. `agent = Agent(...)`"
        )
    names = ", ".join(sorted(agents))
    raise SystemExit(
        f"borril: {path_text} defines several agents ({names}); "
        f"pick one with {path_text}:<name>"
    )


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(prog="python -m borril")
    commands = parser.add_subparsers(dest="command", required=True)
    repl = commands.add_parser(
        "repl", help="chat with an Agent defined in a Python file"
    )
    repl.add_argument("target", help="path/to/file.py or path/to/file.py:agent")
    repl.add_argument("--session", help="session key to use (default: a fresh one)")
    repl.add_argument("--no-reasoning", action="store_true", help="hide reasoning")
    repl.add_argument("--no-tools", action="store_true", help="hide tool calls")
    repl.add_argument("--no-usage", action="store_true", help="hide per-turn usage")
    args = parser.parse_args(argv)

    agent = _load_agent(args.target)
    agent.repl(
        session=args.session,
        reasoning=not args.no_reasoning,
        tools=not args.no_tools,
        usage=not args.no_usage,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
