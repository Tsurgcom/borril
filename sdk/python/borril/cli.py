"""The `borril` command-line tool.

Commands:
    borril doctor              Show the effective configuration, without secrets.
    borril run FILE [MESSAGE]  Run one turn of an Agent defined in FILE.
    borril repl FILE           Chat with an Agent defined in FILE.

`borril run --approve` or `--reject REASON` resolves a suspended turn instead
of sending a message. `borril run` exits with a stable status: 0 when the turn
completed, 1 when it failed, 2 on a usage or configuration error, 3 when it is
suspended awaiting approval or input, and 130 when interrupted. `borril doctor`
exits with 1 when a check fails and 0 otherwise.
"""

from __future__ import annotations

import argparse
import asyncio
import dataclasses
import json
import os
import platform
import re
import runpy
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Optional, Sequence, TextIO

from .agent import Agent, Session, _collect, _slugify
from .client import BorrilClient, _find_borrild_bin
from .events import Suspended, TurnFailed, TurnReply
from .repl import _sigint
from .terminal import TerminalPrinter
from .types import (
    BorrilRpcError,
    BorrilSuspendedError,
    BorrilTurnError,
    ResumeDecision,
)
from .wire import PROTOCOL_VERSION

EXIT_COMPLETED = 0
EXIT_FAILED = 1
EXIT_USAGE = 2
EXIT_SUSPENDED = 3
EXIT_INTERRUPTED = 130

_EXIT_HELP = """\
exit status:
  0    the turn completed
  1    the turn failed
  2    usage or configuration error
  3    the turn is suspended awaiting approval or input
  130  interrupted"""

_RANDOM_TEMPLATE_ID = re.compile(r"agent_[0-9a-f]{8}")
_SECRET_NAME = re.compile(
    r"(?:^|_)(?:API_?KEY|KEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIALS?|AUTH)(?:_|$)",
    re.IGNORECASE,
)


class UsageError(SystemExit):
    """A usage or configuration problem, reported with exit status 2.

    Args:
        message: What went wrong and how to fix it.
    """

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


@dataclasses.dataclass
class _Loaded:
    agent: Agent
    name: str
    path: Path


def _find_agent(target: str, name: Optional[str] = None) -> _Loaded:
    path_text, _, attr = target.partition(":")
    if name and attr and name != attr:
        raise UsageError(f"borril: {target} and --agent {name} name different agents")
    attr = attr or name or ""
    path = Path(path_text).resolve()
    if not path.is_file():
        raise UsageError(f"borril: no such file: {path_text}")
    sys.path.insert(0, str(path.parent))
    try:
        namespace = runpy.run_path(str(path), run_name="__borril_repl__")
    except FileNotFoundError as err:
        raise UsageError(f"borril: {path_text} failed to load: {err}") from err
    except Exception as err:
        raise UsageError(
            f"borril: {path_text} failed to load: {type(err).__name__}: {err}"
        ) from err
    if attr:
        found = namespace.get(attr)
        if not isinstance(found, Agent):
            raise UsageError(f"borril: {attr!r} in {path_text} is not an Agent")
        return _Loaded(found, attr, path)
    agents = {k: v for k, v in namespace.items() if isinstance(v, Agent)}
    if len(agents) == 1:
        ((found_name, agent),) = agents.items()
        return _Loaded(agent, found_name, path)
    if not agents:
        raise UsageError(
            f"borril: {path_text} defines no module-level Agent; "
            "create one at the top level, e.g. `agent = Agent(...)`"
        )
    names = ", ".join(sorted(agents))
    raise UsageError(
        f"borril: {path_text} defines several agents ({names}); "
        f"pick one with --agent NAME or {path_text}:<name>"
    )


def _load_agent(target: str) -> Agent:
    return _find_agent(target).agent


def _resolve_db(flag: Optional[str]) -> tuple[Optional[str], str]:
    if flag:
        return flag, "--db"
    env = os.environ.get("BORRIL_DB", "").strip()
    if env:
        return env, "BORRIL_DB"
    return None, "agent"


