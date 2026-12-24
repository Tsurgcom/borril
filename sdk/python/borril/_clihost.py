"""Hosts an agent for the `borril` terminal interface, which runs the runtime itself.

The interface starts `python -m borril._clihost FILE` with the wire protocol on this
process's stdin and stdout. Before anything else is loaded, those descriptors are set
aside for the protocol and stdout is pointed at stderr, so a `print` in the user's file
cannot corrupt a frame. The first line written is a JSON handshake naming the template,
the session and the daemon flags; after it the agent registers as an ordinary host.
"""

from __future__ import annotations

import argparse
import asyncio
import dataclasses
import json
import os
import runpy
import subprocess
import sys
import sysconfig
from pathlib import Path
from typing import Any, Optional, Sequence

from .agent import Agent, _slugify

HANDSHAKE_VERSION = 1

_NATIVE_MAGIC = (
    b"\x7fELF",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\xfe\xed\xfa\xcf",
)


class _UsageError(Exception):
    """A user-facing error from loading or configuring the agent file."""

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


@dataclasses.dataclass
class _Loaded:
    """An agent found in the user's file, with the name and path it came from."""

    agent: Agent
    name: str
    path: Path


def _split_target(target: str) -> tuple[str, str]:
    idx = target.rfind(".py:")
    if idx != -1:
        return target[: idx + 3], target[idx + 4 :]
    return target, ""


def _find_agent(target: str, name: Optional[str] = None) -> _Loaded:
    """Loads a Python file and returns the Agent it names or defines."""
    path_text, attr = _split_target(target)
    if name and attr and name != attr:
        raise _UsageError(f"{target} and --agent {name} name different agents")
    attr = attr or name or ""
    path = Path(path_text).resolve()
    if not path.is_file():
        raise _UsageError(f"no such file: {path_text}")
    sys.path.insert(0, str(path.parent))
    try:
        namespace = runpy.run_path(str(path), run_name="__borril_repl__")
    except FileNotFoundError as err:
        raise _UsageError(f"{path_text} failed to load: {err}") from err
    except Exception as err:
        raise _UsageError(
            f"{path_text} failed to load: {type(err).__name__}: {err}"
        ) from err
    if attr:
        found = namespace.get(attr)
        if not isinstance(found, Agent):
            raise _UsageError(f"{attr!r} in {path_text} is not an Agent")
        return _Loaded(found, attr, path)
    agents = {k: v for k, v in namespace.items() if isinstance(v, Agent)}
    if len(agents) == 1:
        ((found_name, agent),) = agents.items()
        return _Loaded(agent, found_name, path)
    if not agents:
        raise _UsageError(
            f"{path_text} defines no module-level Agent; "
            "create one at the top level, e.g. `agent = Agent(...)`"
        )
    names = ", ".join(sorted(agents))
    raise _UsageError(
        f"{path_text} defines several agents ({names}); "
        f"pick one with --agent NAME or {path_text}:<name>"
    )


def _resolve_db(flag: Optional[str]) -> tuple[Optional[str], str]:
    """Resolves the database path from the flag, environment, or agent default."""
    if flag:
        return flag, "--db"
    env = os.environ.get("BORRIL_DB", "").strip()
    if env:
        return env, "BORRIL_DB"
    return None, "agent"


def _check_db_path(db: str, read_only: bool = False) -> Optional[str]:
    """Returns a problem with the database path, or `None` when it is usable."""
    if db == ":memory:" or read_only:
        return None
    parent = Path(db).expanduser().resolve().parent
    if not parent.is_dir():
        return f"the directory for database {db} does not exist; create {parent}"
    if not os.access(parent, os.W_OK):
        return f"the directory for database {db} is not writable: {parent}"
    return None


def _default_user() -> Optional[str]:
    """Returns the login name from `USER` or `LOGNAME`, or `None`."""
    for name in ("USER", "LOGNAME"):
        value = os.environ.get(name, "").strip()
        if value:
            return value
    return None


def _prepare(
    loaded: _Loaded,
    *,
    db: Optional[str],
    model: Optional[str],
    default_db: Optional[str] = None,
    read_only: bool = False,
) -> Optional[str]:
    """Applies command-line overrides to a loaded agent and returns its db path."""
    agent = loaded.agent
    if not agent._named:
        agent.template_id = _slugify(f"{loaded.path.stem}_{loaded.name}")
    if model:
        if "/" not in model:
            raise _UsageError(f"--model must be provider/model, got {model!r}")
        agent.model = model
    client = agent.client
    managed = agent._owns_client and client._managed_bin is not None
    resolved, source = _resolve_db(db)
    if resolved is not None and not (managed and client._managed_stdio):
        if source == "--db":
            raise _UsageError(
                "--db needs an Agent that starts its own daemon; "
                "this one connects to a running daemon, which owns its database"
            )
        resolved = None
    if (
        resolved is None
        and default_db
        and managed
        and client._managed_stdio
        and client._managed_db in (None, ":memory:")
    ):
        resolved = default_db
    if resolved is not None:
        problem = _check_db_path(resolved, read_only)
        if problem:
            raise _UsageError(f"{problem}")
        client._managed_db = resolved
    return client._managed_db if managed else None


