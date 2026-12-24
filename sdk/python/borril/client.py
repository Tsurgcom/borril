from __future__ import annotations

import asyncio
import contextlib
import contextvars
import inspect
import ipaddress
import json
import logging
import os
import re
import shutil
import signal
import socket
import ssl
import stat
import struct
import sys
import sysconfig
import unicodedata
import uuid
from collections import deque
from dataclasses import dataclass, field
from datetime import datetime
from functools import partial
from pathlib import Path
from typing import (
    Any,
    AsyncGenerator,
    Awaitable,
    Callable,
    Iterator,
    Mapping,
    Optional,
    Sequence,
    Union,
    cast,
)

from .client_tokens import (
    ClientDetail,
    ClientPermission,
    ClientToken,
    ClientTokenInfo,
    client_token_params,
)
from .commands import HANDLER_TOOL_PREFIX, Command, CommandInfo, CommandResult
from .dialogs import Confirmation
from .limits import (
    Limit,
    MoneyLimit,
    Profile,
    limit_to_wire,
    usd_to_wire,
    wrap_up_to_wire,
)
from .plugins import McpServer, Plugin, WasmPlugin, reload_entry
from .proactive import ProactiveEvent
from .prompts import PromptChoice, prompt_to_wire
from .replies import Reply
from .sandbox import Sandbox
from .schedules import Interval, Schedule, schedule_timing
from .skills import Skill
from .subagents import Subagent, SubagentResult
from .timekeeping import TimeSettings
from .tools import Tool, ToolArgumentError, tool
from .types import (
    BorrilConnectionLost,
    BorrilEvent,
    BorrilProtocolError,
    BorrilRpcError,
    CancelResult,
    CompactionReport,
    ContentPart,
    DailySpend,
    EventPage,
    EventRecord,
    GateContext,
    GateResult,
    HistoryPage,
    InstanceInspection,
    InstanceState,
    ModelPricing,
    NotebookConfig,
    NotebookDoc,
    NotebookEntry,
    NotebookUsage,
    PermissionMode,
    ProviderSpec,
    ReasoningEffort,
    ResumeDecision,
    ResumeResult,
    RuleScope,
    ScopedRule,
    StreamMode,
    SuspendResult,
    Template,
    ToolContext,
    ToolResult,
    WatchEvent,
    rpc_error,
)
from .wire import (
    CURSOR_EXPIRED_CODE,
    CURSOR_INVALID_CODE,
    MAX_PRINCIPAL_CHARS,
    MIN_PROTOCOL_VERSION,
    OVERLOADED_CODE,
    PROTOCOL_VERSION,
    RPC_INTERNAL_ERROR,
    RPC_METHOD_NOT_FOUND,
    RPC_SERVER_ERROR,
    FrameReader,
    write_frame,
)

VALID_HOOK_NAMES: frozenset[str] = frozenset(
    {
        "before_provider_request",
        "before_tool",
        "after_tool",
        "on_yield",
        "before_compact",
        "after_compact",
    }
)

_logger = logging.getLogger("borril")
_MAX_UNCLAIMED_PROACTIVE = 1000
_daemon_logger = logging.getLogger("borril.daemon")

_DAEMON_LOG_LEVELS: dict[str, int] = {
    "TRACE": logging.DEBUG - 5,
    "DEBUG": logging.DEBUG,
    "INFO": logging.INFO,
    "WARN": logging.WARNING,
    "ERROR": logging.ERROR,
}


def _parse_daemon_log_line(line: str) -> tuple[int, str, dict[str, Any]]:
    try:
        entry = json.loads(line)
    except ValueError:
        entry = None
    if not isinstance(entry, dict) or not isinstance(entry.get("fields"), dict):
        return logging.WARNING, line, {}
    fields = dict(entry["fields"])
    message = str(fields.pop("message", ""))
    target = str(entry.get("target", ""))
    level = _DAEMON_LOG_LEVELS.get(str(entry.get("level", "")).upper(), logging.WARNING)
    text = f"{target}: {message}" if target else message
    if fields:
        text += " " + " ".join(f"{key}={value}" for key, value in fields.items())
    return level, text, {"borril_target": target, "borril_fields": fields}


ProactiveCallback = Callable[[ProactiveEvent], Any]
ReplyCallback = Callable[[Reply], Any]
_REPLY_METHODS = frozenset(
    {
        "proactive.turn_finished",
        "proactive.turn_suspended",
        "schedule.turn_finished",
        "schedule.turn_suspended",
    }
)

_EPHEMERAL_EVENT_TYPES: frozenset[str] = frozenset(
    {"stream.delta", "stream.reasoning_delta", "tool.args_delta", "tool.progress"}
)
_EVENT_BURST = 8
_LATE_EVENT_GRACE = 1.0
_MAX_CACHED_TOOL_ARGS = 512


@dataclass
class _SubscriberSlot:
    queue: asyncio.Queue[BorrilEvent | _StreamClosed]
    turn_id: Optional[str] = None
    subscribe_deltas: bool = True
    until_terminal: bool = False
    after_seq: int = 0
    subscription_id: Optional[str] = None
    limit: int = 0
    snapshot: bool = False
    dropped_ephemeral: int = 0
    held: Optional[list[BorrilEvent]] = None
    stream_id: str = field(default_factory=lambda: uuid.uuid4().hex)


@dataclass
class _WatchSlot:
    queue: asyncio.Queue[Any]
    watch_id: Optional[str] = None


@dataclass(frozen=True)
class _StreamClosed:
    error: Optional[BaseException] = None


def _snapshot_event(instance_id: str, reply: dict[str, Any]) -> BorrilEvent:
    active = reply.get("active_turn") or {}
    return BorrilEvent(
        type="instance.subscribed",
        instance_id=instance_id,
        turn_id=str(active.get("turn_id") or ""),
        data=dict(reply),
    )


def _already_shown(event: BorrilEvent, snapshot: BorrilEvent) -> bool:
    active = snapshot.data.get("active_turn") or {}
    shown_seq = int(active.get("stream_seq") or 0)
    return (
        shown_seq > 0
        and event.type == "stream.delta"
        and event.turn_id == snapshot.turn_id
        and int(event.data.get("stream_seq") or 0) <= shown_seq
    )


def _reconnect_gap(
    instance_id: str, slot: _SubscriberSlot, reply: dict[str, Any]
) -> Optional[BorrilEvent]:
    running = str(reply.get("active_turn_id") or "")
    if (
        not running
        or not slot.subscribe_deltas
        or (slot.turn_id and slot.turn_id != running)
    ):
        return None
    return BorrilEvent(
        type="stream.gap",
        instance_id=instance_id,
        turn_id=running,
        data={
            "instance_id": instance_id,
            "turn_id": running,
            "kind": "reconnected",
            "skipped": 0,
            "durable": False,
        },
    )


def _default_socket_path() -> str:

    if env := os.environ.get("BORRIL_SOCKET"):
        if env.strip():
            return env
    if xdg := os.environ.get("XDG_RUNTIME_DIR"):
        if xdg.strip():
            return os.path.join(xdg, "borril.sock")
    if hasattr(os, "geteuid"):
        euid = os.geteuid()
        run_user = Path(f"/run/user/{euid}")
        try:
            st = run_user.stat()
            if stat.S_ISDIR(st.st_mode) and st.st_uid == euid:
                return str(run_user / "borril.sock")
        except OSError:
            pass
        if sys.platform == "darwin":
            return f"/tmp/borril-{euid}/borril.sock"
    raise RuntimeError(
        "No UDS socket path available (BORRIL_SOCKET and XDG_RUNTIME_DIR are unset). "
        "Use BorrilClient.local() / Agent(...) for embedded --stdio mode, or pass socket= explicitly."
    )


_AUTH_TOKEN_ENV = "BORRIL_AUTH_TOKEN"
_TCP_KEEPALIVE_SECS = 30
_TCP_KEEPALIVE_INTERVAL_SECS = 10


@dataclass(frozen=True)
class _TcpTarget:
    host: str
    port: int
    tls: bool


def _is_loopback(host: str) -> bool:
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def _parse_tcp_address(address: str) -> _TcpTarget:
    tls = True
    rest = address.strip()
    if rest.startswith("tls://"):
        rest = rest[len("tls://") :]
    elif rest.startswith("tcp://"):
        rest = rest[len("tcp://") :]
        tls = False
    elif "://" in rest:
        raise ValueError(
            f"address {address!r} must be HOST:PORT, tls://HOST:PORT or tcp://HOST:PORT"
        )
    host, sep, port_text = rest.rpartition(":")
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    if not sep or not host or not port_text.isdigit() or not 0 < int(port_text) < 65536:
        raise ValueError(
            f"address {address!r} needs a host and a port, such as borrild:7443"
        )
    if not tls and not _is_loopback(host):
        raise ValueError(
            f"address {address!r}: plaintext tcp:// is allowed only to a loopback address; "
            "use tls://"
        )
    return _TcpTarget(host=host, port=int(port_text), tls=tls)


def _tune_tcp_socket(sock: Any) -> None:
    if sock is None:
        return
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
        if hasattr(socket, "TCP_KEEPIDLE"):
            sock.setsockopt(
                socket.IPPROTO_TCP, socket.TCP_KEEPIDLE, _TCP_KEEPALIVE_SECS
            )
        if hasattr(socket, "TCP_KEEPINTVL"):
            sock.setsockopt(
                socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, _TCP_KEEPALIVE_INTERVAL_SECS
            )
    except OSError:
        pass


def attach_socket_path(db_path: str | Path) -> str:
    """Returns the attach socket of the process that holds a SQLite database.

    The socket lives in `$XDG_RUNTIME_DIR/borril`, else in `/tmp/borril-UID`, and is
    named after a hash of the database's canonical path, the same way `borrild` and the
    `borril` CLI name it.

    Args:
        db_path: The database file.

    Returns:
        The socket's path.

    Raises:
        FileNotFoundError: The database does not exist.
    """
    import hashlib

    canonical = os.path.realpath(os.fspath(db_path))
    if not os.path.exists(canonical):
        raise FileNotFoundError(canonical)
    digest = hashlib.sha256(os.fsencode(canonical)).digest()[:8].hex()
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if runtime:
        directory = os.path.join(runtime, "borril")
    else:
        directory = f"/tmp/borril-{os.geteuid()}"
    return os.path.join(directory, f"attach-{digest}.sock")


def attach(
    db_path: str | Path,
    *,
    read_only: bool = False,
    label: Optional[str] = None,
    rpc_timeout: float = 30.0,
) -> "BorrilClient":
    """Returns a client of the process that holds a SQLite database, such as a running app or `borril repl`.

    The client joins that process's agents: it can send and steer messages, answer
    approvals, undo and redo, switch models and follow every event with
    `BorrilClient.watch`, but never register tools, templates or plugins. Connect
    it with `async with`.

    Args:
        db_path: The database the other process holds.
        read_only: Join as an observer that reads state and events and changes nothing.
        label: The name other terminals see when this client answers an approval.
        rpc_timeout: Seconds to wait for each reply.

    Returns:
        A client that is not connected yet.

    Raises:
        FileNotFoundError: The database does not exist.
    """
    return BorrilClient(
        socket=attach_socket_path(db_path),
        host_id=f"attach-{os.getpid()}",
        role="observer" if read_only else "client",
        label=label,
        rpc_timeout=rpc_timeout,
    )


def _verify_socket_owner(socket_path: str, trusted_uid: Optional[int] = None) -> None:
    if not hasattr(os, "geteuid"):
        return
    try:
        st = os.stat(socket_path)
    except OSError:
        return
    euid = os.geteuid() if trusted_uid is None else trusted_uid
    if st.st_uid != euid:
        raise PermissionError(
            f"Refusing to connect to UDS socket '{socket_path}' owned by uid {st.st_uid} (expected {euid})"
        )


_SOL_LOCAL = 0
_LOCAL_PEERCRED = 1
_XUCRED = struct.Struct("=IIh")
_XUCRED_SIZE = 76


def _peer_uid(sock: Any) -> Optional[int]:
    peercred = getattr(socket, "SO_PEERCRED", None)
    if peercred is not None:
        creds = sock.getsockopt(socket.SOL_SOCKET, peercred, struct.calcsize("3i"))
        _pid, uid, _gid = struct.unpack("3i", creds)
        return int(uid)
    if sys.platform == "darwin":
        creds = sock.getsockopt(_SOL_LOCAL, _LOCAL_PEERCRED, _XUCRED_SIZE)
        version, uid, _ngroups = _XUCRED.unpack_from(creds)
        if version != 0:
            raise PermissionError(f"unknown peer credential version {version}")
        return int(uid)
    return None


def _verify_peer_uid(
    sock: Any, socket_path: str, trusted_uid: Optional[int] = None
) -> None:
    if sock is None or not hasattr(os, "geteuid"):
        return
    uid = _peer_uid(sock)
    if uid is None:
        return
    euid = os.geteuid() if trusted_uid is None else trusted_uid
    if uid != euid:
        raise PermissionError(
            f"Refusing the process on UDS socket '{socket_path}': it runs as uid {uid} (expected {euid})"
        )


def _route_turn_events(
    params: dict[str, Any], stream_id: Optional[str], deliver: Optional[str]
) -> None:
    if stream_id is not None:
        params["stream_id"] = stream_id
    if deliver is not None:
        params["deliver"] = deliver
    elif stream_id is not None:
        params["deliver"] = "caller"


def _daemon_args(
    sandbox: Optional[Sandbox],
    extra: Sequence[str],
    coding_secret_paths: Sequence[str] = (),
) -> list[str]:
    if sandbox is not None and not isinstance(sandbox, Sandbox):
        raise TypeError("sandbox must be a borril.Sandbox")
    if isinstance(extra, (str, bytes)) or not all(isinstance(a, str) for a in extra):
        raise TypeError("daemon_args must be a sequence of strings")
    if isinstance(coding_secret_paths, (str, bytes)) or not all(
        isinstance(p, str) for p in coding_secret_paths
    ):
        raise TypeError("coding_secret_paths must be a sequence of strings")
    if any(not p.strip() for p in coding_secret_paths):
        raise ValueError("coding_secret_paths must not hold an empty pattern")
    args = sandbox.to_args() if sandbox is not None else []
    for pattern in coding_secret_paths:
        args.extend(["--coding-secret-path", pattern])
    return [*args, *extra]


BUNDLED_BORRILD = Path(__file__).resolve().parent / "_bin" / "borrild"


def _sdk_version() -> str:
    import importlib.metadata

    try:
        return importlib.metadata.version("borril")
    except importlib.metadata.PackageNotFoundError:
        return "unknown"


def _cli_hint(path: str) -> bool:
    return os.environ.get("BORRIL_CLI_BORRILD") == path


def _find_borrild_bin(explicit: Optional[str | Path] = None) -> Path:
    if explicit is not None:
        return Path(explicit)
    env = os.environ.get("BORRILD_BIN")
    if env and not _cli_hint(env):
        return Path(env)
    if BUNDLED_BORRILD.is_file():
        return BUNDLED_BORRILD
    if env:
        return Path(env)
    if found := shutil.which("borrild"):
        return Path(found)

    borril_root = Path(__file__).resolve().parents[3]
    for profile in ("release", "debug"):
        cand = borril_root / "target" / profile / "borrild"
        if cand.exists():
            return cand
    raise FileNotFoundError(
        "this borril package has no bundled `borrild` (no wheel is built for this "
        "platform, or it was installed from source) and none is on PATH; install the "
        f"daemon with `curl -fsSL https://borril.com/install.sh | sh -s -- --release "
        f"v{_sdk_version()}`, or set BORRILD_BIN"
    )


def _callback_failure(exc: BaseException) -> str:
    if isinstance(exc, SystemExit):
        return f"exited with status {exc.code}"
    return f"{type(exc).__name__}: {exc}" if str(exc) else type(exc).__name__


async def _call_handler(handler: Callable[..., Any], *args: Any) -> Any:
    def call() -> Any:
        try:
            return handler(*args)
        except StopIteration as exc:
            raise RuntimeError("callback raised StopIteration") from exc

    if inspect.iscoroutinefunction(handler):
        return await handler(*args)
    result = await asyncio.to_thread(call)
    return await result if inspect.isawaitable(result) else result


def _normalize_tool(tool_or_fn: Tool | Callable[..., Any]) -> Tool:
    return tool_or_fn if isinstance(tool_or_fn, Tool) else Tool(tool_or_fn)


class ToolGroup:
    """Tools registered under a shared name prefix.

    Created with `BorrilClient.tool_group(prefix)`. Each tool is named
    `<prefix>_<name>`, and the group can be listed in a template's
    `allowed_tools` to allow all of its tools.

    Attributes:
        prefix: The name prefix, without a trailing separator.
        tool_names: Full names of the tools registered so far.
    """

    def __init__(self, client: "BorrilClient", prefix: str) -> None:
        self._client = client
        self.prefix = prefix.strip().rstrip("_.")
        self.tool_names: list[str] = []

    def tool(
        self,
        fn: Optional[Callable[..., Any]] = None,
        *,
        name: Optional[str] = None,
        **options: Any,
    ) -> Any:
        """Registers a tool whose name is prefixed with the group's prefix.

        Args:
            fn: The function, when used as a bare `@group.tool`.
            name: Name after the prefix. Defaults to the function name.
            **options: Other keyword options of `Tool`.

        Returns:
            The `Tool`, or a decorator that makes one.
        """

        def decorator(target: Callable[..., Any]) -> Tool:
            full_name = f"{self.prefix}_{name or target.__name__}"
            registered = self._client.tool(target, name=full_name, **options)
            if full_name not in self.tool_names:
                self.tool_names.append(full_name)
            return registered

        return decorator(fn) if fn is not None else decorator


_PRINCIPAL: contextvars.ContextVar[Optional[str]] = contextvars.ContextVar(
    "borril_principal", default=None
)
_BYPASS_RPC_SEM: contextvars.ContextVar[bool] = contextvars.ContextVar(
    "borril_bypass_rpc_sem", default=False
)
_CALLBACK: contextvars.ContextVar[
    Optional[tuple["BorrilClient", "asyncio.Task[Any]"]]
] = contextvars.ContextVar("borril_callback", default=None)

_DEFAULT_OVERLOAD_RETRY_MS = 100
_MAX_OVERLOAD_RETRY_MS = 5_000
_MAX_OVERLOAD_RETRIES = 8


def _overload_retry_delay(err: BorrilRpcError, attempt: int) -> float:
    raw = err.data.get("retry_after_ms") if isinstance(err.data, dict) else None
    if isinstance(raw, (int, float)) and not isinstance(raw, bool) and raw > 0:
        base_ms = float(raw)
    else:
        base_ms = float(_DEFAULT_OVERLOAD_RETRY_MS)
    scaled_ms = min(base_ms * (1.5**attempt), float(_MAX_OVERLOAD_RETRY_MS))
    return max(scaled_ms, 1.0) / 1000.0


class _ActingAs:
    def __init__(self, client: "BorrilClient", principal: str) -> None:
        self._client = client
        self._principal = principal

    def __getattr__(self, name: str) -> Any:
        target = getattr(self._client, name)
        principal = self._principal
        if inspect.iscoroutinefunction(target):

            async def call(*args: Any, **kwargs: Any) -> Any:
                token = _PRINCIPAL.set(principal)
                try:
                    return await target(*args, **kwargs)
                finally:
                    _PRINCIPAL.reset(token)

            return call
        if inspect.isasyncgenfunction(target):

            async def stream(*args: Any, **kwargs: Any) -> AsyncGenerator[Any, None]:
                context = contextvars.copy_context()
                context.run(_PRINCIPAL.set, principal)
                items = target(*args, **kwargs)
                try:
                    while True:
                        try:
                            item = await context.run(
                                asyncio.ensure_future, _next_item(items)
                            )
                        except StopAsyncIteration:
                            return
                        yield item
                finally:
                    await context.run(asyncio.ensure_future, items.aclose())

            return stream
        return target


async def _next_item(items: AsyncGenerator[Any, None]) -> Any:
    return await items.__anext__()


class _Unsent(Exception):
    def __init__(self, lost: BorrilConnectionLost) -> None:
        super().__init__(str(lost))
        self.lost = lost


SESSION_GRANT_AND_UTILITY_PROTOCOL = "0.17"
COMPACT_AT_PROTOCOL = "0.18"
TOOL_RECEIPT_PROTOCOL = "0.19"
CLIENT_TOKEN_PROTOCOL = "0.19"
_NOT_GIVEN: Any = object()


def _fit_compaction(budget: dict[str, Any], version: Optional[str]) -> dict[str, Any]:
    if (
        "compact_at_tokens" not in budget
        or version is None
        or _protocol_tuple(version) >= _protocol_tuple(COMPACT_AT_PROTOCOL)
    ):
        return budget
    older = {k: v for k, v in budget.items() if k != "compact_at_tokens"}
    compact_at = budget["compact_at_tokens"]
    if compact_at is not None:
        window = older.get("max_context_tokens") or compact_at
        older["max_context_tokens"] = min(window, compact_at)
    return older


def _protocol_tuple(version: str) -> tuple[int, ...]:
    try:
        return tuple(int(part) for part in version.split("."))
    except ValueError:
        return (0,)