def _check_db_path(db: str) -> Optional[str]:
    if db == ":memory:":
        return None
    parent = Path(db).expanduser().resolve().parent
    if not parent.is_dir():
        return f"the directory for database {db} does not exist; create {parent}"
    if not os.access(parent, os.W_OK):
        return f"the directory for database {db} is not writable: {parent}"
    return None


def _prepare(
    loaded: _Loaded, *, db: Optional[str], model: Optional[str]
) -> Optional[str]:
    agent = loaded.agent
    if _RANDOM_TEMPLATE_ID.fullmatch(agent.template_id):
        agent.template_id = _slugify(f"{loaded.path.stem}_{loaded.name}")
    if model:
        if "/" not in model:
            raise UsageError(f"borril: --model must be provider/model, got {model!r}")
        agent.model = model
    client = agent.client
    managed = agent._owns_client and client._managed_bin is not None
    resolved, source = _resolve_db(db)
    if resolved is not None and not (managed and client._managed_stdio):
        if source == "--db":
            raise UsageError(
                "borril: --db needs an Agent that starts its own daemon; "
                "this one connects to a running daemon, which owns its database"
            )
        resolved = None
    if resolved is not None:
        problem = _check_db_path(resolved)
        if problem:
            raise UsageError(f"borril: {problem}")
        client._managed_db = resolved
    return client._managed_db if managed else None


def _read_message(message: Optional[str], stdin: TextIO) -> str:
    if message is None:
        if stdin.isatty():
            raise UsageError("borril: no message; pass MESSAGE or pipe it on stdin")
        message = stdin.read()
    if not message.strip():
        raise UsageError("borril: the message is empty")
    return message


def _plain(value: Any) -> Any:
    if value is None:
        return None
    data = dataclasses.asdict(value)
    data.pop("raw", None)
    return data


async def _start(agent: Agent) -> None:
    try:
        await agent.start()
    except BorrilRpcError as err:
        raise UsageError(f"borril: the daemon rejected the agent: {err.message}")
    except (OSError, ConnectionError, RuntimeError) as err:
        raise UsageError(f"borril: could not start borrild: {err}")


async def _pending(session: Session) -> Optional[Suspended]:
    try:
        info = await session.inspect()
    except BorrilRpcError:
        return None
    instance = info.get("instance") if isinstance(info, dict) else None
    pending = instance.get("suspended_interaction") if instance else None
    if not isinstance(pending, dict) or not pending.get("interaction_id"):
        return None
    return Suspended(
        interaction_id=str(pending["interaction_id"]),
        kind=str(pending.get("kind") or ""),
        prompt=str(pending.get("prompt") or ""),
        payload=pending.get("payload"),
        interaction=pending,
        instance_id=session.instance_id,
    )


async def _turn(
    agent: Agent,
    key: str,
    message: Optional[str],
    decision: Optional[ResumeDecision],
    printer: Optional[TerminalPrinter],
) -> TurnReply | TurnFailed | Suspended | None:
    loop = asyncio.get_running_loop()
    session = agent.session(key)
    pending = await _pending(session)
    if decision is not None and pending is None:
        raise UsageError(f"borril: session {key} has nothing awaiting a decision")
    if decision is None and pending is not None:
        if printer is not None:
            printer.handle(pending)
        return pending
    if pending is not None and decision is not None:
        stream = session.resume_stream(pending.interaction_id, decision)
    else:
        stream = session.stream(message)
    if printer is not None:
        printer.start_turn()
    task = asyncio.ensure_future(_collect(stream, printer.handle if printer else None))

    interrupted: list[bool] = []

    def interrupt(*_: Any) -> None:
        interrupted.append(True)
        loop.call_soon_threadsafe(task.cancel)

    with _sigint(interrupt):
        await asyncio.wait({task})
    if interrupted or task.cancelled():
        try:
            await session.cancel()
        except Exception:
            pass
        return None
    exc = task.exception()
    if isinstance(exc, BorrilSuspendedError):
        return exc.suspended
    if isinstance(exc, BorrilTurnError):
        return exc.failed
    if isinstance(exc, ConnectionError):
        return TurnFailed(code="ConnectionLost", detail=str(exc))
    if isinstance(exc, BorrilRpcError):
        return TurnFailed(code="RpcError", detail=exc.message)
    if exc is not None:
        return TurnFailed(code=type(exc).__name__, detail=str(exc))
    return task.result()