def _write_line(fd: int, payload: dict[str, Any]) -> None:
    """Writes one JSON line to a file descriptor, looping until all bytes are sent."""
    data = (json.dumps(payload) + "\n").encode()
    while data:
        written = os.write(fd, data)
        data = data[written:]


def _is_native(path: Path) -> bool:
    """Returns whether the file starts with a known native executable magic number."""
    try:
        with path.open("rb") as f:
            return f.read(4) in _NATIVE_MAGIC
    except OSError:
        return False


def find_cli_bin() -> Optional[Path]:
    """Finds the native `borril` binary, never a script of that name.

    Looks at `BORRIL_CLI_BIN`, then next to the `borrild` binary the SDK would use,
    then in this environment's scripts directory, where a platform wheel installs it,
    then at each `borril` on `PATH` that is a native executable.

    Returns:
        The binary, or `None` when none is installed.
    """
    env = os.environ.get("BORRIL_CLI_BIN")
    if env:
        path = Path(env)
        return path if path.is_file() and _is_native(path) else None
    from .client import _find_borrild_bin

    try:
        sibling = _find_borrild_bin().resolve().parent / "borril"
    except FileNotFoundError:
        sibling = None
    if sibling is not None and sibling.is_file() and _is_native(sibling):
        return sibling
    bundled = Path(sysconfig.get_path("scripts")) / "borril"
    if bundled.is_file() and _is_native(bundled):
        return bundled
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        candidate = Path(entry or ".") / "borril"
        if (
            candidate.is_file()
            and os.access(candidate, os.X_OK)
            and _is_native(candidate)
        ):
            return candidate
    return None


def handshake(agent: Agent, session: Optional[str]) -> dict[str, Any]:
    """Builds the first line the host sends to the interface.

    Args:
        agent: The `Agent` to serve.
        session: Session key to open, or `None` for a fresh one.

    Returns:
        The handshake, or one carrying an `error` when the agent cannot be served.
    """
    flags = agent.client._daemon_flags()
    if flags is None or not agent._owns_client:
        return {
            "error": "this Agent connects to a running daemon (socket= or client=); "
            "the terminal interface runs its own, so start the agent without them"
        }
    if agent._started or agent.client._writer is not None:
        return {
            "error": "this Agent was still running when the file finished loading; "
            'close it there, or start it under `if __name__ == "__main__":`'
        }
    return {
        "borril_cli": HANDSHAKE_VERSION,
        "template_id": agent.template_id,
        "session": session,
        "daemon_args": flags,
    }


async def serve(agent: Agent, read_fd: int, write_fd: int) -> None:
    """Registers the agent over the pipes and serves its tools until disconnected.

    Args:
        agent: The `Agent`, not yet started.
        read_fd: Pipe the interface writes protocol frames to.
        write_fd: Pipe the interface reads protocol frames from.
    """
    with agent.client._over_pipes(read_fd, write_fd):
        try:
            await agent.start()
            await agent.client._wait_disconnected()
        finally:
            try:
                await agent.close()
            except Exception:
                pass


def _take_stdio() -> tuple[int, int]:
    """Reserves stdin and stdout for the protocol and redirects them away."""
    read_fd = os.dup(0)
    write_fd = os.dup(1)
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    os.dup2(2, 1)
    return read_fd, write_fd


def _line_repl(args: argparse.Namespace) -> int:
    """Runs the agent's plain input chat in this process and returns its exit status."""
    session = args.session or _default_user()
    if not session:
        sys.stderr.write(
            "borril: cannot tell your login name from $USER or $LOGNAME; "
            "pass --user ID\n"
        )
        return 2
    try:
        loaded = _find_agent(args.target, args.agent)
        _prepare(loaded, db=args.db, model=args.model, default_db=args.default_db)
    except _UsageError as err:
        sys.stderr.write(f"borril: {err.message}\n")
        return 2
    try:
        loaded.agent.repl(
            session=session,
            reasoning=not args.no_reasoning,
            tools=not args.no_tools,
        )
    except KeyboardInterrupt:
        return 130
    return 0


def _mark_cli_daemon() -> None:
    """Treats a `BORRILD_BIN` that an older `borril` set to its own sibling as its hint.

    Older interfaces set only `BORRILD_BIN`, which would outrank the daemon bundled
    with this SDK. A value that names the `borrild` beside a native `borril` is
    marked as the interface's hint, so the bundled daemon wins over it.
    """
    env = os.environ.get("BORRILD_BIN")
    if not env or os.environ.get("BORRIL_CLI_BORRILD"):
        return
    sibling = Path(env).parent / "borril"
    if Path(env).name == "borrild" and sibling.is_file() and _is_native(sibling):
        os.environ["BORRIL_CLI_BORRILD"] = env


