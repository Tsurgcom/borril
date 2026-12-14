from __future__ import annotations

from dataclasses import dataclass, fields
from pathlib import Path
from typing import Optional, Sequence, Union

PathLike = Union[str, Path]

_U32_MAX = 2**32 - 1
_U64_MAX = 2**64 - 1
_LIMITS = {
    "cpu_secs": ("--sandbox-cpu-secs", _U64_MAX),
    "memory_mib": ("--sandbox-memory-mib", _U64_MAX),
    "max_procs": ("--sandbox-max-procs", _U32_MAX),
    "max_file_mib": ("--sandbox-max-file-mib", _U64_MAX),
    "max_open_files": ("--sandbox-max-open-files", _U32_MAX),
    "quota_mib": ("--sandbox-quota-mib", _U64_MAX),
    "expire_days": ("--sandbox-expire-days", _U64_MAX),
}
_PATHS = {
    "root": "--sandbox-root",
    "cgroup": "--sandbox-cgroup",
    "bwrap": "--sandbox-bwrap",
}


@dataclass(frozen=True)
class Sandbox:
    """Settings for the built-in sandbox of the daemon an agent starts.

    The daemon applies them to every agent that enables the `sandbox` or
    `sandbox-net` plugin. A limit left as `None` keeps the daemon's default,
    and `0` turns it off.

    Attributes:
        network: Offer the `sandbox-net` plugin, whose commands can use the
            host network. Agents still choose it with
            `plugins=["sandbox-net"]`; `sandbox` stays offline either way.
            Off by default, and a daemon started without it rejects agents
            that enable `sandbox-net`.
        cpu_secs: CPU seconds each process of a command may use.
        memory_mib: Memory each process may use, in MiB.
        max_procs: Processes and threads a command may run.
        max_file_mib: Largest file a command may write, in MiB.
        max_open_files: Files each process may hold open.
        quota_mib: Most a workspace may hold, in MiB.
        expire_days: Days a workspace may go unused before it is removed.
        cgroup: A delegated cgroup v2 directory to run each command in its own
            cgroup under, for whole-command memory and process caps.
        root: Directory for the workspaces. Defaults to `<db>.sandbox`, or a
            temporary directory for an in-memory database.
        bwrap: The `bwrap` executable, by path or by name on `PATH`.
        read_only_paths: Absolute host paths mounted read-only at the same
            place inside the sandbox, such as a project the agent may read but
            not change, or a toolchain under `/opt`. Paths under `/tmp` work;
            `/`, `/tmp` itself, paths under `/proc`, `/dev` or `/workspace`,
            and paths that hold the workspace root or lie inside it are
            refused.

    To put files into a session's workspace, or read what the agent left
    there, use the directory `Session.workspace()` returns.

    Examples:
        ```python
        Agent(
            model="anthropic/claude-sonnet-5-5",
            plugins=["sandbox"],
            sandbox=Sandbox(
                cpu_secs=30,
                memory_mib=512,
                quota_mib=200,
                read_only_paths=["/home/me/src/project"],
            ),
        )
        ```
    """

    network: bool = False
    cpu_secs: Optional[int] = None
    memory_mib: Optional[int] = None
    max_procs: Optional[int] = None
    max_file_mib: Optional[int] = None
    max_open_files: Optional[int] = None
    quota_mib: Optional[int] = None
    expire_days: Optional[int] = None
    cgroup: Optional[PathLike] = None
    root: Optional[PathLike] = None
    bwrap: Optional[PathLike] = None
    read_only_paths: Sequence[PathLike] = ()

    def __post_init__(self) -> None:
        if isinstance(self.read_only_paths, (str, Path)):
            raise TypeError("read_only_paths must be a list of paths")
        paths = tuple(Path(p) for p in self.read_only_paths)
        for path in paths:
            if not path.is_absolute():
                raise ValueError(f"read-only path {str(path)!r} must be absolute")
            if ".." in path.parts:
                raise ValueError(f"read-only path {str(path)!r} must not contain '..'")
            if path in (Path("/"), Path("/tmp")) or any(
                path == Path(owned) or Path(owned) in path.parents
                for owned in ("/proc", "/dev", "/workspace")
            ):
                raise ValueError(
                    f"read-only path {str(path)!r} is one the sandbox mounts itself"
                )
        object.__setattr__(self, "read_only_paths", paths)
        if not isinstance(self.network, bool):
            raise TypeError("network must be True or False")
        for name, (_, most) in _LIMITS.items():
            value = getattr(self, name)
            if value is None:
                continue
            if isinstance(value, bool) or not isinstance(value, int):
                raise TypeError(f"{name} must be a whole number or None")
            if value < 0:
                raise ValueError(f"{name} must not be negative (0 means no limit)")
            if value > most:
                raise ValueError(f"{name} must be at most {most}")
        for name in _PATHS:
            value = getattr(self, name)
            if value is None:
                continue
            if not isinstance(value, (str, Path)):
                raise TypeError(f"{name} must be a path")
            if not str(value):
                raise ValueError(f"{name} must not be empty")

    def to_args(self) -> list[str]:
        """Returns the `borrild` command-line flags for these settings.

        Returns:
            The flags, such as `["--sandbox-cpu-secs", "30"]`.
        """
        args: list[str] = []
        if self.network:
            args.append("--sandbox-network")
        for field in fields(self):
            if field.name in _LIMITS:
                value = getattr(self, field.name)
                if value is not None:
                    args.extend([_LIMITS[field.name][0], str(value)])
            elif field.name in _PATHS:
                value = getattr(self, field.name)
                if value is not None:
                    args.extend([_PATHS[field.name], str(value)])
        for path in self.read_only_paths:
            args.extend(["--sandbox-read-only", str(path)])
        return args