async def _run_async(
    agent: Agent,
    key: str,
    message: Optional[str],
    decision: Optional[ResumeDecision],
    printer: Optional[TerminalPrinter],
) -> TurnReply | TurnFailed | Suspended | None:
    try:
        await _start(agent)
        return await _turn(agent, key, message, decision, printer)
    finally:
        try:
            await agent.close()
        except Exception:
            pass


def _cmd_run(args: argparse.Namespace, out: TextIO, err: TextIO) -> int:
    loaded = _find_agent(args.target, args.agent)
    db = _prepare(loaded, db=args.db, model=args.model)
    decision: Optional[ResumeDecision] = None
    message: Optional[str] = None
    if args.approve:
        decision = ResumeDecision.approve()
    elif args.reject is not None:
        decision = ResumeDecision.reject(args.reject or "denied by user")
    if decision is None:
        message = _read_message(args.message, sys.stdin)
    elif args.message is not None:
        raise UsageError("borril: pass either MESSAGE or --approve/--reject")
    agent = loaded.agent
    printer = None
    if not args.json:
        printer = TerminalPrinter(
            out,
            reasoning=not args.no_reasoning,
            tools=not args.no_tools,
            usage=args.usage,
        )
    try:
        outcome = asyncio.run(
            _run_async(agent, args.session, message, decision, printer)
        )
    except KeyboardInterrupt:
        outcome = None

    report: dict[str, Any] = {
        "session": args.session,
        "instance_id": agent.session(args.session).instance_id,
        "template_id": agent.template_id,
        "model": agent.model,
        "db": db,
    }
    if isinstance(outcome, TurnReply):
        code = EXIT_COMPLETED
        report.update(
            status="completed",
            turn_id=outcome.turn_id,
            text=outcome.text,
            output=outcome.output,
            usage=_plain(outcome.usage),
            cost=_plain(outcome.cost),
        )
    elif isinstance(outcome, TurnFailed):
        code = EXIT_FAILED
        report.update(
            status="failed",
            turn_id=outcome.turn_id,
            code=outcome.code,
            detail=outcome.detail,
            usage=_plain(outcome.usage),
            cost=_plain(outcome.cost),
        )
        err.write(f"borril: turn failed ({outcome.code}): {outcome.detail}\n")
    elif isinstance(outcome, Suspended):
        code = EXIT_SUSPENDED
        report.update(
            status="suspended",
            turn_id=outcome.turn_id,
            interaction_id=outcome.interaction_id,
            kind=outcome.kind,
            prompt=outcome.prompt,
            payload=outcome.payload,
        )
        err.write(
            f"borril: turn suspended awaiting {outcome.kind or 'a decision'} "
            f"(interaction {outcome.interaction_id}); "
            "resume it with --approve or --reject REASON\n"
        )
    else:
        code = EXIT_INTERRUPTED
        report.update(status="interrupted")
        if printer is not None:
            printer.end_line()
        err.write("borril: interrupted\n")
    if args.json:
        out.write(json.dumps(report, ensure_ascii=False, default=str) + "\n")
        out.flush()
    return code


def _cmd_repl(args: argparse.Namespace, out: TextIO, err: TextIO) -> int:
    loaded = _find_agent(args.target, args.agent)
    _prepare(loaded, db=args.db, model=args.model)
    loaded.agent.repl(
        session=args.session,
        reasoning=not args.no_reasoning,
        tools=not args.no_tools,
        usage=not args.no_usage,
    )
    return 0


def _sdk_version() -> str:
    try:
        from importlib.metadata import PackageNotFoundError, version
    except ImportError:
        return "unknown"
    try:
        return version("borril")
    except PackageNotFoundError:
        return "unknown (not installed)"