def main(argv: Optional[Sequence[str]] = None) -> int:
    """Loads the agent file named on the command line and serves it to the interface.

    With `--line-repl` it runs the agent's plain `input()` chat in this process
    instead, for the interface's `repl` when input is not a terminal. With
    `--describe` it prints the agent's template and database as JSON and exits.
    Without `--session`, the agent opens for the login name in `USER` or
    `LOGNAME`.

    Args:
        argv: Arguments without the program name.

    Returns:
        The exit status: 0 after a clean disconnect or when the interface closes the connection, 2 when the agent cannot be loaded.
    """
    _mark_cli_daemon()
    parser = argparse.ArgumentParser(prog="borril._clihost")
    parser.add_argument("target")
    parser.add_argument("--agent")
    parser.add_argument("--model")
    parser.add_argument("--db")
    parser.add_argument("--default-db")
    parser.add_argument("--session")
    parser.add_argument("--line-repl", action="store_true")
    parser.add_argument("--describe", action="store_true")
    parser.add_argument("--no-reasoning", action="store_true")
    parser.add_argument("--no-tools", action="store_true")
    parser.add_argument("--read-only", action="store_true")
    if argv is None:
        argv = sys.argv[1:]
    if "--line-repl" in argv:
        return _line_repl(parser.parse_args(argv))
    read_fd, write_fd = _take_stdio()
    args = parser.parse_args(argv)
    try:
        loaded = _find_agent(args.target, args.agent)
        db = _prepare(
            loaded,
            db=args.db,
            model=args.model,
            default_db=args.default_db,
            read_only=args.read_only,
        )
    except _UsageError as err:
        _write_line(write_fd, {"error": err.message})
        return 2
    except Exception as err:
        _write_line(write_fd, {"error": f"{type(err).__name__}: {err}"})
        return 2
    if args.describe:
        _write_line(write_fd, {"template_id": loaded.agent.template_id, "db": db})
        return 0
    loaded.agent._shutdown_sync()
    hello = handshake(loaded.agent, args.session or _default_user())
    _write_line(write_fd, hello)
    if "error" in hello:
        return 2
    try:
        asyncio.run(serve(loaded.agent, read_fd, write_fd))
    except (KeyboardInterrupt, ConnectionError):
        return 0
    except Exception as err:
        sys.stderr.write(f"borril: {type(err).__name__}: {err}\n")
        return 1
    return 0


def run_attached(
    agent: Agent,
    cli: Path,
    *,
    session: Optional[str],
    reasoning: bool,
    tools: bool,
    label: str,
) -> int:
    """Runs the native interface as a child of this process, serving the agent to it.

    Args:
        agent: The `Agent`, not yet started.
        cli: The native `borril` binary.
        session: Session key, or `None` for a fresh one.
        reasoning: Show the model's reasoning.
        tools: Show tool calls.
        label: What the banner calls the agent.

    Returns:
        The interface's exit status.
    """
    host_read, cli_write = os.pipe()
    cli_read, host_write = os.pipe()
    _write_line(host_write, handshake(agent, session))
    command = [
        str(cli),
        "attach",
        "--wire-in",
        str(cli_read),
        "--wire-out",
        str(cli_write),
        "--label",
        label,
    ]
    if not reasoning:
        command.append("--no-reasoning")
    if not tools:
        command.append("--no-tools")
    proc = subprocess.Popen(command, pass_fds=(cli_read, cli_write))
    os.close(cli_read)
    os.close(cli_write)

    async def host() -> None:
        loop = asyncio.get_running_loop()
        exited: asyncio.Future[Any] = loop.run_in_executor(None, proc.wait)
        served = asyncio.ensure_future(serve(agent, host_read, host_write))
        await asyncio.wait({exited, served}, return_when=asyncio.FIRST_COMPLETED)
        failed_to_serve = served.done()
        if not failed_to_serve:
            served.cancel()
        (failure,) = await asyncio.gather(served, return_exceptions=True)
        await exited
        if (
            failed_to_serve
            and isinstance(failure, Exception)
            and not isinstance(failure, ConnectionError)
        ):
            raise failure

    try:
        asyncio.run(host())
    except KeyboardInterrupt:
        proc.terminate()
        proc.wait()
    return proc.returncode or 0


def can_attach(agent: Agent) -> Optional[Path]:
    """Returns the native interface binary when `agent.repl()` can hand over to it.

    It can when stdin and stdout are terminals, the agent has not started and starts its
    own daemon, `BORRIL_REPL` is not `python`, and the binary is installed.

    Args:
        agent: The `Agent`.

    Returns:
        The binary, or `None` to use the Python interface.
    """
    if os.environ.get("BORRIL_REPL", "").lower() == "python":
        return None
    if agent._started or not agent._owns_client:
        return None
    if agent.client._daemon_flags() is None:
        return None
    if not (sys.stdin.isatty() and sys.stdout.isatty()):
        return None
    return find_cli_bin()


if __name__ == "__main__":
    sys.exit(main())