class BorrilClient:
    """A connection to a `borrild` daemon.

    Most applications use `Agent`, which starts or shares a client and
    registers its agent. Use `BorrilClient` directly to register providers,
    templates, tools, gates and hooks, dispatch turns, subscribe to events
    and inspect what the daemon stores. Create one with
    `BorrilClient.local()` for a private daemon, `BorrilClient.connect_uds()`
    or `attach()` for a running one, or construct it with a socket path, then
    connect with `async with` or `await connect()`.

    Examples:
        ```python
        async with BorrilClient.local() as client:
            stats = await client.daemon_stats()
        ```
    """

    def __init__(
        self,
        socket: Optional[str] = None,
        *,
        host_id: str = "borril-py",
        role: Optional[str] = None,
        takeover: bool = False,
        ordered_requests: bool = False,
        opt_out_notifications: Optional[list[str]] = None,
        rpc_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        stream_queue_size: int = 512,
        auto_reconnect: bool = False,
        max_reconnect_attempts: Optional[int] = None,
        reconnect_timeout: float = 30.0,
        label: Optional[str] = None,
        trusted_daemon_uid: Optional[int] = None,
        scope: Optional[Mapping[str, Any]] = None,
        address: Optional[str] = None,
        auth_token: Optional[str] = None,
        tls_ca_file: Optional[str | Path] = None,
        tls_server_name: Optional[str] = None,
        pool: Optional[str] = None,
    ) -> None:
        """Creates a client that is not connected yet.

        Args:
            socket: Path of the daemon's Unix socket. `None` uses
                `BORRIL_SOCKET`, then `$XDG_RUNTIME_DIR/borril.sock`, then
                `/run/user/<uid>/borril.sock`, and on macOS
                `/tmp/borril-<uid>/borril.sock`, when the client connects.
                Ignored when `address` is given.
            host_id: Name the client gives the daemon.
            role: `"host"`, `"client"` or `"observer"`. `None` picks `"host"`
                when the client started its own daemon or when tools,
                templates, hooks or other definitions were added to it, else
                `"observer"`.
            takeover: Join as a host alongside an active host connection
                instead of failing the handshake. This connection becomes the
                default host for callbacks; the earlier host keeps its role and
                its registrations until it disconnects. With `pool`, the
                definitions this connection registers replace the pool's, for
                a rolling deploy; only the first connection takes over, and
                reconnects join the pool as it then is.
            ordered_requests: Handle daemon requests one at a time, in order.
            opt_out_notifications: Notification names sent to the daemon in
                the handshake as ones this client does not want.
            rpc_timeout: Seconds to wait for each daemon reply before raising
                `TimeoutError`.
            stream_idle_timeout: Seconds a turn stream may stay silent before
                the client checks whether its turn is still running or queued.
            stream_queue_size: Number of queued events past which a slow
                subscriber skips text and argument deltas and tool progress,
                reported by a `Gap`. Other events are always queued. Values
                below 16 are raised to 16.
            auto_reconnect: Reconnect after a lost socket. A host, or a client
                with subscribers or callbacks, reconnects at once; any other
                client reconnects on its next request. A host registers its
                definitions again on the new connection. Requests made
                meanwhile wait for it; when the connection cannot be restored,
                they raise `BorrilConnectionLost`.
            max_reconnect_attempts: Most connection attempts per reconnect, or
                `None` to keep trying until `reconnect_timeout`. Values below 1
                are raised to 1.
            reconnect_timeout: Seconds one reconnect keeps trying.
            label: The name other terminals see when this client answers an
                approval.
            trusted_daemon_uid: The uid the socket and the daemon process must
                belong to, for a daemon that runs as another user and lets
                this one connect with `--allow-uid`. `None` trusts only the
                current effective uid.
            scope: The sessions this connection may reach, `{"keys": [...]}`
                or `{"key_prefix": "..."}`. The daemon refuses requests that
                name a session outside it, and the client refuses to connect
                when the daemon does not confirm it. `None` reaches every
                user's sessions.
            address: Connect over TCP to a daemon started with `--listen`,
                as `HOST:PORT` or `tls://HOST:PORT` for TLS, or
                `tcp://HOST:PORT` for plaintext to a loopback address only.
            auth_token: The token the daemon's TCP listener checks. `None`
                reads `BORRIL_AUTH_TOKEN`.
            tls_ca_file: PEM file of the certificate authority that signed
                the daemon's certificate. `None` trusts the system's
                authorities.
            tls_server_name: The name the daemon's certificate must carry.
                `None` uses the host of `address`.
            pool: Join the host pool of this name as a host, beside the
                other worker processes of the same app. The daemon sends each
                tool call, gate, hook and reply callback to one live member,
                the one with the fewest calls in flight, and refuses a member
                whose tools, agents or hooks differ from the pool's. The pool
                name is the connection's host name.

        Raises:
            ValueError: `address` is not `HOST:PORT`, asks for plaintext to an
                address that is not loopback, or `pool` is empty or given with
                a role other than `"host"`.
        """
        if pool is not None:
            if not pool.strip():
                raise ValueError("pool must be a non-empty name")
            if role not in (None, "host"):
                raise ValueError(f"a pool member is a host, not a {role!r}")
            role = "host"
            host_id = pool
        self.pool = pool
        self._tcp: Optional[_TcpTarget] = (
            _parse_tcp_address(address) if address is not None else None
        )
        self.address = address
        self._auth_token = auth_token
        self._tls_ca_file = str(tls_ca_file) if tls_ca_file is not None else None
        self._tls_server_name = tls_server_name
        self.scope: Optional[dict[str, Any]] = (
            dict(scope) if scope is not None else None
        )
        self.trusted_daemon_uid = trusted_daemon_uid
        self._explicit_socket: Optional[str] = socket
        self.label = label
        self._watches: dict[str, list[_WatchSlot]] = {}
        self.socket_path: Optional[str] = socket
        self.host_id = host_id
        self._explicit_role: Optional[str] = role
        self.role: str = role or "observer"
        self.takeover = takeover
        self._pool_joined = False
        self.ordered_requests = ordered_requests
        self.opt_out_notifications: list[str] = list(opt_out_notifications or [])
        self.rpc_timeout = rpc_timeout
        self.stream_idle_timeout = stream_idle_timeout
        self.stream_queue_size = max(16, stream_queue_size)
        self.auto_reconnect = auto_reconnect
        self.max_reconnect_attempts: Optional[int] = (
            None if max_reconnect_attempts is None else max(1, max_reconnect_attempts)
        )
        self.reconnect_timeout = reconnect_timeout

        self._reader: Optional[asyncio.StreamReader] = None
        self._writer: Optional[asyncio.StreamWriter] = None
        self._write_lock = asyncio.Lock()
        self._close_lock = asyncio.Lock()
        self._connect_lock = asyncio.Lock()
        self._hello: Optional[dict[str, Any]] = None
        self._closing = False
        self._reader_task: Optional[asyncio.Task[None]] = None
        self._stderr_task: Optional[asyncio.Task[None]] = None
        self._stderr_tail: deque[str] = deque(maxlen=256)

        self._managed_stdio: bool = False
        self._managed_db: Optional[str] = None
        self._managed_bin: Optional[Path] = None
        self._managed_otel_file: Optional[str] = None
        self._managed_args: list[str] = []
        self._managed_proc: Optional[asyncio.subprocess.Process] = None
        self._pipe_fds: Optional[tuple[int, int]] = None
        self._reconnect_task: Optional[asyncio.Task[Any]] = None
        self._awaited_streams: set[str] = set()
        self._lost = False

        self._next_rpc_id = 1
        self._pending: dict[Any, asyncio.Future[Any]] = {}
        self._active_tools: dict[str, asyncio.Task[None]] = {}
        self._active_callbacks: dict[Any, asyncio.Task[None]] = {}
        self._active_gates: set[asyncio.Task[None]] = set()
        self._active_hooks: set[asyncio.Task[None]] = set()
        self._subscribers: dict[str, list[_SubscriberSlot]] = {}
        self._streams: dict[str, _SubscriberSlot] = {}
        self._proactive_handlers: dict[str, list[ProactiveCallback]] = {}
        self._active_proactive: set[asyncio.Task[None]] = set()
        self._proactive_cursors: dict[str, int] = {}
        self._event_log: Optional[str] = None
        self._unclaimed_proactive: dict[str, deque[ProactiveEvent]] = {}
        self._reply_handlers: dict[str, list[ReplyCallback]] = {}
        self._unclaimed_replies: dict[str, deque[Reply]] = {}

        self._tool_args_cache: dict[str, dict[str, Any]] = {}
        self._tool_args_events: dict[str, asyncio.Event] = {}

        self._providers: dict[str, ProviderSpec] = {}
        self._pricing: dict[str, ModelPricing] = {}
        self._skills: dict[str, Skill] = {}
        self._tools: dict[str, Tool] = {}
        self._tool_owners: dict[str, object] = {}
        self._plugins: dict[str, Plugin] = {}
        self._plugin_contents: dict[str, tuple[Any, ...]] = {}
        self._plugins_sent: set[str] = set()
        self._wasm_plugins: dict[str, WasmPlugin] = {}
        self._mcp_servers: dict[str, McpServer] = {}
        self._gates: dict[str, Callable[..., Any]] = {}
        self._hooks: dict[str, Callable[..., Any]] = {}
        self._hook_timeout_ms: int = 15_000
        self._hook_timeouts: dict[str, int] = {}
        self._hook_on_error: dict[str, str] = {}
        self._hooks_unsent = False
        self._hook_registration: dict[str, Any] = {}
        self._templates: dict[str, Template] = {}
        self._simple_templates: dict[str, dict[str, Any]] = {}

        self.daemon_boot_id: Optional[str] = None
        self.conn_id: Optional[int] = None
        self.reaped_orphans: list[str] = []
        self.server_capabilities: dict[str, Any] = {}
        self.negotiated_protocol_version: Optional[str] = None
        self.max_inflight_requests: Optional[int] = None
        self._rpc_sem: Optional[asyncio.Semaphore] = None
        self._rpc_sem_limit: Optional[int] = None
        self._max_overload_retries: int = _MAX_OVERLOAD_RETRIES
        self._disconnect_event: Optional[asyncio.Event] = None

    @classmethod
    def local(
        cls,
        db: str | Path = ":memory:",
        *,
        socket: Optional[str | Path] = None,
        borrild_bin: Optional[str | Path] = None,
        otel_file: Optional[str | Path] = None,
        host_id: str = "borril-py",
        rpc_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        ordered_requests: bool = False,
        sandbox: Optional[Sandbox] = None,
        daemon_args: Sequence[str] = (),
        profile: Optional[Profile | str] = None,
        coding_secret_paths: Sequence[str] = (),
    ) -> "BorrilClient":
        """Creates a client that starts its own `borrild` when it connects.

        Args:
            db: SQLite path for the daemon, or `:memory:`.
            socket: Serve on this Unix socket instead of over stdio.
            borrild_bin: Path to the `borrild` binary. By default
                `BORRILD_BIN`, then the daemon bundled with the SDK, then
                `PATH`, then a build in a Borril checkout.
            otel_file: File the daemon appends OpenTelemetry spans to.
            host_id: Name the client gives the daemon.
            rpc_timeout: Seconds to wait for a daemon reply, and for a daemon on
                `socket` to start listening.
            stream_idle_timeout: Seconds a turn stream may go without events.
            ordered_requests: Handle daemon requests one at a time, in order.
            sandbox: Limits, quota, expiry and network for the daemon's
                built-in sandbox. `None` keeps the daemon's defaults, with no
                network.
            daemon_args: Extra `borrild` command-line flags, added after the
                others.
            profile: The daemon's profile, `Profile.DEVELOPMENT` or
                `Profile.PRODUCTION`. `None` leaves it to `BORRIL_PROFILE`, then
                the config file `BORRIL_CONFIG` names, then development.
            coding_secret_paths: Path patterns, such as `"secrets/**"` or
                `"~/.aws/**"`, of files the built-in `coding` plugin treats as
                secret (`--coding-secret-path`). Their values are masked in
                reads and every later result, and `bash` refuses to print or
                copy them unless a person approves. Takes effect only when
                `daemon_args` also passes `--coding-root`.

        Returns:
            A client that is not connected yet.

        Raises:
            TypeError: `sandbox` is not a `Sandbox`, or `daemon_args` or
                `coding_secret_paths` is not a sequence of strings.
            ValueError: `profile` names no profile, or `coding_secret_paths`
                holds an empty pattern.
            FileNotFoundError: No `borrild` binary was found.
        """
        managed_args = _daemon_args(sandbox, daemon_args, coding_secret_paths)
        if profile is not None:
            managed_args = ["--profile", Profile(profile).value, *managed_args]
        use_stdio = socket is None
        client = cls(
            socket=str(socket) if socket is not None else None,
            host_id=host_id,
            role="host",
            rpc_timeout=rpc_timeout,
            stream_idle_timeout=stream_idle_timeout,
            ordered_requests=ordered_requests,
            auto_reconnect=False,
        )
        client._managed_stdio = use_stdio
        client._managed_db = str(db)
        client._managed_bin = _find_borrild_bin(borrild_bin)
        client._managed_otel_file = str(otel_file) if otel_file is not None else None
        client._managed_args = managed_args
        return client

    @classmethod
    def connect_uds(
        cls,
        socket_path: Optional[str | Path] = None,
        *,
        host_id: str = "borril-py",
        role: Optional[str] = None,
        takeover: bool = False,
        label: Optional[str] = None,
        auto_reconnect: bool = True,
        max_reconnect_attempts: Optional[int] = None,
        reconnect_timeout: float = 30.0,
        rpc_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        ordered_requests: bool = False,
        trusted_daemon_uid: Optional[int] = None,
        scope: Optional[Mapping[str, Any]] = None,
        pool: Optional[str] = None,
    ) -> "BorrilClient":
        """Creates a client that connects to a running `borrild` Unix socket.

        The client is not connected until `await connect()` or `async with`.
        With `socket_path` omitted it uses `BORRIL_SOCKET`, else
        `$XDG_RUNTIME_DIR/borril.sock`, else `/run/user/<uid>/borril.sock`, and on
        macOS `/tmp/borril-<uid>/borril.sock`.

        Args:
            socket_path: The daemon's Unix socket path, or `None` for the
                default socket.
            host_id: Name the client gives the daemon.
            role: `"host"`, `"client"` or `"observer"`; `None` picks `"host"`
                when tools, templates, hooks or other definitions were added
                to the client, else `"observer"`.
            takeover: Join as a host alongside an active host connection
                instead of failing the handshake. This connection becomes the
                default host for callbacks; the earlier host keeps its role and
                its registrations until it disconnects. With `pool`, the
                definitions this connection registers replace the pool's, for
                a rolling deploy; only the first connection takes over, and
                reconnects join the pool as it then is.
            label: The name the daemon shows other terminals for this
                connection, such as the `by` of an answer it sends.
            auto_reconnect: Reconnect after a lost socket. A host, or a client
                with subscribers or callbacks, reconnects at once; any other
                client reconnects on its next request. A host registers its
                definitions again on the new connection.
            max_reconnect_attempts: Most connection attempts per reconnect,
                or `None` to keep trying until `reconnect_timeout`.
            reconnect_timeout: Seconds one reconnect keeps trying, long
                enough by default for a service manager to restart the
                daemon. After it, the request raises `BorrilConnectionLost`.
            rpc_timeout: Seconds to wait for each daemon reply before raising
                `TimeoutError`.
            stream_idle_timeout: Seconds a turn stream may stay silent before
                checking whether its turn is still running or queued.
            ordered_requests: Handle daemon requests one at a time, in order.
            trusted_daemon_uid: The uid the socket and the daemon process must
                belong to, for a daemon that runs as another user and lets
                this one connect with `--allow-uid`. `None` trusts only the
                current effective uid.
            scope: The sessions this connection may reach, as
                `{"keys": [...]}` or `{"key_prefix": "..."}`. The daemon
                refuses every request that names a session outside it and
                lists only sessions inside it. `None` reaches every session.
            pool: Join the host pool of this name as a host, beside the
                other worker processes of the same app. See `BorrilClient`.

        Returns:
            A client that is not connected yet.

        Raises:
            ValueError: `pool` is empty or given with a role other than
                `"host"`.
            PermissionError: At connect time, when the socket or the daemon
                process belongs to a uid other than the trusted one.
            RuntimeError: At connect time, when no socket path was given and
                no default socket path can be found.
        """
        return cls(
            socket=str(socket_path) if socket_path is not None else None,
            host_id=host_id,
            role=role,
            takeover=takeover,
            pool=pool,
            label=label,
            auto_reconnect=auto_reconnect,
            max_reconnect_attempts=max_reconnect_attempts,
            reconnect_timeout=reconnect_timeout,
            rpc_timeout=rpc_timeout,
            stream_idle_timeout=stream_idle_timeout,
            ordered_requests=ordered_requests,
            trusted_daemon_uid=trusted_daemon_uid,
            scope=scope,
        )

    @classmethod
    def connect_tcp(
        cls,
        address: str,
        *,
        auth_token: Optional[str] = None,
        tls_ca_file: Optional[str | Path] = None,
        tls_server_name: Optional[str] = None,
        host_id: str = "borril-py",
        role: Optional[str] = None,
        takeover: bool = False,
        label: Optional[str] = None,
        auto_reconnect: bool = True,
        max_reconnect_attempts: Optional[int] = None,
        reconnect_timeout: float = 30.0,
        rpc_timeout: float = 30.0,
        stream_idle_timeout: Optional[float] = 120.0,
        ordered_requests: bool = False,
        scope: Optional[Mapping[str, Any]] = None,
        pool: Optional[str] = None,
    ) -> "BorrilClient":
        """Creates a client that connects to a `borrild` TCP listener.

        The daemon must run with `--listen`. The client is not connected until
        `await connect()` or `async with`. It verifies the daemon's
        certificate and name, then sends `auth_token` in its handshake, again
        on every reconnect. Roles and `scope` work as on the Unix socket.

        Args:
            address: `HOST:PORT` or `tls://HOST:PORT` for TLS, or
                `tcp://HOST:PORT` for plaintext to a loopback address, for a
                daemon started with `--listen-plaintext`.
            auth_token: The token the daemon checks. `None` reads
                `BORRIL_AUTH_TOKEN`.
            tls_ca_file: PEM file of the certificate authority that signed
                the daemon's certificate. `None` trusts the system's
                authorities.
            tls_server_name: The name the daemon's certificate must carry.
                `None` uses the host of `address`.
            host_id: Name the client gives the daemon.
            role: `"host"`, `"client"` or `"observer"`; `None` picks `"host"`
                when tools, templates, hooks or other definitions were added
                to the client, else `"observer"`.
            takeover: Join as a host alongside an active host connection
                instead of failing the handshake. With `pool`, the definitions
                this connection registers replace the pool's, for a rolling
                deploy; only the first connection takes over, and reconnects
                join the pool as it then is.
            label: The name the daemon shows other terminals for this
                connection.
            auto_reconnect: Reconnect after a lost connection, as
                `connect_uds` does.
            max_reconnect_attempts: Most connection attempts per reconnect,
                or `None` to keep trying until `reconnect_timeout`.
            reconnect_timeout: Seconds one reconnect keeps trying.
            rpc_timeout: Seconds to wait for each daemon reply, and for the
                TCP connection with its TLS handshake, before raising
                `TimeoutError`.
            stream_idle_timeout: Seconds a turn stream may stay silent before
                checking whether its turn is still running or queued.
            ordered_requests: Handle daemon requests one at a time, in order.
            scope: The sessions this connection may reach, as
                `{"keys": [...]}` or `{"key_prefix": "..."}`.
            pool: Join the host pool of this name as a host, beside the
                other worker processes of the same app. See `BorrilClient`.

        Returns:
            A client that is not connected yet.

        Raises:
            ValueError: `address` is not `HOST:PORT`, asks for plaintext to an
                address that is not loopback, or `pool` is empty or given with
                a role other than `"host"`.
            BorrilRpcError: At connect time, code `-32004` when the daemon
                refuses the token.
            ssl.SSLError: At connect time, when the daemon's certificate is
                not trusted or does not name the host.

        Examples:
            ```python
            client = BorrilClient.connect_tcp(
                "borrild:7443", role="client", tls_ca_file="/run/secrets/ca.pem"
            )
            ```
        """
        return cls(
            address=address,
            auth_token=auth_token,
            tls_ca_file=tls_ca_file,
            tls_server_name=tls_server_name,
            host_id=host_id,
            role=role,
            takeover=takeover,
            label=label,
            auto_reconnect=auto_reconnect,
            max_reconnect_attempts=max_reconnect_attempts,
            reconnect_timeout=reconnect_timeout,
            rpc_timeout=rpc_timeout,
            stream_idle_timeout=stream_idle_timeout,
            ordered_requests=ordered_requests,
            scope=scope,
            pool=pool,
        )

    def acting_as(self, principal: str) -> "BorrilClient":
        """Returns a view of this client whose requests act for `principal`.

        The view shares this connection. Every request made through it
        carries `principal`, the end user a backend acts for, and the daemon
        stores it with the messages and answers it sends and shows it in
        events and history.

        Args:
            principal: The end user, a non-empty string of at most 256
                characters with no control characters.

        Returns:
            A view with the same methods as this client.

        Raises:
            ValueError: `principal` is empty, too long or holds a control
                character.
        """
        if (
            not principal
            or len(principal) > MAX_PRINCIPAL_CHARS
            or any(unicodedata.category(c) == "Cc" for c in principal)
        ):
            raise ValueError(
                f"principal must be a non-empty string of at most "
                f"{MAX_PRINCIPAL_CHARS} characters with no control characters"
            )
        return cast("BorrilClient", _ActingAs(self, principal))

    def tool_group(self, prefix: str) -> ToolGroup:
        """Returns a group that registers tools under a shared name prefix.

        Each tool in the group is named `<prefix>_<name>`.

        Args:
            prefix: The name prefix; trailing `_` and `.` are stripped.

        Returns:
            A new `ToolGroup` bound to this client.
        """
        return ToolGroup(self, prefix)

    async def __aenter__(self) -> "BorrilClient":
        await self.connect()
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    def _effective_role(self) -> str:
        if self._explicit_role is not None:
            return self._explicit_role
        if self._managed_bin is not None:
            return "host"
        if (
            self._tools
            or self._gates
            or self._hooks
            or self._templates
            or self._simple_templates
            or self._providers
            or self._skills
            or self._plugins
            or self._wasm_plugins
            or self._mcp_servers
            or self._pricing
        ):
            return "host"
        return "observer"

    def _forget_callback(self, rid: Any, _task: asyncio.Future[Any]) -> None:
        self._active_callbacks.pop(rid, None)

    def _validate_template_gates(self, template: Template) -> None:

        for port in template.ports:
            if port.has_verifier_gate:
                gate_key = f"{template.id}:{port.id}"
                if gate_key not in self._gates:
                    raise ValueError(
                        f"Template '{template.id}' port '{port.id}' has has_verifier_gate=True "
                        f"but no @gate('{template.id}', '{port.id}') handler is registered"
                    )

    def add_provider(self, spec: ProviderSpec) -> None:
        """Queues a provider to register with the daemon on connect.

        Replaces any provider already added under the same `spec.id`.

        Args:
            spec: The provider to register.
        """
        self._providers[spec.id] = spec

    def add_pricing(self, model_pattern: str, pricing: ModelPricing) -> None:
        """Queues model prices to register with the daemon on connect.

        Args:
            model_pattern: A model name, `provider:model` or prefix pattern;
                matching ignores case and a trailing `*`.
            pricing: Prices per million tokens.
        """
        self._pricing[model_pattern] = pricing

    def add_skill(self, skill: Skill) -> None:
        """Adds a skill to register with the daemon on connect.

        Args:
            skill: The skill. Templates refer to it by `skill.name`.
        """
        self._skills[skill.name] = skill

    def add_plugin(self, plugin: Plugin) -> None:
        """Adds a plugin to register with the daemon on connect.

        Its tools and skills are added to the client as well. Adding the same
        plugin again sends nothing new, including an equal one loaded
        separately, such as the same directory passed to two agents. A
        changed plugin under the same name replaces the one added before,
        and `register_plugin` sends it to the daemon as a new version.

        Args:
            plugin: The plugin. Templates enable it by `plugin.name`.
        """
        self._cache_plugin(plugin)

    def add_template(self, template: Template) -> None:
        """Queues an agent template to register with the daemon on connect.

        Replaces any template added before under the same `template.id`. A
        port with `has_verifier_gate=True` needs a matching `@gate` handler
        when the client connects.

        Args:
            template: The template to register.
        """
        self._templates[template.id] = template

    def add_tool(self, tool_or_fn: Tool | Callable[..., Any]) -> Tool:
        """Adds a tool to the client so it is registered with the daemon on connect.

        A plain function is wrapped with `Tool`. Replaces any tool already
        added under the same name.

        Args:
            tool_or_fn: A `Tool` or a function to wrap.

        Returns:
            The `Tool` added.

        Raises:
            ValueError: A tool option is invalid.
        """
        t = _normalize_tool(tool_or_fn)
        self._tools[t.name] = t
        return t

    def tool(self, fn: Optional[Callable[..., Any]] = None, **options: Any) -> Any:
        """Registers a function as a tool on this client.

        Works like `borril.tool`, bare or with options, and also adds the tool
        to the client so it is registered with the daemon on connect.

        Args:
            fn: The function, when used as a bare `@client.tool`.
            **options: Keyword options of `Tool`.

        Returns:
            The `Tool`, or a decorator that makes one.
        """

        def decorator(target: Callable[..., Any]) -> Tool:
            return self.add_tool(tool(target, **options))

        return decorator(fn) if fn is not None else decorator

    def _resolve_template_tools(self, template: Template) -> list[str]:
        if template.allowed_tools is None:
            return [
                name for name in self._tools if not name.startswith(HANDLER_TOOL_PREFIX)
            ]
        resolved: list[str] = []
        for item in template.allowed_tools:
            if isinstance(item, ToolGroup):
                for name in item.tool_names:
                    if name not in resolved:
                        resolved.append(name)
            elif isinstance(item, Tool):
                if item.name not in resolved:
                    resolved.append(item.name)
            elif isinstance(item, str):
                if item not in resolved:
                    resolved.append(item)
            elif callable(item):
                if item.__name__ not in resolved:
                    resolved.append(item.__name__)
            else:
                raise TypeError(f"Unsupported allowed_tools entry: {item!r}")
        return resolved

    def gate(
        self,
        template_id: str,
        port_id: str,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers a verifier gate handler for a template port.

        Use it as a decorator on a function that takes a `GateContext` and
        the draft output. The template's port must set
        `has_verifier_gate=True`. A handler may be sync or async and returns a
        `GateResult`, a verdict dict with `"verdict"`, or any other value to
        accept the draft with that value as `normalized_output`.

        Args:
            template_id: Template the port belongs to.
            port_id: Port whose drafts the gate checks.

        Returns:
            A decorator that registers the handler and returns it unchanged.
        """

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._gates[f"{template_id}:{port_id}"] = fn
            return fn

        return decorator

    def hook(
        self,
        hook_name: str,
        *,
        timeout_ms: Optional[int] = None,
        on_error: Optional[str] = None,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers a hook handler that the daemon runs during turns.

        Use it as a decorator on a function taking one hook input dictionary.
        The handler may be sync or async. Valid hooks are
        `before_provider_request`, `before_tool`, `after_tool`, `on_yield`,
        `before_compact` and `after_compact`. `before_tool` must return an
        action: `{"action": "allow"}`, `{"action": "edit_args", "args": ...}`,
        `{"action": "deny", "reason": ...}` or `{"action": "suspend", ...}`;
        `before_provider_request` returns `None` or a dictionary with any of
        `extra_body` (a dictionary), `extra_headers` (a dictionary, or a list
        of name and value pairs), `reasoning_effort` and `max_output_tokens`.

        The daemon learns of the handler when the client connects or an agent
        starts on it. For agents that already run on a connected client, call
        `register_hooks` afterwards.

        Args:
            hook_name: Name of the hook; one of the six supported hooks.
            timeout_ms: Milliseconds the daemon waits for this hook before
                treating it as failed; `None` keeps the default timeout.
            on_error: What the daemon does when the handler fails or times
                out: `"deny"` or `"allow"`. `"deny"` is the default for
                `before_tool` and `"allow"` for the other hooks.

        Returns:
            A decorator that registers the handler and returns it unchanged.

        Raises:
            ValueError: `hook_name` is unknown, or `on_error` is not `"deny"`
                or `"allow"`.
        """
        if hook_name not in VALID_HOOK_NAMES:
            raise ValueError(
                f"unknown hook '{hook_name}'; expected one of {sorted(VALID_HOOK_NAMES)}"
            )
        if on_error is not None and on_error not in ("deny", "allow"):
            raise ValueError(
                f"invalid on_error '{on_error}'; expected 'deny' or 'allow'"
            )
        registration = self._hook_registration
        if timeout_ms is not None:
            self._hook_timeouts[hook_name] = timeout_ms
            registration.get("hook_timeouts_ms", {}).pop(hook_name, None)
        if on_error is not None:
            self._hook_on_error[hook_name] = on_error
            registration.get("on_error", {}).pop(hook_name, None)

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._hooks[hook_name] = fn
            self._hooks_unsent = True
            chosen = self._hook_registration.get("hooks")
            if chosen is not None and hook_name not in chosen:
                chosen.append(hook_name)
            return fn

        return decorator

    async def _drain_stderr_loop(self, stream: asyncio.StreamReader) -> None:
        while True:
            try:
                line = await stream.readline()
            except asyncio.CancelledError:
                raise
            except ValueError:
                continue
            except Exception:
                return
            if not line:
                return
            try:
                text = line.decode("utf-8", errors="replace").rstrip()
                if not text:
                    continue
                level, message, extra = _parse_daemon_log_line(text)
                self._stderr_tail.append(message)
                _daemon_logger.log(level, "%s", message, extra=extra)
            except Exception:
                pass

    def _recent_stderr(self) -> str:
        return "\n".join(self._stderr_tail)

    @contextlib.contextmanager
    def _over_pipes(self, read_fd: int, write_fd: int) -> Iterator[None]:
        link: dict[str, Any] = {
            "_managed_bin": None,
            "_managed_stdio": False,
            "auto_reconnect": False,
        }
        own = {name: getattr(self, name) for name in link}
        vars(self).update(link)
        self._pipe_fds = (read_fd, write_fd)
        self._leave_event_loop()
        try:
            yield
        finally:
            vars(self).update(own)
            self._leave_event_loop()
            unused, self._pipe_fds = self._pipe_fds, None
            for fd in unused or ():
                os.close(fd)

    def _leave_event_loop(self) -> None:
        self._write_lock = asyncio.Lock()
        self._close_lock = asyncio.Lock()
        self._connect_lock = asyncio.Lock()
        self._rpc_sem = None
        self._rpc_sem_limit = None

    def _daemon_common_flags(self) -> list[str]:
        flags = ["--db", self._managed_db or ":memory:"]
        if self._managed_otel_file is not None:
            flags.extend(["--otel-file", self._managed_otel_file])
        flags.extend(self._managed_args)
        return flags

    def _daemon_flags(self) -> Optional[list[str]]:
        if self._managed_bin is None:
            return None
        return self._daemon_common_flags()

    async def _wait_disconnected(self) -> None:
        task = self._reader_task
        if task is not None:
            await asyncio.wait({task})

    def _resolved_auth_token(self) -> str:
        token = self._auth_token
        if token is None:
            token = os.environ.get(_AUTH_TOKEN_ENV, "").strip() or None
        if token is None:
            raise ValueError(
                f"connecting to {self.address} needs auth_token= or {_AUTH_TOKEN_ENV}"
            )
        return token

    async def _open_transport(self) -> None:
        self._disconnect_event = asyncio.Event()
        if self._pipe_fds is not None:
            read_fd, write_fd = self._pipe_fds
            self._pipe_fds = None
            loop = asyncio.get_running_loop()
            reader = asyncio.StreamReader()
            await loop.connect_read_pipe(
                lambda: asyncio.StreamReaderProtocol(reader),
                os.fdopen(read_fd, "rb", buffering=0),
            )
            transport, protocol = await loop.connect_write_pipe(
                lambda: asyncio.StreamReaderProtocol(asyncio.StreamReader()),
                os.fdopen(write_fd, "wb", buffering=0),
            )
            self._reader = reader
            self._writer = asyncio.StreamWriter(transport, protocol, reader, loop)
            return
        if self._managed_bin is not None and self._managed_proc is None:
            if self._managed_stdio:
                spawn_args = [
                    str(self._managed_bin),
                    "--stdio",
                    "--parent-pid",
                    str(os.getpid()),
                    "--log-format",
                    "json",
                    *self._daemon_common_flags(),
                ]
                proc = await asyncio.create_subprocess_exec(
                    *spawn_args,
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                    start_new_session=True,
                )
                self._managed_proc = proc
                assert proc.stdout is not None and proc.stdin is not None
                if proc.stderr is not None:
                    self._stderr_task = asyncio.create_task(
                        self._drain_stderr_loop(proc.stderr)
                    )
                self._reader = proc.stdout
                self._writer = proc.stdin
                return

            assert self.socket_path is not None
            spawn_args = [
                str(self._managed_bin),
                "--socket",
                self.socket_path,
                "--log-format",
                "json",
                *self._daemon_common_flags(),
            ]
            proc = await asyncio.create_subprocess_exec(
                *spawn_args,
                stdout=asyncio.subprocess.DEVNULL,
                stderr=asyncio.subprocess.PIPE,
            )
            self._managed_proc = proc
            if proc.stderr is not None:
                self._stderr_task = asyncio.create_task(
                    self._drain_stderr_loop(proc.stderr)
                )
            ready = False
            loop = asyncio.get_running_loop()
            deadline = loop.time() + self.rpc_timeout
            while loop.time() < deadline:
                try:
                    _, probe = await asyncio.open_unix_connection(self.socket_path)
                except OSError:
                    pass
                else:
                    probe.close()
                    ready = True
                    break
                if proc.returncode is not None:
                    break
                await asyncio.sleep(0.005)
            if not ready:
                await asyncio.sleep(0.05)
                err = self._recent_stderr()
                raise RuntimeError(
                    f"managed borrild failed to start on {self.socket_path}: {err}"
                )

        if self._tcp is not None:
            context: Optional[ssl.SSLContext] = None
            if self._tcp.tls:
                context = ssl.create_default_context(cafile=self._tls_ca_file)
                context.minimum_version = ssl.TLSVersion.TLSv1_2
            try:
                self._reader, self._writer = await asyncio.wait_for(
                    asyncio.open_connection(
                        self._tcp.host,
                        self._tcp.port,
                        ssl=context,
                        server_hostname=(
                            (self._tls_server_name or self._tcp.host)
                            if context
                            else None
                        ),
                    ),
                    self.rpc_timeout,
                )
            except asyncio.TimeoutError as exc:
                raise TimeoutError(
                    f"cannot connect to borrild at {self._tcp.host}:{self._tcp.port}: "
                    f"no answer within {self.rpc_timeout:g} seconds"
                ) from exc
            _tune_tcp_socket(self._writer.get_extra_info("socket"))
            return

        if self.socket_path is None:
            self.socket_path = _default_socket_path()
        _verify_socket_owner(self.socket_path, self.trusted_daemon_uid)
        self._reader, self._writer = await asyncio.open_unix_connection(
            self.socket_path
        )
        try:
            _verify_peer_uid(
                self._writer.get_extra_info("socket"),
                self.socket_path,
                self.trusted_daemon_uid,
            )
        except PermissionError:
            self._writer.close()
            raise

    async def _register_definitions(
        self,
        *,
        providers: Sequence[ProviderSpec] = (),
        pricing: Sequence[tuple[str, ModelPricing]] = (),
        skills: Sequence[Skill] = (),
        tools: Sequence[Tool] = (),
        plugins: Sequence[Plugin] = (),
        wasm_plugins: Sequence[WasmPlugin] = (),
        mcp_servers: Sequence[McpServer] = (),
        templates: Sequence[Template] = (),
        simple_templates: Sequence[tuple[str, dict[str, Any]]] = (),
        include_hooks: bool = False,
        protocol_version: Optional[str] = None,
    ) -> None:
        for spec in providers:
            await self.register_provider(spec)
        for pattern, price in pricing:
            await self.register_pricing(pattern, price)
        for skill in skills:
            await self.register_skill(skill)
        for tool_obj in tools:
            await self.register_tool(tool_obj)
        for plugin in plugins:
            await self.register_plugin(plugin)
        for wasm in wasm_plugins:
            await self.load_wasm_plugin(wasm)
        for server in mcp_servers:
            await self.register_mcp_server(server)
        if include_hooks:
            await self.register_hooks(**self._hook_registration)
        for template in templates:
            await self._send_template(template, protocol_version=protocol_version)
        for template_id, params in simple_templates:
            await self._send_upsert_template(
                template_id, params, protocol_version=protocol_version
            )

    def _require_protocol(
        self,
        feature: str,
        required: str,
        *,
        negotiated: Optional[str] = None,
    ) -> None:
        version = self.negotiated_protocol_version if negotiated is None else negotiated
        if version is None:
            return
        if _protocol_tuple(version) < _protocol_tuple(required):
            raise BorrilProtocolError(feature, required, version)

    def _set_max_inflight(self, raw: Any) -> None:
        if isinstance(raw, int) and not isinstance(raw, bool) and raw > 0:
            self.max_inflight_requests = raw
            if self._rpc_sem_limit != raw:
                self._rpc_sem = asyncio.Semaphore(raw)
                self._rpc_sem_limit = raw
        else:
            self.max_inflight_requests = None
            self._rpc_sem = None
            self._rpc_sem_limit = None

    def _version_mismatch(self, exc: BorrilRpcError) -> BorrilRpcError:
        found = re.search(
            r"daemon supports '(\d+)\.(\d+)'\.\.='(\d+)\.(\d+)'", exc.message
        )
        if found is None or "unsupported protocol_version" not in exc.message:
            return exc
        lo, hi = found.group(1, 2), found.group(3, 4)
        daemon_max = (int(hi[0]), int(hi[1]))
        ours = tuple(int(p) for p in MIN_PROTOCOL_VERSION.split("."))
        version = _sdk_version()
        install = (
            f"curl -fsSL https://borril.com/install.sh | sh -s -- --release v{version}"
        )
        managed = self._managed_bin
        from_cli = managed is not None and _cli_hint(str(managed))
        own_cli = (Path(sysconfig.get_path("scripts")) / "borril").is_file()
        served = self.address if self._tcp is not None else self.socket_path
        if managed is not None and not from_cli:
            where = f"borrild at {managed}"
        elif managed is not None or served is None:
            where = "the borril command running this agent"
        else:
            where = f"the borrild serving {served}"
        span = f"protocol {'.'.join(lo)}..{'.'.join(hi)}"
        need = f"borril SDK {version} (protocol {MIN_PROTOCOL_VERSION}..{PROTOCOL_VERSION})"
        if daemon_max < ours:
            if from_cli or (managed is None and served is None):
                fix = (
                    "run the project's own with `uv run borril`"
                    if own_cli
                    else "upgrade it with `borril upgrade`"
                )
            elif managed is not None and os.environ.get("BORRILD_BIN"):
                fix = (
                    "unset BORRILD_BIN to use the daemon bundled with the SDK"
                    if BUNDLED_BORRILD.is_file()
                    else f"point BORRILD_BIN at borrild {version}, installed by `{install}`"
                )
            elif managed is not None:
                fix = f"install the matching daemon with `{install}`"
            else:
                fix = f"restart it with borrild {version}, installed by `{install}`"
            message = f"{where} ({span}) is too old for {need}; {fix}"
        else:
            fix = "upgrade the SDK with `uv add --upgrade borril`"
            if own_cli and (from_cli or (managed is None and served is None)):
                fix = "run the project's own with `uv run borril`"
            message = f"{where} ({span}) is newer than {need} supports; {fix}"
        return BorrilRpcError(exc.code, message, exc.data)

    def _apply_hello(self, hello: dict[str, Any]) -> None:
        self._adopt_event_log(hello.get("event_log"))
        self.daemon_boot_id = hello.get("daemon_boot_id")
        self.conn_id = hello.get("conn_id")
        self.reaped_orphans = list(hello.get("reaped_orphans", []))
        self.server_capabilities = dict(hello.get("capabilities") or {})
        self.negotiated_protocol_version = hello.get("protocol_version")
        self._set_max_inflight(hello.get("max_inflight_requests"))

    async def _handshake_and_sync(self, *, publish: bool = True) -> dict[str, Any]:
        token = _BYPASS_RPC_SEM.set(True)
        try:
            self.role = self._effective_role()

            if self.role == "host":
                for tpl in self._templates.values():
                    self._validate_template_gates(tpl)

            hello_params: dict[str, Any] = {
                "protocol_version": PROTOCOL_VERSION,
                "min_protocol_version": MIN_PROTOCOL_VERSION,
                "max_protocol_version": PROTOCOL_VERSION,
                "host_id": self.host_id,
                "role": self.role,
                "takeover": self.takeover
                and not (self.pool is not None and self._pool_joined),
                "capabilities": {
                    "ordered_requests": self.ordered_requests,
                    "opt_out_notifications": self.opt_out_notifications,
                },
            }
            if self._tcp is not None:
                hello_params["auth_token"] = self._resolved_auth_token()
            if self.label is not None:
                hello_params["label"] = self.label
            if self.scope is not None:
                hello_params["scope"] = self.scope
            if self.pool is not None:
                hello_params["pool"] = self.pool
            if self.role == "host" and self._proactive_cursors:
                hello_params["proactive_cursors"] = dict(self._proactive_cursors)
                hello_params["event_log"] = self._event_log
            try:
                hello = await self._rpc("host.hello", hello_params)
            except BorrilRpcError as exc:
                raise self._version_mismatch(exc) from exc
            if self.scope is not None and hello.get("scope") != self.scope:
                raise ConnectionError(
                    f"borrild did not confirm the scope {self.scope!r}; refusing to "
                    "connect without it"
                )
            if self.pool is not None and hello.get("pool") != self.pool:
                raise ConnectionError(
                    f"borrild did not confirm the host pool {self.pool!r}; it "
                    "predates host pools, so upgrade it to run several hosts"
                )

            if self.role == "host":
                self._plugins_sent.clear()
                await self._register_definitions(
                    providers=list(self._providers.values()),
                    pricing=list(self._pricing.items()),
                    skills=list(self._skills.values()),
                    tools=list(self._tools.values()),
                    plugins=list(self._plugins.values()),
                    wasm_plugins=list(self._wasm_plugins.values()),
                    mcp_servers=list(self._mcp_servers.values()),
                    templates=list(self._templates.values()),
                    simple_templates=list(self._simple_templates.items()),
                    include_hooks=True,
                    protocol_version=hello.get("protocol_version"),
                )

            self._pool_joined = self.pool is not None
            if publish:
                self._apply_hello(hello)
            return hello
        finally:
            _BYPASS_RPC_SEM.reset(token)

    async def connect(self) -> dict[str, Any]:
        """Connects to the daemon and registers this client's queued definitions.

        Closes any existing connection first, starts a private `borrild` when
        the client was created with `local()`, or connects to the Unix socket.
        A call made while another one is connecting shares its connection.
        It then performs the protocol handshake and, when the role is
        `"host"`, registers added providers, pricing, skills, tools, plugins,
        MCP servers, templates and hooks. Handshake details are stored on
        `daemon_boot_id`, `conn_id`, `reaped_orphans`, `server_capabilities`
        and `negotiated_protocol_version`.

        Returns:
            The daemon's handshake reply, with the negotiated
            `protocol_version`, `host_id`, `role`, `conn_id`,
            `daemon_boot_id`, `event_log`, `reaped_orphans` and
            `capabilities`.

        Raises:
            ValueError: A template port has `has_verifier_gate=True` without
                a matching `@gate` handler.
            PermissionError: The socket or the daemon on it belongs to another
                user.
            BorrilRpcError: The daemon rejected the handshake or a
                registration, such as when another host is active without
                `takeover`.
            OSError: The socket cannot be reached.
            RuntimeError: No default socket path was found or the managed
                daemon did not start.
        """
        joining = self._connect_lock.locked()
        async with self._connect_lock:
            if joining and self._writer is not None and self._hello is not None:
                return self._hello
            self._hello = None
            self._hello = await self._connect()
            return self._hello

    async def _connect(self) -> dict[str, Any]:
        if (
            self._writer is not None
            or self._managed_proc is not None
            or self._reconnect_task is not None
        ):
            await self.close()

        self.role = self._effective_role()
        if self.role == "host":
            for tpl in self._templates.values():
                self._validate_template_gates(tpl)

        self._closing = False
        self._lost = False
        try:
            await self._open_transport()
            if self._closing:
                raise ConnectionError("BorrilClient closed")
            self._reader_task = asyncio.create_task(self._reader_loop())
            try:
                return await self._handshake_and_sync()
            except BorrilConnectionLost as exc:
                failure = await self._startup_failure()
                if failure is None:
                    raise
                raise failure from exc
        except BaseException:
            await self.close()
            raise

    async def _startup_failure(self) -> Optional[RuntimeError]:
        proc = self._managed_proc
        if proc is None:
            return None
        try:
            await asyncio.wait_for(proc.wait(), 2)
            if self._stderr_task is not None:
                await asyncio.wait_for(asyncio.shield(self._stderr_task), 2)
        except asyncio.TimeoutError:
            return None
        reason = self._stderr_tail[-1] if self._stderr_tail else "no error output"
        message = f"borrild at {self._managed_bin} exited at startup: {reason}"
        if "newer than this build" in reason:
            if self._managed_bin == BUNDLED_BORRILD:
                fix = "upgrade the SDK with `uv add --upgrade borril`"
            else:
                fix = (
                    "upgrade borrild with "
                    "`curl -fsSL https://borril.com/install.sh | sh`"
                )
            message = f"{message}; {fix}"
        return RuntimeError(message)

    async def _reconnect_and_resubscribe(self) -> bool:

        if self._closing or self._managed_stdio or not self.auto_reconnect:
            return False
        _PRINCIPAL.set(None)
        try:
            async with self._write_lock:
                if self._writer is not None:
                    writer, self._writer = self._writer, None
                    try:
                        writer.close()
                        await writer.wait_closed()
                    except Exception:
                        pass
            self._reader = None
            self._fail_pending(BorrilConnectionLost("borrild connection lost"))

            self._reload_from_disk()
            backoff = 0.05
            loop = asyncio.get_running_loop()
            deadline = loop.time() + self.reconnect_timeout
            attempt = 0
            while True:
                attempt += 1
                if self._closing:
                    return False
                if (
                    self.max_reconnect_attempts is not None
                    and attempt > self.max_reconnect_attempts
                ) or (attempt > 1 and loop.time() >= deadline):
                    self._lost = True
                    return False
                await asyncio.sleep(backoff)
                backoff = min(backoff * 2.0, 1.0)
                reader_task: Optional[asyncio.Task[None]] = None
                try:
                    await self._open_transport()
                    reader_task = asyncio.create_task(self._reader_loop())
                    self._reader_task = reader_task
                    hello = await self._handshake_and_sync(publish=False)
                    self._adopt_event_log(hello.get("event_log"))
                    await self._resubscribe()
                    if self._closing:
                        raise ConnectionError("BorrilClient closed")
                    if reader_task.done():
                        raise BorrilConnectionLost("borrild closed connection")
                    self._apply_hello(hello)
                    self._lost = False
                    return True
                except (Exception, asyncio.CancelledError) as exc:
                    if isinstance(exc, Exception) and not self._closing:
                        _logger.warning("reconnect attempt %d failed: %s", attempt, exc)
                    if (
                        reader_task is not None
                        and reader_task is not asyncio.current_task()
                    ):
                        reader_task.cancel()
                        try:
                            await reader_task
                        except (asyncio.CancelledError, Exception):
                            pass
                    if self._reader_task is reader_task:
                        self._reader_task = None
                    async with self._write_lock:
                        if self._writer is not None:
                            try:
                                self._writer.close()
                            except Exception:
                                pass
                            self._writer = None
                    self._reader = None
                    if isinstance(exc, asyncio.CancelledError):
                        raise
        finally:
            self._reconnect_task = None

    async def _resubscribe(self) -> None:
        token = _BYPASS_RPC_SEM.set(True)
        try:
            for inst_id, slots in list(self._subscribers.items()):
                for slot in list(slots):
                    if slot.stream_id in self._awaited_streams:
                        continue
                    slot.held = []
                    try:
                        reply = await self.subscribe(
                            inst_id,
                            after_seq=slot.after_seq,
                            turn_id=slot.turn_id,
                            subscribe_deltas=slot.subscribe_deltas,
                            until_terminal=slot.until_terminal,
                            stream_id=slot.stream_id,
                        )
                        if slot.snapshot:
                            slot.queue.put_nowait(_snapshot_event(inst_id, reply))
                        elif gap := _reconnect_gap(inst_id, slot, reply):
                            slot.queue.put_nowait(gap)
                    except BorrilRpcError as exc:
                        if exc.code not in (CURSOR_EXPIRED_CODE, CURSOR_INVALID_CODE):
                            raise
                        self._unsubscribe_slot(inst_id, slot)
                        slot.subscription_id = None
                        slot.queue.put_nowait(_StreamClosed(error=exc))
                        continue
                    finally:
                        held, slot.held = slot.held, None
                        for event in held:
                            self._enqueue_subscriber_event(slot, event)
                    sub_id = reply.get("subscription_id")
                    if slot not in self._subscribers.get(inst_id, []):
                        if (
                            sub_id is not None
                            and not self._closing
                            and self._writer is not None
                        ):
                            try:
                                await self.unsubscribe(str(sub_id))
                            except Exception:
                                pass
                        continue
                    slot.subscription_id = str(sub_id) if sub_id is not None else None
            for inst_id, watches in list(self._watches.items()):
                for watch in list(watches):
                    if watch.watch_id is None:
                        continue
                    reply = await self._rpc("instance.watch", {"instance_id": inst_id})
                    watch_id = reply.get("watch_id")
                    if watch not in self._watches.get(inst_id, []):
                        if (
                            watch_id is not None
                            and not self._closing
                            and self._writer is not None
                        ):
                            try:
                                await self.unsubscribe(str(watch_id))
                            except Exception:
                                pass
                        continue
                    watch.watch_id = str(watch_id) if watch_id is not None else None
        finally:
            _BYPASS_RPC_SEM.reset(token)

    def _reload_from_disk(self) -> None:
        for name, skill in list(self._skills.items()):
            try:
                fresh = reload_entry(skill)
            except (ValueError, OSError) as exc:
                _logger.warning("keeping skill %s as last read: %s", name, exc)
                continue
            if isinstance(fresh, Skill) and fresh.name == name:
                self._skills[name] = fresh
        for name, plugin in list(self._plugins.items()):
            try:
                fresh_plugin = reload_entry(plugin)
            except Exception as exc:
                _logger.warning("keeping plugin %s as last loaded: %s", name, exc)
                continue
            if not isinstance(fresh_plugin, Plugin) or fresh_plugin.name != name:
                continue
            taken = self._name_taken_by_edit(plugin, fresh_plugin)
            if taken is not None:
                _logger.warning(
                    "keeping plugin %s as last loaded: it now has a %s, but a "
                    "different one already has that name",
                    name,
                    taken,
                )
                continue
            self.add_plugin(fresh_plugin)

    def _name_taken_by_edit(self, old: Plugin, fresh: Plugin) -> Optional[str]:
        own_tools = {t.name for t in old.tools}
        for t in fresh.tools:
            held = self._tools.get(t.name)
            if t.name not in own_tools and held is not None and held.fn != t.fn:
                return f"tool named {t.name!r}"
        own_skills = {sk.name for sk in [*old.skills, *old.pinned_skills]}
        for sk in [*fresh.skills, *fresh.pinned_skills]:
            held_skill = self._skills.get(sk.name)
            if sk.name not in own_skills and held_skill not in (None, sk):
                return f"skill named {sk.name!r}"
        return None

    def _enter_callback(self) -> None:
        task = asyncio.current_task()
        _CALLBACK.set(None if task is None else (self, task))

    def _calling_callback(self) -> Optional["asyncio.Task[Any]"]:
        callback = _CALLBACK.get()
        if callback is None or callback[0] is not self or callback[1].done():
            return None
        return callback[1]

    async def close(self, *, drain_timeout: float = 2.0) -> None:
        """Closes the connection and stops a managed daemon.

        Cancels in-flight host callbacks and tool, gate and hook handlers,
        waits up to `drain_timeout` seconds for them to finish, stops the
        reader, fails pending requests and subscribers with `ConnectionError`,
        and stops a private `borrild` process started by `local()`. On a shared
        daemon it returns once the daemon has let go of this host, so the
        application can connect again at once. Safe to call more than once.

        A tool, gate, hook or callback may call it too. That handler is not
        cancelled and keeps running, but its turn has lost its connection, so
        its result is dropped.

        Args:
            drain_timeout: Seconds to wait for cancelled callbacks, and then
                again for a shared daemon to let go of this host.
        """
        async with self._close_lock:
            self._closing = True
            self._lost = False

            caller = self._calling_callback()
            inflight: set[asyncio.Task[Any]] = {
                *self._active_tools.values(),
                *self._active_callbacks.values(),
                *self._active_gates,
                *self._active_hooks,
                *self._active_proactive,
            }
            if caller is not None:
                inflight.discard(caller)
            for task in inflight:
                task.cancel()
            if inflight:
                try:
                    await asyncio.wait_for(
                        asyncio.gather(*inflight, return_exceptions=True),
                        timeout=drain_timeout,
                    )
                except asyncio.TimeoutError:
                    pass
            for call_id, task in list(self._active_tools.items()):
                if task is not caller:
                    del self._active_tools[call_id]
            for rpc_id, task in list(self._active_callbacks.items()):
                if task is not caller:
                    del self._active_callbacks[rpc_id]
            self._active_gates.difference_update(inflight)
            self._active_hooks.difference_update(inflight)
            self._active_proactive.difference_update(inflight)

            reconnect = self._reconnect_task
            if reconnect is not None and reconnect is not asyncio.current_task():
                reconnect.cancel()
                await asyncio.wait({reconnect})
                self._reconnect_task = None

            if (
                self._reader_task is not None
                and self._reader_task is not asyncio.current_task()
            ):
                self._reader_task.cancel()
                try:
                    await self._reader_task
                except asyncio.CancelledError:
                    pass
                self._reader_task = None

            async with self._write_lock:
                if self._writer is not None:
                    try:
                        if self._writer.can_write_eof():
                            self._writer.write_eof()
                            if self._managed_proc is None and self._reader is not None:
                                await asyncio.wait_for(
                                    self._read_to_end(self._reader), drain_timeout
                                )
                    except Exception:
                        pass
                    writer, self._writer = self._writer, None
                    writer.close()
                    try:
                        await writer.wait_closed()
                    except Exception:
                        pass
            self._reader = None

            self._fail_pending_and_close_subscribers(
                ConnectionError("BorrilClient closed")
            )
            self._disconnect_event = None

            if self._managed_proc is not None:
                proc = self._managed_proc
                self._managed_proc = None
                if proc.returncode is None:
                    if not self._managed_stdio:
                        try:
                            proc.send_signal(signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                    try:
                        await asyncio.wait_for(proc.wait(), timeout=3.0)
                    except asyncio.TimeoutError:
                        try:
                            proc.send_signal(signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                        try:
                            await asyncio.wait_for(proc.wait(), timeout=2.0)
                        except asyncio.TimeoutError:
                            proc.kill()
                            await proc.wait()

            if self._stderr_task is not None:
                self._stderr_task.cancel()
                try:
                    await self._stderr_task
                except asyncio.CancelledError:
                    pass
                self._stderr_task = None

    @staticmethod
    async def _read_to_end(reader: asyncio.StreamReader) -> None:
        while await reader.read(65536):
            pass

    async def register_provider(self, spec: ProviderSpec) -> dict[str, Any]:
        """Registers a provider with the connected daemon and keeps it for reconnects.

        Args:
            spec: The provider to register.

        Returns:
            The daemon's reply, with `ok`, `id` and `kind`.

        Raises:
            BorrilRpcError: The daemon rejected the provider, for example an
                unknown kind, a missing API key, a disallowed environment
                variable or invalid scripted replies.
        """
        return await self._cache_unless_rejected(
            self._rpc("registry.register_provider", spec.to_wire()),
            lambda: self._providers.__setitem__(spec.id, spec),
        )

    async def _cache_unless_rejected(
        self, send: Awaitable[Any], cache: Callable[[], object]
    ) -> Any:
        rejected = False
        try:
            return await send
        except BorrilRpcError:
            rejected = True
            raise
        finally:
            if not rejected:
                cache()

    async def register_pricing(
        self, model_pattern: str, pricing: ModelPricing
    ) -> dict[str, Any]:
        """Registers model prices on the connected daemon and keeps them for reconnects.

        Args:
            model_pattern: A model name, `provider:model` or prefix pattern;
                matching ignores case and a trailing `*`.
            pricing: Prices per million tokens.

        Returns:
            The daemon's reply, with `ok` and `model_pattern`.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._cache_unless_rejected(
            self._rpc(
                "registry.register_pricing",
                {"model_pattern": model_pattern, "pricing": pricing.to_wire()},
            ),
            lambda: self._pricing.__setitem__(model_pattern, pricing),
        )

    async def register_skill(self, skill: Skill) -> dict[str, Any]:
        """Registers a skill with the connected daemon.

        Registering the same skill again does nothing. A changed skill under
        the same name becomes a new version: templates registered afterwards
        use it, and templates registered before keep the version they were
        registered with. Sessions already loaded keep theirs until they
        hibernate.

        Args:
            skill: The skill. Templates refer to it by `skill.name`.

        Returns:
            The daemon's reply, with the skill's `id`, the `sha256` of its
            instructions, the `digest` of the whole version and whether it
            `changed` the current version.

        Raises:
            BorrilRpcError: The daemon rejected the skill, for example because
                a resource path is invalid.
        """
        return await self._cache_unless_rejected(
            self._rpc("registry.register_skill", skill.to_wire()),
            lambda: self._skills.__setitem__(skill.name, skill),
        )

    async def register_tool(
        self, tool_or_fn: Tool | Callable[..., Any]
    ) -> dict[str, Any]:
        """Registers a host tool on the connected daemon.

        Sends the tool's definition so the daemon can invoke it on this
        connection, then adds the tool to the client as `add_tool` does.

        Args:
            tool_or_fn: A `Tool` or a function to wrap.

        Returns:
            The daemon's reply, with `ok` and the tool's `name`.

        Raises:
            ValueError: A tool option is invalid.
            BorrilRpcError: The daemon rejected the tool or this connection
                cannot register tools.
        """
        tool_obj = _normalize_tool(tool_or_fn)
        return await self._cache_unless_rejected(
            self._send_register_tool(tool_obj), lambda: self.add_tool(tool_obj)
        )

    def _cache_plugin(
        self, plugin: Plugin, *, content: tuple[Any, ...] | None = None
    ) -> None:
        current = plugin._content() if content is None else content
        if self._plugin_contents.get(plugin.name) != current:
            self._plugin_contents[plugin.name] = current
            self._plugins_sent.discard(plugin.name)
        self._plugins[plugin.name] = plugin
        for t in plugin.tools:
            self.add_tool(t)
        for sk in [*plugin.skills, *plugin.pinned_skills]:
            self.add_skill(sk)

    async def register_plugin(self, plugin: Plugin) -> dict[str, Any]:
        """Registers a plugin, with its tools and skills, on the connected daemon.

        A plugin is sent once per connection: registering the same plugin
        again, for example from a second agent sharing this client, does
        nothing. A plugin that changed since this client last sent it, such
        as one loaded again from an edited directory, becomes a new version:
        templates registered afterwards enable it, and templates and
        sessions loaded before keep the version they have.

        Args:
            plugin: The plugin. Templates enable it by `plugin.name`.

        Returns:
            The daemon's reply.

        Raises:
            BorrilRpcError: The daemon rejected a tool, a skill or the plugin,
                for example because a plugin built into the daemon or loaded
                from WebAssembly has that name.
        """
        content = plugin._content()
        if (
            plugin.name in self._plugins_sent
            and self._plugin_contents.get(plugin.name) == content
        ):
            self._cache_plugin(plugin, content=content)
            return {"ok": True, "name": plugin.name, "changed": False}
        reply = await self._cache_unless_rejected(
            self._send_plugin(plugin),
            lambda: self._cache_plugin(plugin, content=content),
        )
        self._plugins_sent.add(plugin.name)
        return reply

    async def _send_plugin(self, plugin: Plugin) -> dict[str, Any]:
        for t in plugin.tools:
            await self.register_tool(t)
        for sk in [*plugin.skills, *plugin.pinned_skills]:
            await self.register_skill(sk)
        reply: dict[str, Any] = await self._rpc(
            "registry.register_plugin", plugin.to_wire()
        )
        return reply

    async def load_wasm_plugin(
        self, plugin: WasmPlugin | str | os.PathLike[str]
    ) -> WasmPlugin:
        """Loads a WebAssembly plugin into the connected daemon.

        The daemon compares the module's content and limits with the
        loaded version of the plugin its manifest names. The same content
        and limits, from any path, change nothing. Anything else becomes a
        new version of the plugin, which templates registered afterwards
        use, such as agents started after this call; agents already
        started keep the version they were registered with. The plugin is
        loaded again after a reconnect.

        Args:
            plugin: A `WasmPlugin` or the path to a `.wasm` file.

        Returns:
            The plugin, with `name` set from its manifest. Templates enable
            it by that name.

        Raises:
            BorrilRpcError: The file cannot be read, is not a valid plugin,
                a built-in or host plugin already has its name, or a limit is
                out of bounds.
        """
        wasm = plugin if isinstance(plugin, WasmPlugin) else WasmPlugin(plugin)
        await self._send_load_wasm_plugin(wasm)
        self._wasm_plugins.pop(wasm.path, None)
        self._wasm_plugins[wasm.path] = wasm
        return wasm

    def add_mcp_server(self, server: McpServer) -> None:
        """Queues an MCP server to register when the client connects.

        Args:
            server: The server to connect, as `register_mcp_server` does.
        """
        self._mcp_servers[server.name] = server

    async def register_mcp_server(self, server: McpServer) -> dict[str, Any]:
        """Connects the daemon to an MCP server and offers its tools to agents.

        The server becomes a plugin named `mcp-NAME`, which templates enable
        like any other plugin. It is registered again after a reconnect;
        the same settings keep the daemon's running connection.

        Args:
            server: The server to connect.

        Returns:
            The daemon's reply: `changed` is false when the same settings
            were already registered, and `tools` lists the qualified tool
            names when it connected.

        Raises:
            BorrilRpcError: The daemon could not reach the server, the
                server does not offer a listed tool, or a setting is
                invalid.
        """
        reply = await self._rpc("registry.register_mount", server.to_wire())
        self._mcp_servers[server.name] = server
        return reply

    async def _send_load_wasm_plugin(self, wasm: WasmPlugin) -> None:
        reply = await self._rpc("registry.load_wasm_plugin", wasm.to_wire())
        wasm.name = reply["name"]

    async def register_template(self, template: Template) -> dict[str, Any]:
        """Registers an agent template on the connected daemon.

        Replaces any template with the same id. A template is an immutable
        snapshot: new sessions use the new registration, while loaded sessions
        keep the snapshot they started with until they hibernate. An allowed
        tool given as a `Tool` is registered first and replaces another tool
        of its name; a `ToolGroup`, callable or name refers to tools that are
        registered already.

        Args:
            template: The template to register.

        Returns:
            The daemon's reply, with `ok` and the template's `id`.

        Raises:
            ValueError: A port has `has_verifier_gate=True` without a
                matching `@gate` handler, or an agent on this client has
                a different tool of the same name.
            TypeError: An `allowed_tools` entry is unsupported.
            BorrilRpcError: The daemon rejected the template, for example
                because it names an unregistered tool, skill or mount, or
                this connection cannot register templates.
        """
        self._validate_template_gates(template)
        for item in template.allowed_tools or []:
            if isinstance(item, Tool):
                await self._register_template_tool(item)
        return await self._send_template(template)

    async def _register_template_tool(self, given: Tool) -> None:
        held = self._tools.get(given.name)
        if held is given:
            return
        if held is not None and held.fn != given.fn and given.name in self._tool_owners:
            raise ValueError(
                f"an agent on this client already has a different tool named "
                f"{given.name!r}; agents and templates on one client share tools "
                "by name, so give the tools different names"
            )
        await self.register_tool(given)

    async def _send_template(
        self, template: Template, *, protocol_version: Optional[str] = None
    ) -> dict[str, Any]:
        self._validate_template_gates(template)
        for item in template.allowed_tools or []:
            if isinstance(item, Tool) and item.name not in self._tools:
                await self.register_tool(item)
        params = template.to_wire(self._resolve_template_tools(template))
        params["budget_policy"] = _fit_compaction(
            params["budget_policy"],
            protocol_version or self.negotiated_protocol_version,
        )
        return await self._cache_unless_rejected(
            self._rpc("registry.register_template", params),
            lambda: self._templates.__setitem__(template.id, template),
        )

    async def _send_upsert_template(
        self,
        template_id: str,
        params: dict[str, Any],
        *,
        protocol_version: Optional[str] = None,
    ) -> dict[str, Any]:
        if params.get("utility_model") is not None:
            self._require_protocol(
                "utility_model",
                SESSION_GRANT_AND_UTILITY_PROTOCOL,
                negotiated=protocol_version,
            )
        return await self._cache_unless_rejected(
            self._rpc(
                "template.upsert",
                _fit_compaction(
                    params, protocol_version or self.negotiated_protocol_version
                ),
            ),
            lambda: self._simple_templates.__setitem__(template_id, params),
        )

    async def upsert_template(
        self,
        *,
        id: str,
        model: str,
        instructions: str = "",
        tools: Optional[Sequence[str | Tool | Callable[..., Any]]] = None,
        skills: Optional[Sequence[str | Skill]] = None,
        pinned_skills: Optional[Sequence[str | Skill]] = None,
        fallback_model: Optional[str] = None,
        utility_model: Optional[str] = None,
        switchable_models: Optional[list[str]] = None,
        reasoning_effort: Optional[ReasoningEffort] = None,
        port_id: str = "chat",
        stream_mode: StreamMode = StreamMode.LIVE_TEXT,
        output_schema: Optional[dict[str, Any]] = None,
        max_steps_per_turn: Limit = None,
        max_turn_spend_usd: MoneyLimit = None,
        max_turn_model_calls: Limit = None,
        wrap_up_warning_at: Optional[float] = None,
        wrap_up_allowance_usd: Optional[float] = None,
        wrap_up_steps: Optional[int] = None,
        wrap_up_notice_amounts: Optional[bool] = None,
        max_subagent_depth: Limit = None,
        max_context_tokens: Optional[int] = None,
        compact_at_tokens: Optional[int] = _NOT_GIVEN,
        idle_evict_ms: Optional[int] = None,
        version: str = "0.1.0",
        time: Optional[TimeSettings] = None,
        plugins: Optional[Sequence[str | Plugin | WasmPlugin]] = None,
        subagents: Optional[list[str]] = None,
        manage_subagents: bool = False,
        commands: Optional[list[Command]] = None,
        disabled_commands: Optional[list[str]] = None,
        permission_mode: Optional[PermissionMode] = None,
        judge_model: Optional[str] = None,
        purpose: Optional[str] = None,
        base_prompt: PromptChoice = "default",
        project_instructions: Optional[Mapping[str, str]] = None,
        environment: PromptChoice = "default",
        surface: Optional[str] = None,
        notebook: Optional[Union[bool, NotebookConfig]] = None,
    ) -> dict[str, Any]:
        """Creates or replaces a template from a model and a list of tools.

        Tools and skills given as objects are registered first if needed, and
        replace others of the same name.

        Args:
            id: Template id that sessions are created from.
            model: Model as `provider/model`.
            instructions: System instructions.
            tools: Tools by name or object.
            skills: Skills the model loads on demand, by name or object.
            pinned_skills: Skills always included in the prompt.
            fallback_model: Model used when the primary model fails.
            utility_model: Model as `provider/model` that summarizes a
                transcript when the prompt cache has expired or the context
                overflowed. `None` uses the cheap model the catalog names for
                the primary model's provider.
            switchable_models: Models, as `provider/model`, that the host or
                the user may switch a session to with `switch_model`. The
                primary and fallback models are always allowed.
            reasoning_effort: Reasoning effort for models that support it.
            port_id: Name of the template's input port.
            stream_mode: How the reply is streamed.
            output_schema: JSON Schema the model is asked to answer with. It
                is added to the prompt and requested as strict structured
                output where the provider supports it. Borril does not
                validate the reply, so check `TurnReply.output` yourself.
            max_steps_per_turn: Most model calls in one turn. `None` leaves
                it to the daemon's profile: no limit in development, 50 in
                production. `UNLIMITED` lifts it.
            max_turn_spend_usd: Dollars one turn may spend across its
                subagents, the permission judge and compaction. `None` leaves
                it to the profile: $15 in development, $3 in production.
            max_turn_model_calls: Model calls one turn's whole subagent tree
                may make. `None` leaves it to the profile.
            wrap_up_warning_at: Share of the step and spend limits, from 0 to
                1, at which the turn's agents are told it is getting close to
                its limit. `None` leaves it to the profile.
            wrap_up_allowance_usd: Dollars the root agent may spend to wrap
                up once the turn reaches its spend limit. 0 stops strictly at
                the limit. `None` leaves it to the profile.
            wrap_up_steps: Extra model calls to wrap up once the turn reaches
                its step limit. `None` leaves it to the profile.
            wrap_up_notice_amounts: Whether the limit notices tell the model
                the dollar amounts. `None` leaves it to the profile.
            max_subagent_depth: How deep subagents may nest. `None` leaves it
                to the profile.
            max_context_tokens: The most context the agent uses, even on larger
                models. Left out together with `compact_at_tokens`, the daemon
                uses its defaults. Given alone, the agent compacts when this
                window is almost full.
            compact_at_tokens: Context size at which the agent compacts. `None`
                waits until the window is almost full. A daemon that speaks a
                protocol below 0.18 gets it as a smaller window instead.
            idle_evict_ms: Idle time before an instance hibernates.
            version: Template version.
            time: Scheduling tools, message stamps, the default time zone, a
                turn budget and proactive wakes. `None` keeps the defaults:
                stamps on, UTC, no scheduling tools.
            plugins: Plugins to enable, by name for plugins built into the
                daemon or already loaded, or as `Plugin` or `WasmPlugin`
                objects, which are registered or loaded first if needed.
            subagents: Template ids the model may delegate to with the built-in
                `spawn_subagent` tool.
            manage_subagents: Also give the model `list_subagents`,
                `resume_subagent` and `discard_subagent` for the subagents it
                spawned. Needs `subagents`. Spawning, resuming and discarding
                are mutating calls, so they are judged in `auto` and ask a
                person in `ask`.
            commands: Slash commands for the template. One with the name of a
                built-in, skill or plugin command replaces it. Handler
                commands are registered first if needed.
            disabled_commands: Names of commands to remove, whatever their
                source.
            permission_mode: Mode the template's sessions run in unless one
                has its own. `None` keeps the daemon's current default, which
                starts as `PermissionMode.AUTO`.
            judge_model: Model that judges calls in auto mode, as
                `provider/model`. `None` keeps the current one, which starts
                as the template's utility model.
            purpose: One line saying who the agent serves and what for,
                shown right after the base rules.
            base_prompt: The harness rules at the start of the system prompt:
                `"default"`, `"minimal"`, `"none"` or a `CustomPrompt`.
            project_instructions: Project or app instructions by source, such
                as `{"AGENTS.md": text}`, ranked below the base rules and
                `instructions`.
            environment: The environment block at the end of the system
                prompt: `"default"`, `"none"` or a `CustomPrompt`.
            surface: Where the agent is used, such as `"a chat app"`, named in
                the default environment block.

        Returns:
            The daemon's reply.

        Raises:
            ValueError: Two handler commands' names differ only in `-`, `_`
                or `.`, an agent on this client has a different tool of the
                same name, or `base_prompt` or `environment` is not a known
                mode or a `CustomPrompt`.
            BorrilRpcError: The daemon rejected the template, for example
                because it names an unregistered tool or skill.
            BorrilProtocolError: `utility_model` is set and the daemon
                speaks a protocol below 0.17.
        """
        if utility_model is not None:
            self._require_protocol("utility_model", SESSION_GRANT_AND_UTILITY_PROTOCOL)
        tool_names: list[str] = []
        for item in tools or []:
            if isinstance(item, str):
                tool_names.append(item)
            elif isinstance(item, Tool):
                await self._register_template_tool(item)
                tool_names.append(item.name)
            elif callable(item):
                t = Tool(item)
                held = self._tools.get(t.name)
                if held is None or held.fn != t.fn:
                    await self._register_template_tool(t)
                tool_names.append(t.name)
            else:
                raise TypeError(f"Unsupported tool entry: {item!r}")
        skill_names = {
            "available_skills": [await self._skill_name(sk) for sk in skills or []],
            "pinned_skills": [await self._skill_name(sk) for sk in pinned_skills or []],
        }

        params: dict[str, Any] = {
            "id": id,
            "model": model,
            "instructions": instructions,
            "tools": tool_names,
            "port_id": port_id,
            "stream_mode": stream_mode.value,
            "version": version,
        }
        params.update({k: v for k, v in skill_names.items() if v})
        params.update(
            prompt_to_wire(
                base_prompt=base_prompt,
                purpose=purpose,
                project_instructions=project_instructions,
                environment=environment,
                surface=surface,
            )
        )
        plugin_names: list[str] = []
        for entry in plugins or []:
            if isinstance(entry, Plugin):
                await self.register_plugin(entry)
                plugin_names.append(entry.name)
            elif isinstance(entry, WasmPlugin):
                loaded = await self.load_wasm_plugin(entry)
                plugin_names.append(str(loaded.name))
            elif isinstance(entry, str):
                plugin_names.append(entry)
            else:
                raise TypeError(f"Unsupported plugin entry: {entry!r}")
        if plugin_names:
            params["plugins"] = plugin_names
        if notebook is not None:
            params["notebook"] = (
                notebook.to_wire()
                if isinstance(notebook, NotebookConfig)
                else bool(notebook)
            )
        if fallback_model is not None:
            params["fallback_model"] = fallback_model
        if utility_model is not None:
            params["utility_model"] = utility_model
        if switchable_models:
            params["switchable_models"] = list(switchable_models)
        if reasoning_effort is not None:
            params["reasoning_effort"] = reasoning_effort.value
        if output_schema is not None:
            params["output_schema"] = output_schema
        wrap_up = wrap_up_to_wire(
            wrap_up_warning_at,
            wrap_up_allowance_usd,
            wrap_up_steps,
            wrap_up_notice_amounts,
        )
        for key, wire_value in (
            *wrap_up.items(),
            (
                "max_steps_per_turn",
                limit_to_wire("max_steps_per_turn", max_steps_per_turn, minimum=1),
            ),
            (
                "max_turn_spend_microdollars",
                usd_to_wire("max_turn_spend_usd", max_turn_spend_usd),
            ),
            (
                "max_turn_model_calls",
                limit_to_wire("max_turn_model_calls", max_turn_model_calls, minimum=1),
            ),
            (
                "max_subagent_depth",
                limit_to_wire("max_subagent_depth", max_subagent_depth),
            ),
        ):
            if wire_value is not None:
                params[key] = wire_value
        if max_context_tokens is not None:
            params["max_context_tokens"] = max_context_tokens
        if compact_at_tokens is not _NOT_GIVEN:
            params["compact_at_tokens"] = compact_at_tokens
        if idle_evict_ms is not None:
            params["idle_evict_ms"] = idle_evict_ms
        if time is not None:
            params["time"] = time.to_wire()
        if permission_mode is not None:
            params["permission_mode"] = PermissionMode(permission_mode).value
        if judge_model is not None:
            params["judge_model"] = judge_model
        if subagents:
            params["subagents"] = list(subagents)
        if manage_subagents:
            params["manage_subagents"] = True
        if commands:
            handler_names = [c.handler.name for c in commands if c.handler]
            if len(set(handler_names)) != len(handler_names):
                raise ValueError(
                    "two handler commands differ only in '-', '_' or '.'; "
                    "rename one of them"
                )
            for cmd in commands:
                if cmd.handler is not None and (
                    self._tools.get(cmd.handler.name) is not cmd.handler
                ):
                    await self.register_tool(cmd.handler)
            params["commands"] = [cmd.to_wire() for cmd in commands]
        if disabled_commands:
            params["disabled_commands"] = list(disabled_commands)

        return await self._send_upsert_template(id, params)

    async def _skill_name(self, skill: str | Skill) -> str:
        if isinstance(skill, str):
            return skill
        if self._skills.get(skill.name) != skill:
            await self.register_skill(skill)
        return skill.name

    async def register_hooks(
        self,
        hooks: Optional[list[str]] = None,
        *,
        timeout_ms: Optional[int] = None,
        hook_timeouts_ms: Optional[dict[str, int]] = None,
        on_error: Optional[dict[str, str]] = None,
    ) -> dict[str, Any]:
        """Registers this client's hook handlers on the connected daemon.

        A reconnect repeats the last registration, with any handler added by
        `hook` since.

        Args:
            hooks: Hook names to enable; `None` enables every hook registered
                with `@hook`.
            timeout_ms: Default milliseconds the daemon waits for each hook
                handler; `None` uses the client's default of 15000.
            hook_timeouts_ms: Per-hook timeout overrides in milliseconds,
                merged with timeouts set in `@hook`.
            on_error: Per-hook failure policy, `"deny"` or `"allow"`, merged
                with policies set in `@hook`.

        Returns:
            The daemon's reply, with `ok`, the sorted `hooks` list and the
            default `timeout_ms`.

        Raises:
            ValueError: A hook name is not one of the supported hooks.
            BorrilRpcError: The daemon rejected the registration, for example
                an invalid policy or a connection that cannot register hooks.
        """
        hook_names = sorted(self._hooks.keys()) if hooks is None else list(hooks)
        for name in hook_names:
            if name not in VALID_HOOK_NAMES:
                raise ValueError(
                    f"unknown hook '{name}'; expected one of {sorted(VALID_HOOK_NAMES)}"
                )
        effective_timeout = self._hook_timeout_ms if timeout_ms is None else timeout_ms
        timeouts = dict(self._hook_timeouts)
        if hook_timeouts_ms:
            timeouts.update(hook_timeouts_ms)
        err_policies = dict(self._hook_on_error)
        if on_error:
            err_policies.update(on_error)

        params: dict[str, Any] = {"hooks": hook_names, "timeout_ms": effective_timeout}
        if timeouts:
            params["hook_timeouts_ms"] = timeouts
        if err_policies:
            params["on_error"] = err_policies
        self._hooks_unsent = False
        known = set(self._hooks)
        try:
            reply = await self._rpc("registry.register_hooks", params)
        except BaseException:
            self._hooks_unsent = True
            raise
        hook_names.extend(self._hooks.keys() - known - set(hook_names))
        self._hook_registration = {
            "hooks": None if hooks is None else hook_names,
            "timeout_ms": timeout_ms,
            "hook_timeouts_ms": dict(hook_timeouts_ms or {}),
            "on_error": dict(on_error or {}),
        }
        return reply

    async def _send_register_tool(self, tool_obj: Tool) -> dict[str, Any]:
        return await self._rpc(
            "registry.register_tool",
            {
                "name": tool_obj.name,
                "description": tool_obj.description,
                "params_schema": tool_obj.params_schema,
                "concurrency": tool_obj.concurrency,
                "trust": tool_obj.trust.value,
                "deferred": tool_obj.deferred,
                "timeout_ms": tool_obj.timeout_ms,
                "permission": tool_obj.permission.value,
                "recovery": tool_obj.recovery.value,
            },
        )

    async def daemon_stats(self) -> dict[str, Any]:
        """Returns runtime statistics of the connected daemon.

        Returns:
            The daemon's reply, with `status` (`"ok"` or `"draining"`),
            `ready` (whether it can serve its agents), `not_ready` (why not,
            or `None`), `recovery` (the sessions whose stored messages can't
            run, by agent and reason; `None` on a scoped connection),
            `profile`, `version`, `protocol_version`, `daemon_boot_id`, `pid`,
            `uptime_ms`, `connected_peers`, `callback_peer_id`,
            `resident_instances`, `active_turns`, `active_subagents`,
            `pending_host_callbacks`, `max_inflight_requests` (the
            per-connection request limit), `reaped_orphans`, `active_hooks`,
            `registered_counts` and `host_pools` (each pool's members, with
            their registration digest and calls in flight).

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._rpc("daemon.stats", {})

    async def registry_list(
        self, *, include: Optional[list[str]] = None
    ) -> dict[str, Any]:
        """Lists what the connected daemon has registered.

        Args:
            include: Section names to include, or `None` for all standard
                sections. Sections are `providers`, `skills`, `tools`,
                `mounts`, `templates`, `plugins`, `pricing` and `hooks`;
                `catalog` adds the model catalog providers.

        Returns:
            A dictionary keyed by section name with lists of entries.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {}
        if include is not None:
            params["include"] = include
        return await self._rpc("registry.list", params)

    async def list_instances(
        self,
        *,
        template_id: Optional[str] = None,
        lifecycle: Optional[str] = None,
        resident_only: bool = False,
        limit: int = 100,
        offset: int = 0,
        key: Optional[str] = None,
    ) -> list[InstanceState]:
        """Lists stored sessions, most recently active first.

        A scoped connection lists only the sessions in its scope.

        Args:
            template_id: Only sessions of this template.
            lifecycle: Only sessions in this lifecycle, such as `"active"` or
                `"hibernated"`.
            resident_only: Only sessions currently loaded in memory.
            limit: Most sessions to return.
            offset: Number of sessions to skip.
            key: Only sessions with exactly this key, such as one user's
                pending approvals with `lifecycle="suspended"`.

        Returns:
            Each session's state, as `inspect` reports it in `instance`.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {
            "resident_only": resident_only,
            "limit": limit,
            "offset": offset,
        }
        if template_id is not None:
            params["template_id"] = template_id
        if lifecycle is not None:
            params["lifecycle"] = lifecycle
        if key is not None:
            params["key"] = key
        res = await self._rpc("instance.list", params)
        return [InstanceState.from_wire(i) for i in res.get("instances", [])]

    async def instance_history(
        self,
        instance_id: str,
        *,
        after_seq: int = 0,
        limit: int = 100,
    ) -> HistoryPage:
        """Returns a session's stored history entries after a position.

        Clients and observers receive user messages and steers with
        credentials masked.

        Args:
            instance_id: Instance as `template_id:key`.
            after_seq: Return entries after this history position.
            limit: Most entries to return.

        Returns:
            The entries and the position to read the next page after.

        Raises:
            BorrilRpcError: The daemon rejected the request, for example an
                invalid instance id.
        """
        res = await self._rpc(
            "instance.history",
            {"instance_id": instance_id, "after_seq": after_seq, "limit": limit},
        )
        return HistoryPage.from_wire(res)

    async def query_traces(
        self,
        *,
        instance_id: Optional[str] = None,
        root_turn_id: Optional[str] = None,
        turn_id: Optional[str] = None,
        event_type: Optional[str] = None,
        since_ms: Optional[int] = None,
        until_ms: Optional[int] = None,
        after_id: Optional[int] = None,
        limit: int = 100,
    ) -> dict[str, Any]:
        """Queries stored model-call traces.

        Args:
            instance_id: Only traces of this instance.
            root_turn_id: Only traces of this root turn, subagents included.
            turn_id: Only traces of this turn.
            event_type: Only traces of this event type.
            since_ms: Only traces created at or after this epoch time in
                milliseconds.
            until_ms: Only traces created at or before this epoch time in
                milliseconds.
            after_id: Only traces with an id greater than this, for paging.
            limit: Most traces to return.

        Returns:
            `{"traces": [...], "next_after_id": int | None}` where each trace
            has its id, instance and turn ids, step index, event type,
            provider, model, token counts, cost, latency, payload and creation
            time.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {"limit": limit}
        for k, v in (
            ("instance_id", instance_id),
            ("root_turn_id", root_turn_id),
            ("turn_id", turn_id),
            ("event_type", event_type),
            ("since_ms", since_ms),
            ("until_ms", until_ms),
            ("after_id", after_id),
        ):
            if v is not None:
                params[k] = v
        return await self._rpc("trace.query", params)

    async def metrics_summary(
        self,
        *,
        instance_id: Optional[str] = None,
        template_id: Optional[str] = None,
        root_turn_id: Optional[str] = None,
        since_ms: Optional[int] = None,
        until_ms: Optional[int] = None,
        group_by: Optional[str] = None,
    ) -> dict[str, Any]:
        """Summarizes model usage and cost from stored traces.

        Args:
            instance_id: Only usage of this instance.
            template_id: Only usage of sessions of this template.
            root_turn_id: Only usage of this root turn, subagents included.
            since_ms: Only usage created at or after this epoch time in
                milliseconds.
            until_ms: Only usage created at or before this epoch time in
                milliseconds.
            group_by: Group breakdown dimension: `"model"`, `"provider"` or
                `"instance"`.

        Returns:
            Totals with `total_calls`, token counts, `cache_hit_rate`,
            `avg_latency_ms`, `cost_microdollars` and `total_cost_usd`, and
            `groups` with the same metrics per key when `group_by` is set.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {}
        for k, v in (
            ("instance_id", instance_id),
            ("template_id", template_id),
            ("root_turn_id", root_turn_id),
            ("since_ms", since_ms),
            ("until_ms", until_ms),
            ("group_by", group_by),
        ):
            if v is not None:
                params[k] = v
        return await self._rpc("metrics.summary", params)

    async def get_artifact(
        self,
        artifact_id: str,
        *,
        byte_offset: int = 0,
        max_bytes: int = 1024 * 1024,
    ) -> dict[str, Any]:
        """Returns one stored artifact, or a byte range of its content.

        Args:
            artifact_id: Id of the artifact.
            byte_offset: Byte offset in the content to start at.
            max_bytes: Most content bytes to return.

        Returns:
            `{"found": False, "artifact": None}` when there is no such
            artifact, else `{"found": True, "artifact": {...}}` with the
            artifact's metadata and `content`, `byte_offset`, `truncated` and
            `next_offset`.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._rpc(
            "artifact.get",
            {
                "artifact_id": artifact_id,
                "byte_offset": byte_offset,
                "max_bytes": max_bytes,
            },
        )

    async def list_artifacts(
        self,
        instance_id: str,
        *,
        turn_id: Optional[str] = None,
        limit: int = 100,
    ) -> list[dict[str, Any]]:
        """Lists the artifacts stored for a session.

        Args:
            instance_id: Instance as `template_id:key`.
            turn_id: Only artifacts of this turn.
            limit: Most artifacts to return.

        Returns:
            Each artifact's summary dictionary with its ids, content type,
            byte length, sha256 and creation time.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {"instance_id": instance_id, "limit": limit}
        if turn_id is not None:
            params["turn_id"] = turn_id
        res = await self._rpc("artifact.list", params)
        return list(res.get("artifacts", []))

    async def prewarm(self, instance_id: str) -> dict[str, Any]:
        """Loads a session into memory ahead of its first message.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            The daemon's reply, with `status` set to `"ready"`.

        Raises:
            BorrilRpcError: The instance id is invalid or the session could
                not be loaded.
        """
        return await self._rpc("instance.prewarm", {"instance_id": instance_id})

    async def dispatch(
        self,
        instance_id: str,
        port: str,
        payload: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        stream_id: Optional[str] = None,
        deliver: Optional[str] = None,
    ) -> str:
        """Queues a message for a session's input port and returns its turn id.

        The turn runs asynchronously; follow its events with a subscription,
        `dispatch_stream` or `wait_turn`.

        Args:
            instance_id: Instance as `template_id:key`.
            port: The template's input port.
            payload: The message or structured input payload.
            attachments: Images, PDFs or text files sent with the message.
            host_truth: Host-provided facts the model should treat as true.
            idempotency_key: Deduplicates retries of the same message.
            subscribe_deltas: Also forward text and reasoning deltas.
            stream_id: Tag the turn's events with this stream id.
            deliver: `"caller"` sends the turn's events to this connection,
                tagged with `stream_id` when one is given; `"none"` sends
                none. Defaults to `"caller"` with a `stream_id` and `"none"`
                without one, so a subscription sees each event once.

        Returns:
            The new turn's id.

        Raises:
            BorrilRpcError: The daemon rejected the dispatch, for example an
                invalid instance id, a conflicting idempotency key or a
                session being deleted.
            BorrilDailyLimitError: The user reached their daily spend cap.
        """
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "port_id": port,
            "payload": payload,
            "subscribe_deltas": subscribe_deltas,
        }
        _route_turn_events(params, stream_id, deliver)
        if attachments:
            params["attachments"] = [a.to_wire() for a in attachments]
        if host_truth is not None:
            params["host_truth"] = host_truth
        if idempotency_key is not None:
            params["idempotency_key"] = idempotency_key
        res = await self._rpc("instance.dispatch", params)
        return str(res["turn_id"])

    async def dispatch_line(
        self,
        instance_id: str,
        port: str,
        text: str,
        *,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        stream_id: Optional[str] = None,
        deliver: Optional[str] = None,
    ) -> dict[str, Any]:
        """Sends a line a user typed, running it as a command if it is one.

        Only lines sent this way are read as commands. Text that reaches the
        session any other way, such as a plain dispatch, a scheduled wake or
        a tool result, is never a command, even when it starts with `/`.

        Args:
            instance_id: Instance as `template_id:key`.
            port: The template's input port.
            text: The line as the user typed it.
            idempotency_key: Deduplicates retries of the same line.
            subscribe_deltas: Also stream text and reasoning deltas.
            stream_id: Tag the turn's events with this stream id.
            deliver: `"caller"` sends the turn's events to this connection,
                tagged with `stream_id` when one is given; `"none"` sends
                none. Defaults to `"caller"` with a `stream_id` and `"none"`
                without one, so a subscription sees each event once.

        Returns:
            `{"turn_id": ...}` when the line started a turn, or
            `{"turn_id": None, "command": CommandResult}` when it ran a
            session, handler or UI command.

        Raises:
            BorrilRpcError: The line names an unknown command, chains a command
                that must stand alone, or its arguments are invalid.
        """
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "port_id": port,
            "payload": {"message": text},
            "subscribe_deltas": subscribe_deltas,
            "parse_commands": True,
        }
        _route_turn_events(params, stream_id, deliver)
        if idempotency_key is not None:
            params["idempotency_key"] = idempotency_key
        return await self._rpc("instance.dispatch", params, wait=True)

    async def command_list(
        self,
        *,
        template_id: Optional[str] = None,
        instance_id: Optional[str] = None,
    ) -> list[CommandInfo]:
        """Lists the slash commands of a template or of a session's template.

        Args:
            template_id: The template.
            instance_id: A session, as `template_id:key`; its template's
                current commands are listed.

        Returns:
            Every command, sorted by name, built-ins and skills included.

        Raises:
            BorrilRpcError: Neither argument was given, or the template is
                not registered. With both, `template_id` is used.
        """
        params: dict[str, Any] = {}
        if template_id is not None:
            params["template_id"] = template_id
        if instance_id is not None:
            params["instance_id"] = instance_id
        res = await self._rpc("command.list", params)
        return list(res.get("commands") or [])

    async def command_invoke(
        self, instance_id: str, name: str, args: Any = None
    ) -> CommandResult:
        """Runs a session, handler or UI command by name.

        Prompt and skill commands start a turn, so send them with
        `dispatch_line` instead.

        Args:
            instance_id: Instance as `template_id:key`.
            name: Command name without the `/`.
            args: Arguments matching the command's `args_schema`.

        Returns:
            The command's result.

        Raises:
            BorrilRpcError: The command is unknown, starts a turn, or its
                arguments are invalid.
        """
        params: dict[str, Any] = {"instance_id": instance_id, "name": name}
        if args is not None:
            params["args"] = args
        res = await self._rpc("command.invoke", params, wait=True)
        return res

    async def undo(self, instance_id: str, *, turns: int = 1) -> dict[str, Any]:
        """Takes back the last turns of an instance.

        Args:
            instance_id: Instance as `template_id:key`.
            turns: How many of the latest turns to take back.

        Returns:
            The report described in `Session.undo`.

        Raises:
            BorrilRpcError: The turns cannot be undone now.
        """
        return await self._rpc(
            "instance.undo", {"instance_id": instance_id, "turns": turns}
        )

    async def redo(self, instance_id: str) -> dict[str, Any]:
        """Brings back the turns the last undo took back.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            The report described in `Session.undo`.

        Raises:
            BorrilRpcError: There is nothing to redo, or the instance is busy.
        """
        return await self._rpc("instance.redo", {"instance_id": instance_id})

    async def checkpoints(self, instance_id: str) -> list[dict[str, Any]]:
        """Lists the turns of an instance whose files can be restored.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            The checkpoints described in `Session.checkpoints`.

        Raises:
            BorrilRpcError: The agent keeps no file checkpoints, or they can't
                work here. `data["checkpoint"]` is `"unavailable"`.
        """
        res = await self._rpc("instance.checkpoints", {"instance_id": instance_id})
        return list(res["checkpoints"])

    async def restore_files(
        self,
        instance_id: str,
        *,
        to: Optional[dict[str, str]] = None,
        dry_run: bool = False,
        force: Optional[list[str]] = None,
    ) -> dict[str, Any]:
        """Puts an instance's project files back to a checkpoint.

        Args:
            instance_id: Instance as `template_id:key`.
            to: `{"turn_id": ..., "side": "before" | "after"}`, or `None` to
                follow the conversation's head.
            dry_run: Only report what would change.
            force: Paths to restore even though they changed outside the agent.

        Returns:
            The plan described in `Session.restore_files`.

        Raises:
            BorrilRpcError: See `Session.restore_files`.
        """
        params: dict[str, Any] = {"instance_id": instance_id, "dry_run": dry_run}
        if to is not None:
            params["to"] = to
        if force:
            params["force"] = list(force)
        return await self._rpc("instance.restore_files", params)

    async def edit(
        self,
        instance_id: str,
        turn_id: str,
        port: str,
        payload: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        subscribe_deltas: bool = True,
        stream_id: Optional[str] = None,
        deliver: Optional[str] = None,
    ) -> dict[str, Any]:
        """Replaces the user message of an earlier turn and starts the new turn.

        Args:
            instance_id: Instance as `template_id:key`.
            turn_id: The turn whose user message is replaced.
            port: Port of the new message.
            payload: The new message.
            attachments: Files or images sent with the message.
            host_truth: The host's current state for the model.
            subscribe_deltas: Also forward text and reasoning deltas.
            stream_id: Tag the new turn's events with this stream id.
            deliver: `"caller"` sends the turn's events to this connection,
                tagged with `stream_id` when one is given; `"none"` sends
                none. Defaults to `"caller"` with a `stream_id` and `"none"`
                without one, so a subscription sees each event once.

        Returns:
            `turn_id` of the new turn and `undone`, the report `undo` returns.

        Raises:
            BorrilRpcError: The turn cannot be edited now.
        """
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "turn_id": turn_id,
            "port_id": port,
            "payload": payload,
            "subscribe_deltas": subscribe_deltas,
        }
        _route_turn_events(params, stream_id, deliver)
        if attachments:
            params["attachments"] = [a.to_wire() for a in attachments]
        if host_truth is not None:
            params["host_truth"] = host_truth
        return await self._rpc("instance.edit", params)

    async def subscribe(
        self,
        instance_id: str,
        *,
        after_seq: int = 0,
        turn_id: Optional[str] = None,
        subscribe_deltas: bool = True,
        until_terminal: bool = False,
        stream_id: Optional[str] = None,
    ) -> dict[str, Any]:
        """Subscribes to a session's events on the connected daemon.

        Creates a daemon subscription whose events are forwarded on this
        connection, optionally tagged with `stream_id`; call `unsubscribe`
        with the returned `subscription_id` when done.

        Args:
            instance_id: Instance as `template_id:key`.
            after_seq: Replay stored events after this sequence number first;
                `0` starts from the beginning.
            turn_id: Only events of this turn.
            subscribe_deltas: Also forward text and reasoning deltas.
            until_terminal: Stop after the first turn ends or suspends.
            stream_id: Stream that receives the events, or `None`.

        Returns:
            The daemon's reply, with `subscription_id`, `instance_id`,
            `after_seq`, `latest_seq`, `oldest_seq`, `active_turn_id` and
            `active_turn`, the running turn's state, tool and text, or `None`
            when the session is idle.

        Raises:
            BorrilRpcError: The daemon rejected the subscription. See
                `events_since` for expired and invalid cursor codes.
        """
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "after_seq": after_seq,
            "subscribe_deltas": subscribe_deltas,
            "until_terminal": until_terminal,
        }
        if turn_id is not None:
            params["turn_id"] = turn_id
        if stream_id is not None:
            params["stream_id"] = stream_id
        return await self._rpc("instance.subscribe", params)

    async def watch(self, instance_id: str) -> AsyncGenerator[WatchEvent, None]:
        """Follows every event of an instance, whatever started the work.

        Turns started by any client, scheduled and proactive turns, compaction, answers to
        approvals and permission mode changes all arrive, as the runtime's events
        with a `type` such as `"message_delta"` or `"interaction_answered"`.

        Args:
            instance_id: The instance to follow, as `template_id:key`.

        Yields:
            A `WatchEvent` for each live update until the connection closes
            or you call `aclose()`.

        Raises:
            BorrilRpcError: The daemon refused, for example because the instance
                id is malformed.
        """
        watch = _WatchSlot(queue=asyncio.Queue())
        self._watches.setdefault(instance_id, []).append(watch)
        try:
            reply = await self._rpc("instance.watch", {"instance_id": instance_id})
            watch.watch_id = reply.get("watch_id")
            while True:
                event = await watch.queue.get()
                if isinstance(event, _StreamClosed):
                    watch.watch_id = None
                    return
                yield WatchEvent.from_wire(event)
        finally:
            watches = self._watches.get(instance_id, [])
            if watch in watches:
                watches.remove(watch)
                if not watches:
                    self._watches.pop(instance_id, None)
            if watch.watch_id is not None and not self._closing:
                try:
                    await self.unsubscribe(watch.watch_id)
                except Exception:
                    pass

    async def unsubscribe(self, subscription_id: str) -> dict[str, Any]:
        """Cancels a subscription created by `subscribe`.

        Args:
            subscription_id: The subscription id returned by `subscribe`.

        Returns:
            The daemon's reply, with `ok` and `removed`; `removed` is `False`
            when no subscription with that id belongs to this connection.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._rpc(
            "instance.unsubscribe", {"subscription_id": subscription_id}
        )

    async def subscribe_stream(
        self,
        instance_id: str,
        *,
        after_seq: int = 0,
        turn_id: Optional[str] = None,
        subscribe_deltas: bool = True,
        until_terminal: bool = False,
        idle_timeout: Optional[float] = None,
        snapshot: bool = False,
    ) -> AsyncGenerator[BorrilEvent, None]:
        """Yields an instance's stored and live events, oldest first.

        Most hosts want `Agent.on_reply` instead, which delivers the replies of
        turns the host did not start.

        Args:
            instance_id: Instance as `template_id:key`.
            after_seq: Replay stored events after this sequence number first;
                `0` replays the whole history.
            turn_id: Only events of this turn.
            subscribe_deltas: Also yield text and reasoning deltas.
            until_terminal: Stop after the first turn ends or suspends.
            idle_timeout: Seconds without an event, while no turn runs or waits
                in the queue, before giving up with `TimeoutError`. A
                subscription for one turn or `until_terminal` defaults to the
                client's `stream_idle_timeout`; one that waits for any number of
                future turns never times out unless this is set.
            snapshot: First yield an `instance.subscribed` event whose `data` is
                the daemon's subscribe reply, with `latest_seq`, `oldest_seq`
                and `active_turn`, as soon as the subscription is in place.
                Text deltas that `active_turn.text` already holds are not
                yielded again. After an automatic reconnect another
                `instance.subscribed` comes: replace the text you show with
                its `active_turn.text`. Without `snapshot`, a reconnect during
                a turn yields a `stream.gap` event whose `kind` is
                `reconnected` instead, because text written meanwhile is lost.

        Yields:
            Each event.

        Raises:
            BorrilRpcError: The daemon refused the cursor, as `subscribe`
                describes, also when resubscribing after a reconnect, for
                example because the session was deleted meanwhile.
            TimeoutError: The subscription was idle for `idle_timeout`.
            ConnectionError: The connection closed and could not be restored.
        """
        slot = _SubscriberSlot(
            queue=asyncio.Queue(),
            limit=self.stream_queue_size,
            turn_id=turn_id,
            subscribe_deltas=subscribe_deltas,
            until_terminal=until_terminal,
            after_seq=after_seq,
            snapshot=snapshot,
        )
        self._subscribe_slot(instance_id, slot)
        waits_for_turns = turn_id is None and not until_terminal
        effective_timeout = (
            idle_timeout
            if idle_timeout is not None or waits_for_turns
            else self.stream_idle_timeout
        )
        try:
            res = await self.subscribe(
                instance_id,
                after_seq=after_seq,
                turn_id=turn_id,
                subscribe_deltas=subscribe_deltas,
                until_terminal=until_terminal,
                stream_id=slot.stream_id,
            )
            sub_id = res.get("subscription_id")
            if sub_id is not None and slot.subscription_id is None:
                slot.subscription_id = str(sub_id)
            shown = _snapshot_event(instance_id, res)
            if snapshot:
                yield shown
            async for item in self._consume_stream(
                slot,
                instance_id,
                idle_timeout=effective_timeout,
                close_message="connection closed before stream completed",
            ):
                if item.type == "instance.subscribed":
                    shown = item
                elif snapshot and _already_shown(item, shown):
                    continue
                yield item
        finally:
            await self._teardown_slot(instance_id, slot)

    async def _consume_stream(
        self,
        slot: _SubscriberSlot,
        instance_id: str,
        *,
        idle_timeout: Optional[float],
        close_message: str,
    ) -> AsyncGenerator[BorrilEvent, None]:
        while True:
            item = await self._next_stream_item(
                slot.queue, instance_id, idle_timeout, slot.turn_id
            )
            if isinstance(item, _StreamClosed):
                if item.error is not None:
                    raise item.error
                raise ConnectionError(close_message)
            if (
                slot.turn_id
                and item.turn_id
                and item.turn_id != slot.turn_id
                and item.type != "instance.subscribed"
            ):
                continue
            yield item
            if slot.until_terminal and item.is_terminal:
                break

    async def _queue_get(
        self,
        queue: asyncio.Queue[BorrilEvent | _StreamClosed],
        timeout: Optional[float],
    ) -> BorrilEvent | _StreamClosed:
        if timeout is None or not queue.empty():
            return await queue.get()
        try:
            return await asyncio.wait_for(queue.get(), timeout=timeout)
        except asyncio.TimeoutError as exc:
            raise TimeoutError(f"no event within {timeout:g} seconds") from exc

    async def dispatch_stream(
        self,
        instance_id: str,
        port: str,
        payload: Any,
        *,
        attachments: Optional[list[ContentPart]] = None,
        host_truth: Optional[dict[str, Any]] = None,
        idempotency_key: Optional[str] = None,
        subscribe_deltas: bool = True,
        idle_timeout: Optional[float] = None,
    ) -> AsyncGenerator[BorrilEvent, None]:
        """Dispatches a message and yields the events of its turn.

        Registers a temporary subscription, dispatches with
        `subscribe_deltas` and yields `BorrilEvent`s for the new turn until a
        terminal event (`is_terminal`). The subscription is removed when the
        stream ends or closes.

        Args:
            instance_id: Instance as `template_id:key`.
            port: The template's input port.
            payload: The message or structured input payload.
            attachments: Images, PDFs or text files sent with the message.
            host_truth: Host-provided facts the model should treat as true.
            idempotency_key: Deduplicates retries of the same message.
            subscribe_deltas: Also yield text and reasoning deltas.
            idle_timeout: Seconds without an event before checking whether
                the turn still runs or is queued; defaults to the client's
                `stream_idle_timeout`.

        Yields:
            Each `BorrilEvent` of the turn, including its terminal event.

        Raises:
            BorrilRpcError: The daemon rejected the dispatch.
            BorrilDailyLimitError: The user reached their daily spend cap.
            TimeoutError: The stream was idle and the turn is no longer
                running or queued.
            ConnectionError: The connection closed before the turn completed.
        """

        slot = _SubscriberSlot(
            queue=asyncio.Queue(),
            limit=self.stream_queue_size,
            subscribe_deltas=subscribe_deltas,
            until_terminal=True,
        )
        self._subscribe_slot(instance_id, slot)
        effective_timeout = (
            self.stream_idle_timeout if idle_timeout is None else idle_timeout
        )
        try:
            turn_id = await self.dispatch(
                instance_id,
                port,
                payload,
                attachments=attachments,
                host_truth=host_truth,
                idempotency_key=idempotency_key,
                subscribe_deltas=subscribe_deltas,
                stream_id=slot.stream_id,
            )
            slot.turn_id = turn_id
            async for item in self._consume_stream(
                slot,
                instance_id,
                idle_timeout=effective_timeout,
                close_message="connection closed before turn completed",
            ):
                yield item
        finally:
            await self._teardown_slot(instance_id, slot)

    async def wait_turn(
        self,
        instance_id: str,
        turn_id: str,
        *,
        after_seq: int = 0,
        poll_interval: float = 0.2,
        timeout: float = 120.0,
    ) -> EventRecord:
        """Waits for a turn to finish or suspend by polling its stored events.

        Polls `events_since` from `after_seq` until it finds a stored
        `turn.completed`, `turn.failed`, `turn.gate_failed` or
        `turn.suspended` record for `turn_id`.

        Args:
            instance_id: Instance as `template_id:key`.
            turn_id: The turn to wait for.
            after_seq: Only scan events after this sequence number.
            poll_interval: Seconds between polls.
            timeout: Seconds to wait before giving up.

        Returns:
            The stored event record for the turn's terminal or suspension
            event.

        Raises:
            TimeoutError: No such event was stored within `timeout` seconds.
            BorrilRpcError: The daemon rejected a poll request.
        """

        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        cursor = after_seq
        while True:
            page = await self.events_since(instance_id, after_seq=cursor, limit=500)
            for rec in page.events:
                cursor = max(cursor, rec.event_seq)
                if rec.turn_id == turn_id and rec.ends_turn:
                    return rec
            if loop.time() >= deadline:
                raise TimeoutError(
                    f"timed out waiting for terminal event on turn '{turn_id}'"
                )
            await asyncio.sleep(poll_interval)

    async def steer(self, instance_id: str, content: str) -> dict[str, Any]:
        """Adds a message to a running turn.

        Args:
            instance_id: Instance as `template_id:key`.
            content: The message for the model.

        Returns:
            The daemon's reply: `{"action": ..., "applied": bool}`. `applied`
            is `True` when the model will read the message in the current
            turn, and `False` when no turn could take it, such as when none is
            running or the turn is suspended.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._rpc(
            "instance.steer",
            {"instance_id": instance_id, "content": content},
        )

    async def cancel(
        self,
        instance_id: str,
        *,
        scope: str = "tree",
        turn_id: Optional[str] = None,
    ) -> CancelResult:
        """Cancels a session's running or suspended turn, or a queued one.

        Also cancels pending host callbacks for the instance.

        Args:
            instance_id: Instance as `template_id:key`.
            scope: `"tree"` cancels the current turn and all the session's
                running subagents; `"turn"` cancels the current turn and the
                subagents it is waiting for.
            turn_id: Cancel only this turn: running, suspended or queued.
                Any other turn, such as one that already finished, is left
                alone, and so is the session's running turn.

        Returns:
            Whether a turn was cancelled, and which.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        params: dict[str, Any] = {"instance_id": instance_id, "scope": scope}
        if turn_id is not None:
            params["turn_id"] = turn_id
        return CancelResult.from_wire(await self._rpc("instance.cancel", params))

    async def resume(
        self,
        instance_id: str,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        subscribe_deltas: bool = True,
        stream_id: Optional[str] = None,
        deliver: Optional[str] = None,
        idempotency_key: Optional[str] = None,
    ) -> ResumeResult:
        """Answers a suspended interaction and lets the turn continue.

        The first answer wins and is stored with who gave it. A retry with
        the winning answer's `idempotency_key` and the same decision returns
        its turn again, however long ago it won, so a request whose reply was
        lost can be sent again safely.

        Args:
            instance_id: Instance as `template_id:key`.
            interaction_id: The interaction the session is suspended on.
            decision: What to do, built with `ResumeDecision.approve()`,
                `.reject()`, `.edit()`, `.answer()` or `.approve_plan()`.
            subscribe_deltas: Also forward text and reasoning deltas.
            stream_id: Tag the resumed turn's events with this stream id.
            deliver: `"caller"` sends the turn's events to this connection,
                tagged with `stream_id` when one is given; `"none"` sends
                none. Defaults to `"caller"` with a `stream_id` and `"none"`
                without one, so a subscription sees each event once.
            idempotency_key: A key that makes a retried answer apply once.

        Returns:
            The resumed turn, and whether this was a retry of the winning
            answer.

        Raises:
            BorrilRpcError: The interaction was already answered
                (`ALREADY_ANSWERED_CODE`, with the winning answer in `data`),
                is not pending (`INTERACTION_NOT_PENDING_CODE`), was won
                with this `idempotency_key` and a different decision
                (`IDEMPOTENCY_CONFLICT_CODE`, with `idempotency_key` and
                `turn_id` in `data`), or the decision does not fit it.
            BorrilProtocolError: The decision grants a tool for the session
                and the daemon speaks a protocol below 0.17.
        """
        if decision.for_session:
            self._require_protocol(
                "ResumeDecision.approve_for_session",
                SESSION_GRANT_AND_UTILITY_PROTOCOL,
            )
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "interaction_id": interaction_id,
            "decision": decision.to_wire(),
            "subscribe_deltas": subscribe_deltas,
        }
        _route_turn_events(params, stream_id, deliver)
        if idempotency_key is not None:
            params["idempotency_key"] = idempotency_key
        return ResumeResult.from_wire(await self._rpc("instance.resume", params))

    async def resume_stream(
        self,
        instance_id: str,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        subscribe_deltas: bool = True,
        idle_timeout: Optional[float] = None,
    ) -> AsyncGenerator[BorrilEvent, None]:
        """Resumes a suspended turn and yields the events of its resumed turn.

        Registers a temporary subscription, calls `resume` and yields the
        resumed turn's `BorrilEvent`s until a terminal event. The subscription
        is removed when the stream ends or closes.

        Args:
            instance_id: Instance as `template_id:key`.
            interaction_id: The interaction the session is suspended on.
            decision: What to do, built with `ResumeDecision.approve()`,
                `.reject()`, `.edit()`, `.answer()` or `.approve_plan()`.
            subscribe_deltas: Also yield text and reasoning deltas.
            idle_timeout: Seconds without an event before checking whether
                the turn still runs or is queued; defaults to the client's
                `stream_idle_timeout`.

        Yields:
            Each `BorrilEvent` of the resumed turn, including its terminal
            event.

        Raises:
            BorrilRpcError: The interaction is unknown or the decision does
                not fit it.
            TimeoutError: The stream was idle and the turn is no longer
                running or queued.
            ConnectionError: The connection closed before the turn completed.
        """

        slot = _SubscriberSlot(
            queue=asyncio.Queue(),
            limit=self.stream_queue_size,
            subscribe_deltas=subscribe_deltas,
            until_terminal=True,
        )
        self._subscribe_slot(instance_id, slot)
        effective_timeout = (
            self.stream_idle_timeout if idle_timeout is None else idle_timeout
        )
        try:
            res = await self.resume(
                instance_id,
                interaction_id,
                decision,
                subscribe_deltas=subscribe_deltas,
                stream_id=slot.stream_id,
            )
            slot.turn_id = res.turn_id or None
            async for item in self._consume_stream(
                slot,
                instance_id,
                idle_timeout=effective_timeout,
                close_message="connection closed before resumed turn completed",
            ):
                yield item
        finally:
            await self._teardown_slot(instance_id, slot)

    async def fork(
        self, source_instance_id: str, target_instance_id: str
    ) -> dict[str, Any]:
        """Copies a session's stored state and history into a new session.

        Args:
            source_instance_id: Instance to copy from, as `template_id:key`.
            target_instance_id: New instance, as `template_id:key`; it must
                not exist yet.

        Returns:
            The daemon's reply, `{"ok": True}`.

        Raises:
            BorrilRpcError: The source is missing, has an actively running
                turn or is being deleted, the target already exists, or an
                instance id is invalid.
        """
        return await self._rpc(
            "instance.fork",
            {
                "source_instance_id": source_instance_id,
                "target_instance_id": target_instance_id,
            },
        )

    async def events_since(
        self,
        instance_id: str,
        after_seq: int = 0,
        limit: int = 100,
    ) -> EventPage:
        """Returns a session's durable events after a sequence number.

        Durable events include turn endings, suspensions, answers to them,
        undo/redo and failed proactive checks.

        Args:
            instance_id: Instance as `template_id:key`.
            after_seq: Return events with a sequence number greater than this.
            limit: Most events to return.

        Returns:
            The events, each in the notification vocabulary, with
            `latest_seq`, the newest stored seq, and `oldest_seq`, the oldest
            one still stored. Page with `next_cursor`, the last event's
            `event_seq`, not `latest_seq`.

        Raises:
            BorrilRpcError: `CURSOR_EXPIRED_CODE` when `after_seq` points into
                events that are no longer stored, `CURSOR_INVALID_CODE` when it
                is past `latest_seq`, or another refusal.
        """
        res = await self._rpc(
            "instance.events_since",
            {"instance_id": instance_id, "after_seq": after_seq, "limit": limit},
        )
        return EventPage.from_wire(res)

    async def inspect(self, instance_id: str) -> InstanceInspection:
        """Reads a session's state without loading it into memory.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            Whether anything is stored, the session's state when it is, and
            how many of its subagents run now.

        Raises:
            BorrilRpcError: The daemon rejected the request, for example an
                invalid instance id.
        """
        res = await self._rpc("instance.inspect", {"instance_id": instance_id})
        return InstanceInspection.from_wire(res)

    async def _turn_in_progress(
        self, instance_id: str, turn_id: Optional[str] = None
    ) -> bool:
        try:
            res = await self.inspect(instance_id)
        except BorrilRpcError:
            return False
        if res.instance is None:
            return False
        inst = res.instance
        if inst.lifecycle == "suspended" or inst.suspended_interaction:
            if not turn_id:
                return False
            try:
                page = await self.events_since(
                    instance_id,
                    after_seq=max(inst.latest_event_seq - 1, 0),
                    limit=4,
                )
            except BorrilRpcError:
                return False
            if not page.events or page.events[-1].turn_id == turn_id:
                return False
        elif inst.active_turn:
            return True
        return (
            int(inst.raw.get("mailbox_queued") or 0) > 0
            or int(inst.raw.get("mailbox_claimed") or 0) > 0
        )

    async def _next_stream_item(
        self,
        queue: asyncio.Queue[BorrilEvent | _StreamClosed],
        instance_id: str,
        idle_timeout: Optional[float],
        turn_id: Optional[str] = None,
    ) -> BorrilEvent | _StreamClosed:
        while True:
            try:
                return await self._queue_get(queue, idle_timeout)
            except TimeoutError as idle:
                if await self._turn_in_progress(instance_id, turn_id):
                    continue
                grace = min(idle_timeout or _LATE_EVENT_GRACE, _LATE_EVENT_GRACE)
                try:
                    return await self._queue_get(queue, grace)
                except TimeoutError:
                    raise idle from None

    async def schedule_create(
        self,
        template_id: str,
        key: str,
        message: Any,
        *,
        at: Optional[datetime] = None,
        delay: Optional[Interval] = None,
        every: Optional[Interval] = None,
        port_id: Optional[str] = None,
    ) -> Schedule:
        """Creates a durable schedule that sends `message` to a session later.

        Args:
            template_id: Template of the target session.
            key: Key of the target session.
            message: Text, or a JSON payload as passed to `dispatch`.
            at: Time of the first firing.
            delay: Delay until the first firing, as a timedelta or seconds.
            every: Repeat interval, as a timedelta or seconds. Without `at` or `delay`,
                the first firing comes after one interval.
            port_id: Port that receives the message. Defaults to the template's port.

        Returns:
            The created schedule.

        Raises:
            ValueError: Both `at` and `delay` are given, or none of the three.
            BorrilRpcError: The daemon rejected the schedule, for example because the
                template is not registered or the interval is under one second.
        """
        params: dict[str, Any] = {
            "template_id": template_id,
            "key": key,
            "message": {"message": message} if isinstance(message, str) else message,
            **schedule_timing(at, delay, every),
        }
        if port_id is not None:
            params["port_id"] = port_id
        res = await self._rpc("schedule.create", params)
        return Schedule.from_wire(res["schedule"])

    async def schedule_list(self, template_id: str, key: str) -> list[Schedule]:
        """Lists a session's active schedules, soonest first.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            Active schedules, including wake-ups the agent set itself.
        """
        res = await self._rpc("schedule.list", {"template_id": template_id, "key": key})
        return [Schedule.from_wire(s) for s in res.get("schedules", [])]

    async def schedule_cancel(
        self, template_id: str, key: str, schedule_id: str
    ) -> bool:
        """Cancels a session's schedule so it never fires again.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            schedule_id: ID of the schedule to cancel.

        Returns:
            True if an active schedule was cancelled, False if none matched.
        """
        res = await self._rpc(
            "schedule.cancel",
            {"template_id": template_id, "key": key, "schedule_id": schedule_id},
        )
        return bool(res.get("cancelled"))

    async def client_token_issue(
        self,
        template_id: str,
        key: str,
        *,
        allow: Optional[Sequence[ClientPermission]] = None,
        show: Optional[Sequence[ClientDetail]] = None,
        ttl: Optional[Interval] = None,
        principal: Optional[str] = None,
        host_truth: Optional[Mapping[str, Any]] = None,
    ) -> ClientToken:
        """Issues a token that lets one user's client reach one session.

        The daemon stores only a hash of the token, so it can't be read again.

        Args:
            template_id: Template of the session.
            key: Key of the session, which doesn't have to exist yet.
            allow: What the client may do: `"read"` the conversation, `"send"`
                messages and answer questions, `"approve"` or reject tool calls.
                Defaults to `["read", "send"]`.
            show: What else the client may see: `"tools"` for the names of running
                tools, `"reasoning"`. Defaults to nothing.
            ttl: How long the token works, as a timedelta or seconds, from one
                minute to 24 hours. Defaults to 15 minutes.
            principal: Who holds the token, stored with what they send. Defaults
                to the principal of the request, or the session key.
            host_truth: Facts to send with each of the client's messages, as
                `host_truth` of `dispatch`, at most 16 KiB of JSON.

        Returns:
            The new token.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
            BorrilRpcError: The template isn't registered, or an argument is out
                of range.
        """
        self._require_protocol("client tokens", CLIENT_TOKEN_PROTOCOL)
        res = await self._rpc(
            "client_token.issue",
            {
                "template_id": template_id,
                "key": key,
                **client_token_params(allow, show, ttl, principal, host_truth),
            },
        )
        return ClientToken.from_wire(res)

    async def client_token_list(
        self, template_id: str, key: str
    ) -> list[ClientTokenInfo]:
        """Lists a session's client tokens that still work, oldest first.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            What each token allows, without the token itself.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
        """
        self._require_protocol("client tokens", CLIENT_TOKEN_PROTOCOL)
        res = await self._rpc(
            "client_token.list", {"template_id": template_id, "key": key}
        )
        return [ClientTokenInfo.from_wire(t) for t in res["tokens"]]

    async def client_token_revoke(
        self, template_id: str, key: str, token_id: Optional[str] = None
    ) -> int:
        """Revokes a session's client tokens, so they stop working at once.

        A turn that runs already goes on.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            token_id: ID of the one token to revoke. Without it, all of the
                session's tokens are revoked.

        Returns:
            How many working tokens were revoked.

        Raises:
            BorrilProtocolError: The daemon is too old for client tokens.
        """
        self._require_protocol("client tokens", CLIENT_TOKEN_PROTOCOL)
        params = {"template_id": template_id, "key": key}
        if token_id is not None:
            params["token_id"] = token_id
        res = await self._rpc("client_token.revoke", params)
        return int(res["revoked"])

    async def subagent_list(self, template_id: str, key: str) -> list[Subagent]:
        """Lists the subagents a session's agent spawned, oldest first.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            The session's subagents with their task, status and latest outcome. A
            subagent whose run was interrupted is reported as `"stopped"`.
        """
        res = await self._rpc("subagent.list", {"template_id": template_id, "key": key})
        return [Subagent.from_wire(s) for s in res.get("subagents", [])]

    async def subagent_resume(
        self,
        template_id: str,
        key: str,
        subagent_id: str,
        message: Optional[str] = None,
        *,
        timeout: Optional[float] = None,
    ) -> SubagentResult:
        """Continues one of a session's subagents and waits for the run to end.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            subagent_id: ID of the subagent.
            message: Instructions for a new turn after the subagent's history. Without
                one, a stopped subagent continues its task, a waiting one asks for its
                approval again on the session, and a completed one returns its result.
            timeout: Seconds to wait for the run, or `None` to wait until it ends.
                With `ordered_requests`, the connection answers nothing else, such as
                the approval a waiting subagent asks for, until the run ends.

        Returns:
            How the run ended.

        Raises:
            BorrilRpcError: The session has no such subagent, it is already running, or
                the message is too long.
        """
        params: dict[str, Any] = {
            "template_id": template_id,
            "key": key,
            "subagent_id": subagent_id,
        }
        if message is not None:
            params["message"] = message
        res = await self._rpc(
            "subagent.resume", params, timeout=timeout, wait=timeout is None
        )
        return SubagentResult.from_wire(res)

    async def subagent_answer(
        self,
        template_id: str,
        key: str,
        subagent_id: str,
        interaction_id: str,
        decision: ResumeDecision,
        *,
        timeout: Optional[float] = None,
    ) -> SubagentResult:
        """Answers the approval a waiting subagent of a session asks for and waits for its run.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            subagent_id: ID of the subagent.
            interaction_id: ID of the approval it waits for.
            decision: Whether to approve, edit or reject the call.
            timeout: Seconds to wait for the run, or `None` to wait until it ends.
                With `ordered_requests`, the connection answers nothing else until
                the run ends.

        Returns:
            How the run ended.

        Raises:
            ValueError: `decision` grants the tool for the session, which a
                subagent's approval can't do.
            BorrilRpcError: The session has no such subagent, it isn't waiting for
                `interaction_id`, or a turn of the session still waits on it.
        """
        if decision.for_session:
            raise ValueError("a subagent's approval can't grant a tool for the session")
        res = await self._rpc(
            "subagent.answer",
            {
                "template_id": template_id,
                "key": key,
                "subagent_id": subagent_id,
                "interaction_id": interaction_id,
                "decision": decision.to_wire(),
            },
            timeout=timeout,
            wait=timeout is None,
        )
        return SubagentResult.from_wire(res)

    async def subagent_stop(self, template_id: str, key: str, subagent_id: str) -> bool:
        """Stops a running subagent of a session and keeps its work.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            subagent_id: ID of the subagent.

        Returns:
            True if the subagent was running and has stopped, False if it was not running.

        Raises:
            BorrilRpcError: The session has no such subagent.
        """
        res = await self._rpc(
            "subagent.stop",
            {"template_id": template_id, "key": key, "subagent_id": subagent_id},
        )
        return bool(res.get("stopped"))

    async def subagent_discard(
        self, template_id: str, key: str, subagent_id: str
    ) -> bool:
        """Deletes a subagent of a session, its own subagents and all of their work.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            subagent_id: ID of the subagent.

        Returns:
            True if the subagent was deleted, False if the session has no such subagent.
        """
        res = await self._rpc(
            "subagent.discard",
            {"template_id": template_id, "key": key, "subagent_id": subagent_id},
        )
        return bool(res.get("discarded"))

    async def set_timezone(
        self, template_id: str, key: str, timezone: Optional[str]
    ) -> Optional[str]:
        """Sets the time zone that stamps a session's future messages.

        The zone overrides the template's `TimeSettings.timezone` for this
        session. Stamps already in the history keep their zone. The session
        does not need to exist yet.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            timezone: IANA time zone such as `Europe/Berlin`, matched without
                regard to case, or `None` to fall back to the template's zone.

        Returns:
            The canonical zone name, or `None` when cleared.

        Raises:
            BorrilRpcError: The zone or the template is unknown.
        """
        res = await self._rpc(
            "instance.set_timezone",
            {"template_id": template_id, "key": key, "timezone": timezone},
        )
        return res.get("timezone")

    async def set_permission_mode(
        self, template_id: str, key: str, mode: Optional[PermissionMode]
    ) -> PermissionMode:
        """Sets the permission mode one session runs in.

        Only the host sets a mode; nothing the model, a tool or another
        session sends can change it. Undo, redo and edit keep it. The session
        does not need to exist yet.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            mode: The session's mode, or `None` to follow its template.

        Returns:
            The mode the session's next call is decided in.

        Raises:
            BorrilRpcError: The template is unknown or the session is being
                deleted.
        """
        res = await self._rpc(
            "instance.set_permission_mode",
            {
                "template_id": template_id,
                "key": key,
                "mode": None if mode is None else PermissionMode(mode).value,
            },
        )
        return PermissionMode(res["mode"])

    async def permission_mode(self, template_id: str, key: str) -> PermissionMode:
        """Returns the permission mode a session's next call is decided in.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            The session's own mode if the host set one, else its template's.
        """
        res = await self._rpc(
            "instance.permission_mode", {"template_id": template_id, "key": key}
        )
        return PermissionMode(res["mode"])

    async def template_permission_mode(self, template_id: str) -> PermissionMode:
        """Returns the permission mode a template's sessions default to.

        Args:
            template_id: The template.

        Returns:
            The mode sessions without one of their own are decided in.
        """
        res = await self._rpc("template.permission_mode", {"template_id": template_id})
        return PermissionMode(res["mode"])

    async def set_template_permission_mode(
        self,
        template_id: str,
        mode: PermissionMode,
        *,
        judge_model: Optional[str] = None,
    ) -> None:
        """Sets the permission mode a template's sessions default to.

        Loaded sessions pick it up at their next model call. The daemon keeps
        it in memory: pass `permission_mode` to `upsert_template` to have it
        set again whenever the template is registered.

        Args:
            template_id: The template.
            mode: Mode for sessions that have none of their own.
            judge_model: Model that judges calls in auto mode, as
                `provider/model`, or `None` to use the template's utility
                model.

        Raises:
            BorrilRpcError: `judge_model` is not `provider/model`.
        """
        await self._rpc(
            "template.set_permission_mode",
            {
                "template_id": template_id,
                "mode": PermissionMode(mode).value,
                "judge_model": judge_model,
            },
        )

    async def add_permission_rule(
        self,
        template_id: str,
        key: str,
        rule: str,
        *,
        scope: RuleScope = RuleScope.CONVERSATION,
    ) -> bool:
        """Adds an allow, ask or deny rule on a tool and its argument.

        A rule is `TOOL` or `TOOL(PATTERN)`, optionally followed by
        `=allow` (the default), `=ask` or `=deny`, such as
        `bash(git status*)`, `edit(src/**)` or `read(~/.ssh/**)=deny`. A deny
        rule wins wherever it is; otherwise the first rule that matches a
        call decides it, trying the conversation's rules and then the
        developer's. Rules are held in memory, never stored. Only the host adds rules; nothing the model, a tool or a
        message sends can.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            rule: The rule.
            scope: `CONVERSATION` for this session, or `DEVELOPER` for every
                session in the daemon.

        Returns:
            Whether the rule was new.

        Raises:
            BorrilRpcError: The rule or the scope doesn't parse.
        """
        res = await self._rpc(
            "instance.add_permission_rule",
            {
                "template_id": template_id,
                "key": key,
                "scope": RuleScope(scope).value,
                "rule": rule,
            },
        )
        return bool(res["added"])

    async def remove_permission_rule(
        self,
        template_id: str,
        key: str,
        rule: str,
        *,
        scope: RuleScope = RuleScope.CONVERSATION,
    ) -> bool:
        """Removes a permission rule.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            rule: The rule, as added.
            scope: Where it was added.

        Returns:
            Whether the rule was there.

        Raises:
            BorrilRpcError: The rule or the scope doesn't parse.
        """
        res = await self._rpc(
            "instance.remove_permission_rule",
            {
                "template_id": template_id,
                "key": key,
                "scope": RuleScope(scope).value,
                "rule": rule,
            },
        )
        return bool(res["removed"])

    async def permission_rules(self, template_id: str, key: str) -> list[ScopedRule]:
        """Returns the permission rules in effect for a session, in the order
        they are tried.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            The conversation's rules, then the developer's.
        """
        res = await self._rpc(
            "instance.permission_rules", {"template_id": template_id, "key": key}
        )
        return [
            ScopedRule(scope=RuleScope(r["scope"]), rule=str(r["rule"]))
            for r in res["rules"]
        ]

    async def suggest_rule(
        self,
        template_id: str,
        key: str,
        tool_name: str,
        args: Any,
        *,
        interaction_id: Optional[str] = None,
    ) -> Optional[str]:
        """Suggests the rule an "always allow" answer to an approval would add.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            tool_name: The tool the approval is for.
            args: The call's arguments.
            interaction_id: The pending approval's interaction ID, when known,
                so proxied subagent approvals resolve against the subagent's
                template.

        Returns:
            A rule such as `bash(git status *)=allow`, or `None` for a shell
            command with several parts or one no prefix rule describes safely.
        """
        params: dict[str, Any] = {
            "template_id": template_id,
            "key": key,
            "tool_name": tool_name,
            "args": args,
        }
        if interaction_id is not None:
            params["interaction_id"] = interaction_id
        res = await self._rpc("instance.suggest_rule", params)
        rule = res.get("rule")
        return None if rule is None else str(rule)

    async def model_status(self, template_id: str, key: str) -> dict[str, Any]:
        """Returns the model a session runs on and the models it may switch to.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            `current` and `definition` as `{"provider", "model",
            "reasoning_effort"}`, `overridden`, and `allowed`, the models the
            agent allows with their reasoning efforts and whether they are
            priced.

        Raises:
            BorrilRpcError: The template is unknown.
        """
        return await self._rpc(
            "instance.model", {"template_id": template_id, "key": key}
        )

    async def switch_model(
        self,
        template_id: str,
        key: str,
        model: str,
        effort: Optional[ReasoningEffort] = None,
        *,
        confirm: Optional[Confirmation] = None,
    ) -> dict[str, Any]:
        """Switches a session to another model its agent allows, from its next turn.

        A running turn finishes on its model first. The choice is stored with
        the session and survives restarts. Only the host or the user switches
        models; the model itself cannot. A switch to another model of a
        conversation whose context reaches `switch_confirm_context_tokens`
        asks a person first: it raises `BorrilConfirmationRequired`, and the
        same call with `confirm` set goes ahead.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            model: `provider/model`, or a model name only one allowed model has.
            effort: Reasoning effort for the new model, or `None` for the one
                the agent gives it.
            confirm: The person's answer to the confirmation an earlier
                attempt raised.

        Returns:
            The switch: `previous`, `current`, `overridden`, `context` measured
            against the new model, `compacts_before_next_turn`, and the
            uncached prompt the next turn sends as `cold_prefix_tokens` and
            `cold_prefix_cost_microdollars`.

        Raises:
            BorrilConfirmationRequired: The switch waits for a person to
                confirm it.
            BorrilRpcError: The agent does not allow the model or effort, the
                session is waiting on an approval, or the person chose to keep
                the current model.
        """
        params: dict[str, Any] = {
            "template_id": template_id,
            "key": key,
            "model": model,
        }
        if effort is not None:
            params["effort"] = ReasoningEffort(effort).value
        if confirm is not None:
            params["confirm"] = confirm.to_wire()
        return await self._rpc("instance.switch_model", params)

    async def set_reasoning_effort(
        self, template_id: str, key: str, effort: ReasoningEffort
    ) -> dict[str, Any]:
        """Changes the reasoning effort of a session's model, from its next turn.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            effort: An effort the model catalog lists for the model.

        Returns:
            The switch, as `switch_model` returns it.

        Raises:
            BorrilRpcError: The model does not support the effort, or a port
                of the agent sets its own effort.
        """
        return await self._rpc(
            "instance.set_reasoning_effort",
            {
                "template_id": template_id,
                "key": key,
                "effort": ReasoningEffort(effort).value,
            },
        )

    async def reset_model(
        self, template_id: str, key: str, *, confirm: Optional[Confirmation] = None
    ) -> dict[str, Any]:
        """Puts a session back on its agent's model and effort, from its next turn.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            confirm: The person's answer to the confirmation an earlier
                attempt raised.

        Returns:
            The switch, as `switch_model` returns it.

        Raises:
            BorrilConfirmationRequired: The switch waits for a person to
                confirm it, as with `switch_model`.
            BorrilRpcError: The session is waiting on an approval.
        """
        params: dict[str, Any] = {"template_id": template_id, "key": key}
        if confirm is not None:
            params["confirm"] = confirm.to_wire()
        return await self._rpc("instance.reset_model", params)

    async def instance_delete(self, template_id: str, key: str) -> dict[str, Any]:
        """Deletes everything stored for a session and its subagents.

        Stops the session and its subagents, then removes their history, queued
        messages, approvals, schedules, vault memories, artifacts, traces and
        plugin data such as sandbox workspaces. A later message starts a new,
        empty conversation. Deleting a session with nothing stored succeeds.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            What was removed: `instance_id`, `existed`, the counts
            `history_entries`, `messages`, `events`, `vault_entries`,
            `artifacts`, `notebook_documents`, `traces` and `schedules`, and
            `subagents`, the IDs of the subagent instances removed with it.

        Raises:
            BorrilRpcError: The session did not stop in time, a plugin could
                not remove its data, or the store failed. Retrying is safe.
        """
        return await self._rpc(
            "instance.delete", {"template_id": template_id, "key": key}
        )

    async def instance_delete_key(self, key: str) -> list[dict[str, Any]]:
        """Deletes everything stored under a key in every agent of the daemon.

        Args:
            key: Session key, such as a user id.

        Returns:
            One deletion report, as returned by `instance_delete`, for each
            session that had data stored.

        Raises:
            BorrilRpcError: A deletion failed. Sessions before it are already
                deleted; retrying finishes the rest.
        """
        res = await self._rpc("instance.delete_key", {"key": key})
        return list(res.get("deleted") or [])

    async def delete_agent(self, agent: str) -> dict[str, Any]:
        """Deletes everything the daemon stores under an agent name, for every user.

        This is destructive and cannot be undone. Each of the agent's sessions
        is deleted as `instance_delete` deletes one, with its subagents, even
        when no host has registered the agent. Running turns end without a
        result. The agent's registration is kept, so a later message starts a
        new, empty conversation.

        Args:
            agent: The agent's template id, such as `support`.

        Returns:
            `agent`; `deleted`, one deletion report, as returned by
            `instance_delete`, for each session that had data stored, ordered
            by instance id.

        Raises:
            BorrilRpcError: A deletion failed. Its `data["deleted"]` lists the
                sessions already deleted; retrying finishes the rest.
        """
        return dict(await self._rpc("agent.delete", {"agent": agent}))

    async def user_daily_spend(self, key: str) -> DailySpend:
        """Returns what a user spent in the last 24 hours and their daily cap.

        Args:
            key: The user's session key, counted across all agents.

        Returns:
            The spend, the cap that applies and when it resets.

        Raises:
            BorrilRpcError: The daemon could not read the spend.
        """
        return DailySpend.from_wire(await self._rpc("user.daily_spend", {"key": key}))

    async def user_set_daily_spend_cap(
        self, key: str, cap_usd: MoneyLimit
    ) -> DailySpend:
        """Overrides a user's daily spend cap, such as for a paid tier.

        The override is stored by the daemon and survives restarts.

        Args:
            key: The user's session key.
            cap_usd: The cap in dollars, `UNLIMITED` to lift it, or `None` to
                remove the override so the daemon's limit applies again.

        Returns:
            The user's spend under the new cap.

        Raises:
            BorrilRpcError: The key was empty or the cap could not be stored.
        """
        res = await self._rpc(
            "user.set_daily_spend_cap",
            {"key": key, "cap_microdollars": usd_to_wire("cap_usd", cap_usd)},
        )
        return DailySpend.from_wire(res)

    async def instance_export(
        self, template_id: str, key: str
    ) -> Optional[dict[str, Any]]:
        """Returns everything stored for a session and its subagents.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            The export, or `None` when nothing is stored. It holds `state`,
            `history`, `messages`, `pending_steers`, `tool_receipts`, `events`,
            `vault`, `notebook`, `schedules`, `artifacts`, `traces` and
            `client_tokens`, the last without the tokens themselves, and
            `subagents`, each with its `record` and its own `export`. Files a
            plugin keeps, such as a sandbox workspace, are not included.
        """
        res = await self._rpc(
            "instance.export", {"template_id": template_id, "key": key}
        )
        return res.get("export")

    async def instance_compact(
        self, template_id: str, key: str, *, instructions: Optional[str] = None
    ) -> CompactionReport:
        """Replaces a session's older history with a summary now.

        Waits for a running turn to end first. If a summary is already being
        written, waits for that one instead of starting a second.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            instructions: Added to the summary prompt, for example what to keep.

        Returns:
            The report: `status` (`"compacted"`, `"nothing_to_compact"` or
            `"failed"`), `joined` (`True` when it waited for a summary already
            running, whose instructions were used instead), `checkpoint_seq`, and
            `detail` when it failed.

        Raises:
            BorrilRpcError: The session is suspended on an interaction.
        """
        params: dict[str, Any] = {"template_id": template_id, "key": key}
        if instructions is not None:
            params["instructions"] = instructions
        return await self._rpc("instance.compact", params, wait=True)

    async def proactive_check(
        self,
        template_id: str,
        key: str,
        *,
        context: Optional[str] = None,
        force: bool = False,
    ) -> dict[str, Any]:
        """Runs a proactive check for a session now, outside its schedule.

        The check follows the same rules as a scheduled one: active hours, the daily
        cap, and no check while a turn runs or the session waits for an approval.

        Args:
            template_id: Template of the session.
            key: Key of the session.
            context: An event the host just observed, at most 4000 characters.
                The model sees it next to the standing instructions, and a turn
                the check starts gets it too.
            force: Ignore active hours and the daily cap. A busy or suspended
                session is still skipped.

        Returns:
            The daemon's reply. `outcome` is `"acted"` (with `turn_id` and
            `message`), `"declined"` (with `well_formed`), `"skipped"` (with
            `reason`: `"outside_active_hours"`, `"daily_limit"`, `"busy"`,
            `"suspended"` or `"disabled"`) or `"failed"` (with `error`).

        Raises:
            BorrilRpcError: The template is not registered or `context` is
                too long.
        """
        params: dict[str, Any] = {"template_id": template_id, "key": key}
        if context is not None:
            params["context"] = context
        if force:
            params["force"] = True
        return await self._rpc("proactive.check", params)

    async def sandbox_workspace(self, template_id: str, key: str) -> Path:
        """Returns a session's sandbox workspace directory, creating it if needed.

        Args:
            template_id: Template of the session.
            key: Key of the session.

        Returns:
            The directory on the daemon's machine that the sandbox mounts at
            `/workspace` for this session.

        Raises:
            BorrilRpcError: The daemon has no built-in sandbox, the template is
                not registered, or it uses neither `sandbox` nor `sandbox-net`.
        """
        res = await self._rpc(
            "sandbox.workspace", {"template_id": template_id, "key": key}
        )
        return Path(res["path"])

    def on_proactive(self, template_id: str, callback: ProactiveCallback) -> None:
        """Calls `callback` for each proactive event of a template's sessions.

        The daemon keeps the end and suspension of proactive turns and failed
        checks until a host that registered the template is connected, so
        events from while the host was away, or from recovery after a restart,
        arrive once it registers the template. Events that arrive before the
        template's first callback is registered are passed to that callback.
        After a reconnect the client asks for the events it missed, and each
        event reaches the callbacks once. If the daemon came back with another
        store, such as a new in-memory one or one restored from a backup, the
        client starts over with that store's events. A failed check that the
        daemon could not store arrives without a `cursor`.

        Args:
            template_id: Template whose proactive turns to receive.
            callback: Function or coroutine function taking a `ProactiveEvent`.
                It runs as its own task on the client's event loop, so a slow
                callback does not hold up other messages.
        """
        self._proactive_handlers.setdefault(template_id, []).append(callback)
        for event in self._unclaimed_proactive.pop(template_id, ()):
            self._start_proactive_callback(callback, event)

    def on_reply(self, template_id: str, callback: ReplyCallback) -> None:
        """Calls `callback` with the reply of each turn of a template's sessions
        that the host did not start: turns started by schedules and by
        proactive checks.

        Replies are delivered from the daemon's store like proactive events:
        those that arrive before the template's first callback is registered
        are passed to that callback, and after a reconnect each reply reaches
        the callbacks once.

        Args:
            template_id: Template whose replies to receive.
            callback: Function or coroutine function taking a `Reply`. It runs
                as its own task on the client's event loop.
        """
        self._reply_handlers.setdefault(template_id, []).append(callback)
        for reply in self._unclaimed_replies.pop(template_id, ()):
            self._start_proactive_callback(callback, reply)

    def _dispatch_proactive(self, method: str, params: dict[str, Any]) -> None:
        template_id = str(params.get("template_id", ""))
        self._adopt_event_log(params.get("event_log"))
        cursor = params.get("cursor")
        if isinstance(cursor, int):
            if cursor <= self._proactive_cursors.get(template_id, 0):
                return
            self._proactive_cursors[template_id] = cursor
        if method in _REPLY_METHODS:
            self._dispatch_reply(Reply.from_wire(method, params))
        if method.startswith("proactive."):
            self._dispatch_proactive_event(ProactiveEvent.from_wire(method, params))

    def _adopt_event_log(self, event_log: Any) -> None:
        if isinstance(event_log, str) and event_log != self._event_log:
            self._proactive_cursors.clear()
            for slots in self._subscribers.values():
                for slot in slots:
                    slot.after_seq = 0
            self._event_log = event_log

    def _dispatch_reply(self, reply: Reply) -> None:
        callbacks = list(self._reply_handlers.get(reply.template_id, []))
        if not callbacks:
            self._unclaimed_replies.setdefault(
                reply.template_id, deque(maxlen=_MAX_UNCLAIMED_PROACTIVE)
            ).append(reply)
            return
        for callback in callbacks:
            self._start_proactive_callback(callback, reply)

    def _dispatch_proactive_event(self, event: ProactiveEvent) -> None:
        callbacks = list(self._proactive_handlers.get(event.template_id, []))
        if not callbacks:
            unclaimed = self._unclaimed_proactive.setdefault(
                event.template_id, deque(maxlen=_MAX_UNCLAIMED_PROACTIVE)
            )
            unclaimed.append(event)
            return
        for callback in callbacks:
            self._start_proactive_callback(callback, event)

    def _start_proactive_callback(
        self, callback: Callable[[Any], Any], event: ProactiveEvent | Reply
    ) -> None:
        task = asyncio.create_task(self._run_proactive_callback(callback, event))
        self._active_proactive.add(task)
        task.add_done_callback(self._active_proactive.discard)

    async def _run_proactive_callback(
        self, callback: Callable[[Any], Any], event: ProactiveEvent | Reply
    ) -> None:
        self._enter_callback()
        try:
            result = callback(event)
            if inspect.isawaitable(result):
                await result
        except asyncio.CancelledError:
            raise
        except Exception:
            kind = "reply" if isinstance(event, Reply) else "proactive"
            _logger.exception("%s callback failed for %s", kind, event.instance_id)
        except KeyboardInterrupt:
            raise
        except BaseException as exc:
            kind = "reply" if isinstance(event, Reply) else "proactive"
            _logger.error(
                "%s callback %s for %s",
                kind,
                _callback_failure(exc),
                event.instance_id,
            )

    async def bus_send(
        self,
        from_instance_id: str,
        target_instance_id: str,
        port_id: str,
        payload: Any,
    ) -> str:
        """Sends a message from one agent instance to another's input port.

        Args:
            from_instance_id: Sending instance, as `template_id:key`.
            target_instance_id: Receiving instance, as `template_id:key`.
            port_id: The target template's input port.
            payload: The message or structured input payload.

        Returns:
            The turn id queued on the target instance.

        Raises:
            BorrilRpcError: The daemon rejected the request, for example an
                invalid instance id or an instance being deleted.
        """
        res = await self._rpc(
            "bus.send",
            {
                "from_instance_id": from_instance_id,
                "target_instance_id": target_instance_id,
                "port_id": port_id,
                "payload": payload,
            },
        )
        return str(res["turn_id"])

    async def notebook_get(
        self,
        instance_id: str,
        path: str,
    ) -> Optional[NotebookDoc]:
        """Reads one document from a session's notebook, or `None` when absent.

        Args:
            instance_id: Instance as `template_id:key`.
            path: Document path inside the notebook, with or without `%/`.

        Returns:
            The `NotebookDoc`, or `None` when no document exists at `path`.

        Raises:
            BorrilRpcError: `path` is invalid or the store failed.
        """
        res = await self._rpc(
            "notebook.get",
            {"instance_id": instance_id, "path": path},
        )
        if not res.get("found") or not isinstance(res.get("doc"), dict):
            return None
        return NotebookDoc.from_wire(res["doc"])

    async def notebook_put(
        self,
        instance_id: str,
        path: str,
        content: str,
        *,
        pinned: bool = False,
        expected_rev: Optional[str] = None,
    ) -> NotebookDoc:
        """Creates or replaces a document in a session's notebook as the user or host.

        When a loaded session edits, pins or unpins a pinned document, the model
        sees the change as an appended diff, and the prompt it already has cached
        stays as it is.

        Args:
            instance_id: Instance as `template_id:key`.
            path: Document path inside the notebook, with or without `%/`.
            content: The whole document text.
            pinned: Keep the document in the agent's context at all times.
            expected_rev: Store only when the document is still at this
                revision. `""` only creates and fails if the document exists;
                the 8-character `rev` of an earlier read fails if the model or
                another writer changed the document since.

        Returns:
            The stored `NotebookDoc`.

        Raises:
            BorrilRpcError: `path` is invalid, the write exceeds notebook
                limits, or `expected_rev` does not match the current revision.
        """
        params: dict[str, Any] = {
            "instance_id": instance_id,
            "path": path,
            "content": content,
            "pinned": pinned,
        }
        if expected_rev is not None:
            params["expected_rev"] = expected_rev
        res = await self._rpc("notebook.put", params)
        return NotebookDoc.from_wire(res["doc"])

    async def notebook_delete(
        self,
        instance_id: str,
        path: str,
    ) -> bool:
        """Deletes one document from a session's notebook.

        Args:
            instance_id: Instance as `template_id:key`.
            path: Document path inside the notebook, with or without `%/`.

        Returns:
            `True` if a document was removed, `False` if it did not exist.

        Raises:
            BorrilRpcError: `path` is invalid or the store failed.
        """
        res = await self._rpc(
            "notebook.delete",
            {"instance_id": instance_id, "path": path},
        )
        return bool(res.get("deleted", False))

    async def notebook_list(
        self,
        instance_id: str,
        prefix: Optional[str] = None,
    ) -> list[NotebookEntry]:
        """Lists the documents of a session's notebook in path order, without their text.

        Args:
            instance_id: Instance as `template_id:key`.
            prefix: Only documents under this directory or path prefix.

        Returns:
            Matching `NotebookEntry` objects sorted by path.

        Raises:
            BorrilRpcError: `prefix` is invalid or the store failed.
        """
        params: dict[str, Any] = {"instance_id": instance_id}
        if prefix is not None:
            params["prefix"] = prefix
        res = await self._rpc("notebook.list", params)
        return [NotebookEntry.from_wire(e) for e in res.get("entries", [])]

    async def notebook_pinned(self, instance_id: str) -> list[NotebookDoc]:
        """Returns all pinned notebook documents for one session in path order.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            Pinned `NotebookDoc` objects sorted by path.
        """
        res = await self._rpc("notebook.pinned", {"instance_id": instance_id})
        return [NotebookDoc.from_wire(d) for d in res.get("docs", [])]

    async def notebook_usage(self, instance_id: str) -> NotebookUsage:
        """Returns how many documents a session's notebook holds and how large they are.

        Args:
            instance_id: Instance as `template_id:key`.

        Returns:
            The session's `NotebookUsage`.
        """
        res = await self._rpc("notebook.usage", {"instance_id": instance_id})
        return NotebookUsage.from_wire(res)

    async def vault_insert(
        self,
        *,
        entry_id: str,
        instance_id: str,
        content: str,
        source_turn_id: str,
        category: str = "episodic",
        confidence: float = 1.0,
        created_at_ms: int = 0,
        namespace: str | None = None,
    ) -> dict[str, Any]:
        """Stores or replaces a memory entry in a session's vault.

        Args:
            entry_id: Id of the entry, unique across all users. Storing the
                same id again for the same session replaces the entry.
            instance_id: Instance as `template_id:key`.
            content: Text to store and make searchable.
            source_turn_id: Turn the memory came from.
            category: Memory category, such as `"episodic"`.
            confidence: Confidence from 0 to 1.
            created_at_ms: Creation time in epoch milliseconds.
            namespace: Vault namespace, of the form
                `vault:<template_id>:<key>`; defaults to `vault:<instance_id>`,
                or `instance_id` itself when it already starts with `vault:`.

        Returns:
            The daemon's reply, with `ok` and the entry's `id`.

        Raises:
            BorrilRpcError: The daemon rejected the entry, for example an
                invalid namespace, an id another session already uses, or a
                session being deleted.
        """
        resolved_ns = (
            namespace
            if namespace is not None
            else (
                instance_id
                if instance_id.startswith("vault:")
                else f"vault:{instance_id}"
            )
        )
        return await self._rpc(
            "vault.insert",
            {
                "id": entry_id,
                "namespace": resolved_ns,
                "category": category,
                "content": content,
                "source_turn_id": source_turn_id,
                "confidence": confidence,
                "citation_count": 0,
                "last_cited_at_ms": None,
                "created_at_ms": created_at_ms,
            },
        )

    async def vault_recall(
        self,
        instance_id: str,
        query: str,
        limit: int = 10,
    ) -> list[dict[str, Any]]:
        """Searches a session's vault for memories matching a query.

        Args:
            instance_id: Instance as `template_id:key`; searches its
                `vault:<instance_id>` namespace.
            query: Search text.
            limit: Most entries to return.

        Returns:
            Matching entries, ranked by relevance and citations, each with
            `id`, `namespace`, `category`, `content`, `source_turn_id`,
            `confidence`, `citation_count`, `last_cited_at_ms` and
            `created_at_ms`.

        Raises:
            BorrilRpcError: The daemon rejected the request, for example an
                invalid instance id.
        """
        res = await self._rpc(
            "vault.recall",
            {"instance_id": instance_id, "query": query, "limit": limit},
        )
        return list(res.get("entries", []))

    async def vault_record_citation(self, entry_id: str) -> dict[str, Any]:
        """Records that a vault memory was cited, incrementing its citation count.

        Also sets the entry's `last_cited_at_ms` to the current time.

        Args:
            entry_id: Id of the vault entry.

        Returns:
            The daemon's reply, `{"ok": True}`.

        Raises:
            BorrilRpcError: The daemon rejected the request.
        """
        return await self._rpc("vault.record_citation", {"entry_id": entry_id})

    def _subscribe_slot(self, instance_id: str, slot: _SubscriberSlot) -> None:
        self._subscribers.setdefault(instance_id, []).append(slot)
        self._streams[slot.stream_id] = slot

    def _unsubscribe_slot(self, instance_id: str, slot: _SubscriberSlot) -> None:
        if self._streams.get(slot.stream_id) is slot:
            del self._streams[slot.stream_id]
        slots = self._subscribers.get(instance_id)
        if slots and slot in slots:
            slots.remove(slot)
            if not slots:
                self._subscribers.pop(instance_id, None)

    async def _teardown_slot(self, instance_id: str, slot: _SubscriberSlot) -> None:
        self._unsubscribe_slot(instance_id, slot)
        sub_id = slot.subscription_id
        slot.subscription_id = None
        if sub_id is not None and not self._closing and self._writer is not None:
            try:
                await self.unsubscribe(sub_id)
            except Exception:
                pass

    def _enqueue_subscriber_event(self, slot: _SubscriberSlot, ev: BorrilEvent) -> None:
        if slot.held is not None:
            slot.held.append(ev)
            return
        q = slot.queue
        if ev.type == "stream.gap" and ev.data.get("kind") == "events":
            self._unsubscribe_slot(ev.instance_id, slot)
            slot.subscription_id = None
            q.put_nowait(
                _StreamClosed(
                    error=rpc_error(
                        CURSOR_EXPIRED_CODE,
                        f"events after cursor {slot.after_seq} are no longer stored; "
                        "resync from history",
                        {"after_seq": slot.after_seq},
                    )
                )
            )
            return
        seq = ev.event_seq
        if seq is not None and seq > slot.after_seq:
            slot.after_seq = seq
        if (
            ev.type in _EPHEMERAL_EVENT_TYPES
            and slot.limit > 0
            and q.qsize() >= slot.limit
        ):
            slot.dropped_ephemeral += 1
            return
        if slot.dropped_ephemeral > 0:
            q.put_nowait(
                BorrilEvent(
                    type="stream.gap",
                    instance_id=ev.instance_id,
                    turn_id=ev.turn_id,
                    data={
                        "instance_id": ev.instance_id,
                        "turn_id": ev.turn_id,
                        "kind": "client_queue_full",
                        "skipped": slot.dropped_ephemeral,
                        "durable": False,
                    },
                )
            )
            slot.dropped_ephemeral = 0
        q.put_nowait(ev)

    def _fail_pending(self, exc: BaseException) -> None:
        if self._disconnect_event is not None:
            self._disconnect_event.set()
        for fut in list(self._pending.values()):
            if not fut.done():
                fut.set_exception(exc)
        self._pending.clear()

    def _fail_pending_and_close_subscribers(self, exc: BaseException) -> None:
        self._fail_pending(exc)
        sentinel = _StreamClosed(error=exc)
        for slots in list(self._subscribers.values()):
            for slot in slots:
                slot.queue.put_nowait(sentinel)
        self._subscribers.clear()
        self._streams.clear()
        for watches in self._watches.values():
            for watch in watches:
                watch.queue.put_nowait(sentinel)
        self._watches.clear()

    async def _rpc(
        self,
        method: str,
        params: dict[str, Any],
        *,
        timeout: Optional[float] = None,
        wait: bool = False,
    ) -> Any:
        reader_task = self._reader_task
        if (
            reader_task is not None
            and not reader_task.done()
            and reader_task.get_loop() is not asyncio.get_running_loop()
        ):
            raise RuntimeError(
                "this BorrilClient is connected on another event loop, such as "
                "the one Agent.ask() and `with agent:` run; use an agent either "
                "from synchronous code or from one event loop"
            )
        effective_timeout = (
            None if wait else self.rpc_timeout if timeout is None else timeout
        )
        loop = asyncio.get_running_loop()
        deadline = (
            None if effective_timeout is None else loop.time() + effective_timeout
        )
        overload_attempt = 0
        reconnects = self._is_reconnect_task()
        stream_id = None if reconnects else params.get("stream_id")
        if stream_id is not None:
            self._awaited_streams.add(stream_id)
        try:
            while True:
                if (self._lost or self._reconnect_task is not None) and not reconnects:
                    await self._restore_connection(method, effective_timeout, deadline)
                try:
                    return await self._rpc_once(
                        method, params, effective_timeout, deadline, wait
                    )
                except BorrilRpcError as err:
                    if (
                        err.code != OVERLOADED_CODE
                        or overload_attempt >= self._max_overload_retries
                        or self._closing
                    ):
                        raise
                    delay = _overload_retry_delay(err, overload_attempt)
                    overload_attempt += 1
                    if deadline is not None and loop.time() + delay >= deadline:
                        raise
                    await self._wait_overload_backoff(delay)
                    if self._closing:
                        raise ConnectionError("BorrilClient closed") from err
        finally:
            if stream_id is not None:
                self._awaited_streams.discard(stream_id)

    def _is_reconnect_task(self) -> bool:
        task = self._reconnect_task
        return task is not None and task is asyncio.current_task()

    async def _rpc_once(
        self,
        method: str,
        params: dict[str, Any],
        effective_timeout: Optional[float],
        deadline: Optional[float],
        wait: bool,
    ) -> Any:
        try:
            return await self._send_with_limit(
                method, params, effective_timeout, deadline, wait
            )
        except _Unsent as unsent:
            if self._is_reconnect_task():
                raise unsent.lost from unsent.__cause__
        await self._restore_connection(method, effective_timeout, deadline)
        try:
            return await self._send_with_limit(
                method, params, effective_timeout, deadline, wait
            )
        except _Unsent as unsent:
            raise unsent.lost from unsent.__cause__

    async def _send_with_limit(
        self,
        method: str,
        params: dict[str, Any],
        effective_timeout: Optional[float],
        deadline: Optional[float],
        wait: bool,
    ) -> Any:
        sem = None if method == "host.hello" or _BYPASS_RPC_SEM.get() else self._rpc_sem
        if sem is None:
            remaining = self._remaining_timeout(method, effective_timeout, deadline)
            return await self._send_request(
                method, params, remaining, wait, timeout_label=effective_timeout
            )
        remaining = self._remaining_timeout(method, effective_timeout, deadline)
        if remaining is None or not sem.locked():
            await sem.acquire()
        else:
            try:
                await asyncio.wait_for(sem.acquire(), timeout=remaining)
            except asyncio.TimeoutError as exc:
                assert effective_timeout is not None
                raise TimeoutError(
                    f"{method} got no reply within {effective_timeout:g} seconds"
                ) from exc
        try:
            remaining = self._remaining_timeout(method, effective_timeout, deadline)
            return await self._send_request(
                method, params, remaining, wait, timeout_label=effective_timeout
            )
        finally:
            sem.release()

    def _remaining_timeout(
        self,
        method: str,
        effective_timeout: Optional[float],
        deadline: Optional[float],
    ) -> Optional[float]:
        if deadline is None:
            return None
        remaining = deadline - asyncio.get_running_loop().time()
        if remaining <= 0:
            assert effective_timeout is not None
            raise TimeoutError(
                f"{method} got no reply within {effective_timeout:g} seconds"
            )
        return remaining

    async def _wait_overload_backoff(self, delay: float) -> None:
        ev = self._disconnect_event
        if ev is None:
            await asyncio.sleep(delay)
            return
        if ev.is_set():
            return
        try:
            await asyncio.wait_for(ev.wait(), timeout=delay)
        except asyncio.TimeoutError:
            return

    async def _restore_connection(
        self,
        method: str = "",
        effective_timeout: Optional[float] = None,
        deadline: Optional[float] = None,
    ) -> None:
        if self.auto_reconnect and not self._managed_stdio and not self._closing:
            if not self._lost and self._reconnect_task is None:
                return
            remaining = self._remaining_timeout(method, effective_timeout, deadline)
            restored = await self._reconnect(remaining)
            if restored:
                return
            if restored is None:
                raise BorrilConnectionLost(
                    f"{method} was not sent: borrild did not come back within "
                    f"{effective_timeout:g} seconds"
                )
        raise BorrilConnectionLost("borrild connection lost")

    async def _reconnect(self, timeout: Optional[float] = None) -> Optional[bool]:
        task = self._reconnect_task
        if task is None:
            task = asyncio.create_task(self._reconnect_and_resubscribe())
            self._reconnect_task = task
        await asyncio.wait({task}, timeout=timeout)
        if not task.done():
            return None
        if self._reconnect_task is task:
            self._reconnect_task = None
        return not task.cancelled() and task.result()

    async def _send_request(
        self,
        method: str,
        params: dict[str, Any],
        timeout: Optional[float],
        wait: bool,
        *,
        timeout_label: Optional[float] = None,
    ) -> Any:
        if self._writer is None:
            if self._lost or self._reconnect_task is not None:
                raise _Unsent(BorrilConnectionLost("borrild connection lost"))
            raise ConnectionError(
                "BorrilClient is not connected; call `await client.connect()`"
            )
        rpc_id = self._next_rpc_id
        self._next_rpc_id += 1
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[Any] = loop.create_future()
        self._pending[rpc_id] = fut
        effective_timeout = (
            None if wait else self.rpc_timeout if timeout is None else timeout
        )
        display_timeout = effective_timeout if timeout_label is None else timeout_label

        try:
            try:
                frame: dict[str, Any] = {
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "method": method,
                    "params": params,
                }
                principal = _PRINCIPAL.get()
                if principal is not None:
                    frame["principal"] = principal
                await write_frame(self._writer, self._write_lock, frame)
            except OSError as exc:
                self._lost = True
                raise _Unsent(
                    BorrilConnectionLost(f"borrild connection lost: {exc}")
                ) from exc
            if effective_timeout is None:
                return await fut
            try:
                return await asyncio.wait_for(fut, timeout=effective_timeout)
            except asyncio.TimeoutError as exc:
                assert display_timeout is not None
                raise TimeoutError(
                    f"{method} got no reply within {display_timeout:g} seconds"
                ) from exc
        finally:
            self._pending.pop(rpc_id, None)

    async def _notify(self, method: str, params: dict[str, Any]) -> None:
        if self._writer is None or self._closing:
            return
        await write_frame(
            self._writer,
            self._write_lock,
            {"jsonrpc": "2.0", "method": method, "params": params},
        )

    async def _reply_ok(self, rpc_id: Any, result: Any) -> None:
        if self._writer is None or self._closing:
            return
        await write_frame(
            self._writer,
            self._write_lock,
            {"jsonrpc": "2.0", "id": rpc_id, "result": result},
        )

    async def _reply_err(self, rpc_id: Any, code: int, message: str) -> None:
        if self._writer is None or self._closing:
            return
        await write_frame(
            self._writer,
            self._write_lock,
            {
                "jsonrpc": "2.0",
                "id": rpc_id,
                "error": {"code": code, "message": message},
            },
        )

    async def _send_heartbeat(self, call_id: str, progress_text: Optional[str]) -> None:
        params: dict[str, Any] = {"call_id": call_id}
        if progress_text is not None:
            params["progress_text"] = progress_text
        await self._notify("host.tool_heartbeat", params)

    async def _send_receipt(self, call_id: str, content: Any) -> None:
        self._require_protocol("ToolContext.receipt", TOOL_RECEIPT_PROTOCOL)
        await self._rpc("tool.receipt", {"call_id": call_id, "content": content})

    def _cache_tool_args(
        self, call_id: str, model_call_id: Optional[str], args: Any
    ) -> None:
        if not isinstance(args, dict):
            return
        while len(self._tool_args_cache) > _MAX_CACHED_TOOL_ARGS:
            del self._tool_args_cache[next(iter(self._tool_args_cache))]
        copied = dict(args)
        self._tool_args_cache[call_id] = copied
        if ev := self._tool_args_events.pop(call_id, None):
            ev.set()
        if model_call_id:
            self._tool_args_cache[model_call_id] = copied
            if ev := self._tool_args_events.pop(model_call_id, None):
                ev.set()

    def _cache_asked_args(self, interaction: Any) -> None:
        payload = interaction.get("payload") if isinstance(interaction, dict) else None
        if isinstance(payload, dict) and payload.get("call_id"):
            self._cache_tool_args(str(payload["call_id"]), None, payload.get("args"))

    async def _wait_for_tool_args(self, call_id: str, tool_name: str) -> None:
        if not call_id or call_id in self._tool_args_cache:
            return
        if tool_name not in self._tools:
            return
        ev = self._tool_args_events.setdefault(call_id, asyncio.Event())
        try:
            await asyncio.wait_for(ev.wait(), timeout=0.05)
        except asyncio.TimeoutError:
            pass
        finally:
            self._tool_args_events.pop(call_id, None)

    def _handle_frame(self, msg: dict[str, Any]) -> bool:
        method = msg.get("method")
        rpc_id = msg.get("id")
        if method is None:
            if rpc_id is not None:
                self._handle_response(rpc_id, msg)
            return False
        params = msg.get("params") or {}
        if rpc_id is not None:
            if not self._closing:
                self._start_callback(str(method), rpc_id, params)
            return False
        return self._handle_notification(str(method), params)

    def _handle_response(self, rpc_id: Any, msg: dict[str, Any]) -> None:
        fut = self._pending.pop(rpc_id, None)
        if fut is None or fut.done():
            return
        err = msg.get("error")
        if err is None:
            fut.set_result(msg.get("result"))
            return
        fut.set_exception(
            rpc_error(
                err.get("code", RPC_INTERNAL_ERROR),
                err.get("message", "unknown error"),
                err.get("data"),
            )
        )

    def _start_callback(self, method: str, rpc_id: Any, params: dict[str, Any]) -> None:
        if method == "host.invoke_tool":
            call_id = str(params.get("call_id", ""))
            mc_id = params.get("model_call_id")
            self._cache_tool_args(
                call_id,
                str(mc_id) if mc_id is not None else None,
                params.get("args"),
            )
            task = asyncio.create_task(self._handle_invoke_tool(rpc_id, params))
            self._active_tools[call_id] = task
        elif method == "host.invoke_gate":
            task = asyncio.create_task(self._handle_invoke_gate(rpc_id, params))
            self._active_gates.add(task)
            task.add_done_callback(self._active_gates.discard)
        elif method == "host.invoke_hook":
            task = asyncio.create_task(self._handle_invoke_hook(rpc_id, params))
            self._active_hooks.add(task)
            task.add_done_callback(self._active_hooks.discard)
        else:
            task = asyncio.create_task(
                self._reply_err(
                    rpc_id, RPC_METHOD_NOT_FOUND, f"unknown host callback '{method}'"
                )
            )
        self._active_callbacks[rpc_id] = task
        task.add_done_callback(partial(self._forget_callback, rpc_id))

    def _handle_notification(self, method: str, params: dict[str, Any]) -> bool:
        if method in ("host.cancel_tool", "host.cancel"):
            callback = self._active_callbacks.pop(params.get("rpc_id"), None)
            if callback is not None:
                callback.cancel()
            return False
        if method.startswith("proactive.") or method in _REPLY_METHODS:
            self._dispatch_proactive(method, params)
            return False
        inst = str(params.get("instance_id", ""))
        if method == "agent.event":
            for watch in self._watches.get(inst, ()):
                watch.queue.put_nowait(params.get("event") or {})
            return True
        if method == "turn.suspended":
            self._cache_asked_args(params.get("interaction"))
        ev = BorrilEvent(
            type=method,
            instance_id=inst,
            turn_id=str(params.get("turn_id", "")),
            data=params,
        )
        stream_id = params.get("stream_id")
        if stream_id is None:
            slots = self._subscribers.get(inst, [])
        else:
            target = self._streams.get(str(stream_id))
            slots = [] if target is None else [target]
        for slot in slots:
            self._enqueue_subscriber_event(slot, ev)
        return all(slot.queue.qsize() < _EVENT_BURST for slot in slots)

    async def _reader_loop(self) -> None:
        assert self._reader is not None
        _PRINCIPAL.set(None)
        close_error: BaseException = BorrilConnectionLost("borrild closed connection")
        reconnected = False
        try:
            frames = FrameReader(self._reader)
            burst = 0
            while (msg := await frames.read()) is not None:
                if self._handle_frame(msg) and burst < _EVENT_BURST:
                    burst += 1
                    continue
                burst = 0
                await asyncio.sleep(0)
                await asyncio.sleep(0)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            close_error = exc
            if isinstance(exc, OSError):
                close_error = BorrilConnectionLost(f"borrild connection lost: {exc}")
                close_error.__cause__ = exc
        finally:
            if self._reconnect_task is not None:
                self._fail_pending(close_error)
            else:
                if (
                    not self._closing
                    and self.auto_reconnect
                    and not self._managed_stdio
                    and (
                        self._subscribers
                        or self._watches
                        or self._proactive_handlers
                        or self._reply_handlers
                        or self.role == "host"
                    )
                ):
                    reconnected = bool(await self._reconnect())
                if not reconnected:
                    if self._closing:
                        close_error = ConnectionError("BorrilClient closed")
                    else:
                        self._lost = True
                    self._fail_pending_and_close_subscribers(close_error)

    async def _handle_invoke_tool(self, rpc_id: Any, params: dict[str, Any]) -> None:
        self._enter_callback()
        token = _BYPASS_RPC_SEM.set(True)
        call_id = str(params.get("call_id", ""))
        model_call_id = params.get("model_call_id")
        model_call_str = str(model_call_id) if model_call_id is not None else None
        tool_name = str(params.get("tool_name", ""))
        registered = self._tools.get(tool_name)
        replied = False
        ran = False
        try:
            if registered is None:
                replied = True
                await self._reply_ok(
                    rpc_id,
                    {
                        "kind": "error",
                        "message": f"host tool '{tool_name}' is not registered",
                    },
                )
                return

            raw_args = params.get("args")
            self._cache_tool_args(call_id, model_call_str, raw_args)

            validated_args = registered.validate_and_coerce(raw_args)

            instance_id = str(params.get("instance_id", ""))
            ctx = ToolContext(
                call_id=call_id,
                instance_id=instance_id,
                session_id=str(params.get("session_id") or instance_id),
                turn_id=str(params.get("turn_id", "")),
                root_turn_id=str(params.get("root_turn_id", "")),
                depth=int(params.get("depth", 0)),
                approved=bool(params.get("approved", False)),
                timeout_ms=int(params.get("timeout_ms", 60_000)),
                _heartbeat_fn=self._send_heartbeat,
                _receipt_fn=self._send_receipt,
            )

            raw = await registered.invoke(ctx, validated_args)
            ran = True

            if isinstance(raw, SuspendResult):
                await self._reply_ok(rpc_id, raw.to_wire())
            elif isinstance(raw, ToolResult):
                await self._reply_ok(rpc_id, raw.to_wire())
            elif isinstance(raw, ContentPart):
                summary: dict[str, Any] = {"attached": raw.type}
                if raw.media_type is not None:
                    summary["media_type"] = raw.media_type
                if raw.filename is not None:
                    summary["filename"] = raw.filename
                await self._reply_ok(
                    rpc_id,
                    {
                        "kind": "ok",
                        "content": summary,
                        "attachments": [raw.to_wire()],
                    },
                )
            else:
                await self._reply_ok(rpc_id, {"kind": "ok", "content": raw})
            replied = True
        except asyncio.CancelledError:
            if not replied and not self._closing:
                try:
                    await self._reply_ok(
                        rpc_id, {"kind": "error", "message": "Cancelled by host"}
                    )
                except Exception:
                    pass
            raise
        except ToolArgumentError as exc:
            if not replied and not self._closing:
                await self._reply_ok(rpc_id, {"kind": "error", "message": str(exc)})
        except Exception as exc:
            if not replied and not self._closing:
                message = (
                    f"tool '{tool_name}' ran, but its result could not be returned: "
                    f"{exc}"
                    if ran
                    else str(exc)
                )
                await self._reply_ok(rpc_id, {"kind": "error", "message": message})
        except BaseException as exc:
            if not replied and not self._closing:
                await self._reply_ok(
                    rpc_id,
                    {"kind": "error", "message": f"tool {_callback_failure(exc)}"},
                )
            if isinstance(exc, KeyboardInterrupt):
                raise
        finally:
            _BYPASS_RPC_SEM.reset(token)
            self._active_tools.pop(call_id, None)

    async def _handle_invoke_gate(self, rpc_id: Any, params: dict[str, Any]) -> None:
        self._enter_callback()
        token = _BYPASS_RPC_SEM.set(True)
        try:
            instance_id = str(params.get("instance_id", ""))
            template_id = instance_id.split(":", 1)[0] if ":" in instance_id else ""
            port_id = str(params.get("port_id", ""))
            handler = self._gates.get(f"{template_id}:{port_id}")
            if handler is None:
                await self._reply_ok(
                    rpc_id,
                    {
                        "verdict": "fail",
                        "diagnostics": f"no verifier gate registered for '{template_id}:{port_id}'",
                        "retryable": False,
                    },
                )
                return

            ctx = GateContext(
                gate_id=str(params.get("gate_id", "")),
                instance_id=instance_id,
                turn_id=str(params.get("turn_id", "")),
                port_id=port_id,
                attempt=int(params.get("attempt", 1)),
            )
            draft = params.get("draft_output")
            try:
                res = await _call_handler(handler, ctx, draft)

                if isinstance(res, GateResult):
                    await self._reply_ok(rpc_id, res.to_wire())
                elif isinstance(res, dict) and "verdict" in res:
                    await self._reply_ok(rpc_id, res)
                else:
                    await self._reply_ok(
                        rpc_id, {"verdict": "pass", "normalized_output": res}
                    )
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                if not self._closing:
                    await self._reply_ok(
                        rpc_id,
                        {
                            "verdict": "fail",
                            "diagnostics": str(exc),
                            "retryable": False,
                        },
                    )
            except BaseException as exc:
                if not self._closing:
                    await self._reply_ok(
                        rpc_id,
                        {
                            "verdict": "fail",
                            "diagnostics": f"gate {_callback_failure(exc)}",
                            "retryable": False,
                        },
                    )
                if isinstance(exc, KeyboardInterrupt):
                    raise
        finally:
            _BYPASS_RPC_SEM.reset(token)

    async def _handle_invoke_hook(self, rpc_id: Any, params: dict[str, Any]) -> None:
        self._enter_callback()
        token = _BYPASS_RPC_SEM.set(True)
        try:
            hook_name = str(params.get("hook", ""))
            hook_input = params.get("input")
            handler = self._hooks.get(hook_name)
            if handler is None:
                await self._reply_err(
                    rpc_id,
                    RPC_SERVER_ERROR,
                    f"hook '{hook_name}' is not registered on host",
                )
                return

            try:
                res = await _call_handler(handler, hook_input)

                if isinstance(res, (ToolResult, SuspendResult)):
                    res = res.to_wire()
                elif hook_name == "before_provider_request" and isinstance(res, dict):
                    headers = res.get("extra_headers")
                    if isinstance(headers, Mapping):
                        res = {**res, "extra_headers": list(headers.items())}
                await self._reply_ok(rpc_id, res)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                if not self._closing:
                    await self._reply_err(
                        rpc_id,
                        RPC_SERVER_ERROR,
                        f"hook '{hook_name}' failed: {exc}",
                    )
            except BaseException as exc:
                if not self._closing:
                    await self._reply_err(
                        rpc_id,
                        RPC_SERVER_ERROR,
                        f"hook '{hook_name}' {_callback_failure(exc)}",
                    )
                if isinstance(exc, KeyboardInterrupt):
                    raise
        finally:
            _BYPASS_RPC_SEM.reset(token)