def _locate_borrild() -> tuple[Optional[Path], str, Optional[str]]:
    env = os.environ.get("BORRILD_BIN")
    try:
        path = _find_borrild_bin()
    except FileNotFoundError:
        return (
            None,
            "not found",
            "install borrild and put it on PATH, set BORRILD_BIN, or run "
            "`cargo build --bin borrild` in the Borril repository",
        )
    if env:
        source = "BORRILD_BIN"
    elif shutil.which("borrild") == str(path):
        source = "PATH"
    else:
        source = "repository target directory"
    if not path.is_file():
        return path, source, f"{source} points to {path}, which does not exist"
    if not os.access(path, os.X_OK):
        return path, source, f"{path} is not executable; run `chmod +x {path}`"
    return path, source, None


def _env_set(name: str) -> bool:
    return bool(os.environ.get(name, "").strip())


def _probe_bwrap() -> tuple[dict[str, Any], Optional[str]]:
    info: dict[str, Any] = {"path": None, "version": None, "usable": False}
    if not sys.platform.startswith("linux"):
        return info, "the sandbox plugin needs Linux with bubblewrap"
    found = shutil.which("bwrap")
    if found is None:
        return info, (
            "bubblewrap (bwrap) is not installed; the sandbox plugin needs it: "
            "install the `bubblewrap` package"
        )
    info["path"] = found
    try:
        ver = subprocess.run(
            [found, "--version"], capture_output=True, text=True, timeout=5
        )
        info["version"] = ver.stdout.strip().removeprefix("bubblewrap ").strip()
        probe = subprocess.run(
            [found, "--ro-bind", "/", "/", "--dev", "/dev", "--unshare-all", "true"],
            capture_output=True,
            text=True,
            timeout=5,
        )
    except (OSError, subprocess.TimeoutExpired) as err:
        return info, f"bwrap at {found} could not run: {err}"
    if probe.returncode != 0:
        return info, (
            f"bwrap at {found} cannot create a sandbox here; check that "
            "unprivileged user namespaces are enabled"
        )
    info["usable"] = True
    return info, None


async def _probe_daemon(path: Path) -> dict[str, Any]:
    client = BorrilClient.local(
        db=":memory:", borrild_bin=path, host_id="borril-doctor", rpc_timeout=15.0
    )
    try:
        hello = await client.connect()
        stats = await client.daemon_stats()
        registry = await client.registry_list(include=["providers", "catalog"])
    finally:
        await client.close()
    return {"hello": hello, "stats": stats, "registry": registry}


def _secret_values() -> list[str]:
    return sorted(
        {
            value.strip()
            for name, value in os.environ.items()
            if _SECRET_NAME.search(name) and len(value.strip()) >= 8
        },
        key=len,
        reverse=True,
    )


def _redact(value: Any, secrets: Sequence[str]) -> Any:
    if isinstance(value, str):
        for secret in secrets:
            value = value.replace(secret, "***")
        return value
    if isinstance(value, dict):
        return {k: _redact(v, secrets) for k, v in value.items()}
    if isinstance(value, list):
        return [_redact(v, secrets) for v in value]
    return value


def _doctor_report(db_flag: Optional[str]) -> dict[str, Any]:
    checks: list[dict[str, str]] = []

    def check(name: str, status: str, detail: str) -> None:
        checks.append({"name": name, "status": status, "detail": detail})

    report: dict[str, Any] = {
        "sdk": {"version": _sdk_version(), "protocol_version": PROTOCOL_VERSION},
        "python": {
            "version": platform.python_version(),
            "executable": sys.executable,
        },
    }
    if sys.version_info < (3, 10):
        check("python", "fail", "Borril needs Python 3.10 or newer")

    path, source, problem = _locate_borrild()
    report["borrild"] = {
        "path": str(path) if path else None,
        "source": source,
        "version": None,
        "protocol_version": None,
    }
    report["daemon"] = None
    report["providers"] = []
    if problem:
        check("borrild", "fail", problem)
    else:
        assert path is not None
        try:
            probe = asyncio.run(_probe_daemon(path))
        except Exception as err:
            check(
                "daemon",
                "fail",
                f"borrild at {path} did not start or answer: "
                f"{type(err).__name__}: {err}; run `{path} --help` to check it",
            )
        else:
            hello, stats, registry = probe["hello"], probe["stats"], probe["registry"]
            report["borrild"]["version"] = stats.get("version")
            report["borrild"]["protocol_version"] = hello.get(
                "server_protocol_version", stats.get("protocol_version")
            )
            negotiated = hello.get("protocol_version")
            report["daemon"] = {
                "status": stats.get("status"),
                "negotiated_protocol_version": negotiated,
            }
            if negotiated != PROTOCOL_VERSION:
                check(
                    "protocol",
                    "warn",
                    f"borrild speaks protocol {report['borrild']['protocol_version']} "
                    f"and the SDK {PROTOCOL_VERSION}; they agreed on {negotiated}, "
                    "so newer features are unavailable. Install matching versions",
                )
            catalog = registry.get("catalog")
            if catalog is None:
                check(
                    "catalog",
                    "warn",
                    "this borrild does not list its model catalog; upgrade it",
                )
                catalog = [
                    {"id": p.get("id"), "registered": True}
                    for p in registry.get("providers") or []
                ]
            for entry in catalog:
                report["providers"].append(
                    {
                        "id": entry.get("id"),
                        "name": entry.get("name"),
                        "api": entry.get("api"),
                        "models": entry.get("models"),
                        "registered": bool(entry.get("registered")),
                        "api_key_env": {
                            n: _env_set(n) for n in entry.get("api_key_env") or []
                        },
                        "base_url_env": {
                            n: _env_set(n) for n in entry.get("base_url_env") or []
                        },
                    }
                )
            if not any(p["registered"] for p in report["providers"]):
                names = [
                    n for p in report["providers"] for n in list(p["api_key_env"])[:1]
                ]
                hint = ", ".join(names[:3]) or "a provider's API key"
                check(
                    "providers",
                    "warn",
                    f"no model provider has credentials; set {hint}, or point "
                    "an Agent at its own provider with ProviderSpec",
                )

    db, db_source = _resolve_db(db_flag)
    report["db"] = {"path": db, "source": db_source}
    db_problem = _check_db_path(db) if db else None
    if db_problem:
        check("db", "fail", db_problem)

    sandbox, sandbox_problem = _probe_bwrap()
    report["sandbox"] = sandbox
    if sandbox_problem:
        check("sandbox", "warn", sandbox_problem)

    report["checks"] = checks
    report["ok"] = not any(c["status"] == "fail" for c in checks)
    return report


def _format_doctor(report: dict[str, Any]) -> str:
    lines = ["borril doctor", ""]
    sdk = report["sdk"]
    lines.append(f"  sdk       {sdk['version']} (protocol {sdk['protocol_version']})")
    py = report["python"]
    lines.append(f"  python    {py['version']} ({py['executable']})")
    bd = report["borrild"]
    where = bd["path"] or "not found"
    lines.append(f"  borrild   {where} (via {bd['source']})")
    if bd["version"]:
        lines.append(f"  daemon    {bd['version']} (protocol {bd['protocol_version']})")
    db = report["db"]
    if db["path"]:
        lines.append(f"  db        {db['path']} (from {db['source']})")
    else:
        lines.append(
            "  db        the Agent's own (default :memory:, which keeps nothing); "
            "set --db or BORRIL_DB to keep sessions"
        )
    sb = report["sandbox"]
    if sb["usable"]:
        lines.append(f"  sandbox   bwrap {sb['version']} at {sb['path']}")
    elif sb["path"]:
        lines.append(f"  sandbox   bwrap at {sb['path']} (not usable)")
    else:
        lines.append("  sandbox   bwrap not found")
    if report["providers"]:
        lines += ["", "providers"]
        width = max(len(str(p["id"])) for p in report["providers"])
        for p in report["providers"]:
            state = "ready" if p["registered"] else "off"
            env = [
                f"{n}={'set' if v else 'unset'}"
                for n, v in {**p["api_key_env"], **p["base_url_env"]}.items()
            ]
            lines.append(f"  {str(p['id']).ljust(width)}  {state:<5}  {' '.join(env)}")
    if report["checks"]:
        lines += ["", "problems"]
        for c in report["checks"]:
            lines.append(f"  {c['status']:<4}  {c['name']}: {c['detail']}")
    lines += ["", "ok" if report["ok"] else "some checks failed"]
    return "\n".join(lines) + "\n"


def _cmd_doctor(args: argparse.Namespace, out: TextIO, err: TextIO) -> int:
    report = _redact(_doctor_report(args.db), _secret_values())
    if args.json:
        text = json.dumps(report, ensure_ascii=False, indent=2) + "\n"
    else:
        text = _format_doctor(report)
    out.write(text)
    out.flush()
    return 0 if report["ok"] else 1


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="borril", description="Run and inspect Borril agents."
    )
    commands = parser.add_subparsers(dest="command", required=True)

    doctor = commands.add_parser(
        "doctor",
        help="show the effective configuration, without secrets",
        description="Show the effective configuration, without secrets. "
        "Exits with 1 when a check fails.",
    )
    doctor.add_argument("--db", help="database path to check (default: $BORRIL_DB)")
    doctor.add_argument("--json", action="store_true", help="print JSON")

    run = commands.add_parser(
        "run",
        help="run one turn of an Agent defined in a Python file",
        description="Run one turn of an Agent defined in a Python file and "
        "stream it to the terminal. The same --session and --db continue the "
        "same conversation across runs.",
        epilog=_EXIT_HELP,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    run.add_argument("target", help="path/to/file.py or path/to/file.py:agent")
    run.add_argument("message", nargs="?", help="the message (default: read stdin)")
    _agent_options(run)
    run.add_argument(
        "--session", default="default", help="durable session key (default: default)"
    )
    decide = run.add_mutually_exclusive_group()
    decide.add_argument(
        "--approve",
        action="store_true",
        help="approve the session's suspended tool call instead of sending a message",
    )
    decide.add_argument(
        "--reject",
        metavar="REASON",
        help="reject the session's suspended tool call, telling the model why",
    )
    run.add_argument("--json", action="store_true", help="print the result as JSON")
    run.add_argument("--no-reasoning", action="store_true", help="hide reasoning")
    run.add_argument("--no-tools", action="store_true", help="hide tool calls")
    run.add_argument("--usage", action="store_true", help="show tokens and cost")

    repl = commands.add_parser(
        "repl", help="chat with an Agent defined in a Python file"
    )
    repl.add_argument("target", help="path/to/file.py or path/to/file.py:agent")
    _agent_options(repl)
    repl.add_argument("--session", help="session key to use (default: a fresh one)")
    repl.add_argument("--no-reasoning", action="store_true", help="hide reasoning")
    repl.add_argument("--no-tools", action="store_true", help="hide tool calls")
    repl.add_argument("--no-usage", action="store_true", help="hide per-turn usage")
    return parser


def _agent_options(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--agent", help="name of the Agent variable in the file")
    parser.add_argument(
        "--db", help="SQLite database path (default: $BORRIL_DB, else the Agent's)"
    )
    parser.add_argument(
        "--model", help="model as provider/model, overriding the Agent's"
    )


def main(argv: Optional[Sequence[str]] = None) -> int:
    """Runs the `borril` command line.

    Args:
        argv: Arguments without the program name. Defaults to `sys.argv[1:]`.

    Returns:
        The exit status: for `run`, 0 completed, 1 failed, 2 usage or
        configuration error, 3 suspended and 130 interrupted; for `doctor`,
        1 when a check fails.
    """
    args = _parser().parse_args(argv)
    handlers = {"doctor": _cmd_doctor, "run": _cmd_run, "repl": _cmd_repl}
    try:
        return handlers[args.command](args, sys.stdout, sys.stderr)
    except UsageError as err:
        sys.stderr.write(err.message + "\n")
        return EXIT_USAGE
    except KeyboardInterrupt:
        return EXIT_INTERRUPTED
