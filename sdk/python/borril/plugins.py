from __future__ import annotations

import importlib.util
import math
import os
import re
import sys
from datetime import timedelta
from pathlib import Path
from typing import (
    Any,
    Callable,
    Iterable,
    Mapping,
    Optional,
    Sequence,
    TypeVar,
    Union,
    cast,
)

from .skills import Skill, SkillSource, resolve_skills
from .tools import Tool

PluginSource = Union["Plugin", "WasmPlugin", "McpServer", str, "os.PathLike[str]"]
Reloadable = Union[Skill, "Plugin", "WasmPlugin", "McpServer", str, "os.PathLike[str]"]
_Reload = TypeVar("_Reload", bound=Reloadable)

_NAME_RE = re.compile(r"^[a-z0-9_-]{1,64}$")


class Plugin:
    """A named bundle of tools, skills and instructions that agents enable.

    A plugin is registered with the daemon once per connection, however many
    agents use it, and the daemon shares it between all of them. An agent
    enables it with `Agent(plugins=[my_plugin])`. Its tools run in this
    process, like the agent's own tools. Its skills join the agent's skills,
    and its instructions are appended to the agent's instructions.

    Plugins built into the daemon, such as `sandbox`, are enabled by name
    instead: `Agent(plugins=["sandbox"])`.

    The daemon never changes a registered plugin. A changed plugin under
    the same name, including one whose skills changed, is loaded as a new
    version that agents started afterwards enable. Sessions already loaded
    keep the version they started with until they hibernate.

    Args:
        name: Name the plugin is registered under: 1 to 64 lowercase letters,
            digits, `-` or `_`.
        tools: Functions or `Tool` objects. Plain functions are wrapped with
            `tool`.
        skills: Skills the model loads on demand. Each entry is a `Skill`, a
            skill directory, or a directory of skill directories.
        pinned_skills: Skills whose instructions are always in the prompt.
        instructions: Text appended to the instructions of every agent that
            enables the plugin.
        description: One-line description shown in `registry_list`.

    Raises:
        ValueError: The name is invalid, a skill path holds no valid skill, or
            two different skills share a name.

    Examples:
        ```python
        notes = Plugin(
            "notes",
            tools=[add_note, search_notes],
            skills=["./skills/note-taking"],
            instructions="Write down anything the user asks you to remember.",
        )
        agent = Agent(model=..., plugins=["sandbox", notes])
        ```
    """

    def __init__(
        self,
        name: str,
        *,
        tools: Sequence[Tool | Callable[..., Any]] = (),
        skills: Sequence[SkillSource] = (),
        pinned_skills: Sequence[SkillSource] = (),
        instructions: str = "",
        description: str = "",
    ) -> None:
        if not _NAME_RE.match(name):
            raise ValueError(
                f"plugin name {name!r} must be 1-64 lowercase letters, digits, '-' or '_'"
            )
        self.name = name
        self.description = description
        self.instructions = instructions.strip()
        self.tools: list[Tool] = [t if isinstance(t, Tool) else Tool(t) for t in tools]
        self.skills, self.pinned_skills = resolve_skills(skills, pinned_skills)
        self._path: Optional[str] = None

    @classmethod
    def from_path(cls, path: str | os.PathLike[str]) -> "Plugin":
        """Loads a plugin from a directory.

        The directory name is the plugin name. Everything in it is optional:

        - `plugin.py`: if it defines a module-level `plugin` that is a
          `Plugin`, that object is returned as is and nothing else is read.
          Otherwise every module-level `Tool`, such as a function decorated
          with `@tool`, becomes one of the plugin's tools, and the module
          docstring's first paragraph its description.
        - `INSTRUCTIONS.md`: the instructions.
        - `skills/`: skill directories, each with a `SKILL.md`.

        ```text
        plugins/notes/
            plugin.py
            INSTRUCTIONS.md
            skills/note-taking/SKILL.md
        ```

        `plugin.py` is imported as a regular module, so it runs with the
        host's permissions. Load only plugins you trust.

        The plugin remembers its directory. An `Agent` loads it from there
        again when it starts, and a client when it reconnects to the
        daemon, importing `plugin.py` anew, so edits made since are
        registered as a new version.

        Args:
            path: The plugin directory.

        Returns:
            The plugin.

        Raises:
            ValueError: The path is not a directory, its name is not a valid
                plugin name, or a skill is invalid.
            OSError: A file cannot be read.
        """
        root = Path(os.path.abspath(path))
        if not root.is_dir():
            raise ValueError(f"{root}: not a plugin directory")
        name = root.name
        tools: list[Tool] = []
        description = ""
        module_file = root / "plugin.py"
        if module_file.is_file():
            module_name = "borril_plugin_" + re.sub(r"\W", "_", name)
            spec = importlib.util.spec_from_file_location(module_name, module_file)
            if spec is None or spec.loader is None:
                raise ValueError(f"{module_file}: cannot be imported")
            module = importlib.util.module_from_spec(spec)
            source = module_file.read_bytes()
            sys.modules[module_name] = module
            try:
                exec(compile(source, str(module_file), "exec"), module.__dict__)
            except BaseException:
                if sys.modules.get(module_name) is module:
                    del sys.modules[module_name]
                raise
            defined = getattr(module, "plugin", None)
            if isinstance(defined, Plugin):
                defined._path = str(root)
                return defined
            tools = [
                value for value in vars(module).values() if isinstance(value, Tool)
            ]
            doc = (module.__doc__ or "").strip()
            description = " ".join(doc.split("\n\n", 1)[0].split())
        instructions_file = root / "INSTRUCTIONS.md"
        instructions = (
            instructions_file.read_text(encoding="utf-8")
            if instructions_file.is_file()
            else ""
        )
        skills_dir = root / "skills"
        skills: list[Skill] = []
        if skills_dir.is_dir() and any(
            (child / "SKILL.md").is_file() for child in skills_dir.iterdir()
        ):
            skills = Skill.discover(skills_dir)
        plugin = cls(
            name,
            tools=tools,
            skills=skills,
            instructions=instructions,
            description=description,
        )
        plugin._path = str(root)
        return plugin

    def to_wire(self) -> dict[str, Any]:
        """Returns the `registry.register_plugin` parameters for this plugin."""
        return {
            "name": self.name,
            "description": self.description,
            "tools": [t.name for t in self.tools],
            "skills": [s.name for s in self.skills],
            "pinned_skills": [s.name for s in self.pinned_skills],
            "instructions": self.instructions,
        }

    def _content(self) -> tuple[Any, ...]:
        return (
            self.to_wire(),
            list(self.skills),
            list(self.pinned_skills),
            [_tool_definition(t) for t in self.tools],
        )

    def __repr__(self) -> str:
        return f"Plugin({self.name!r}, tools={[t.name for t in self.tools]!r})"


class WasmPlugin:
    """A plugin compiled to WebAssembly, loaded and run by the daemon.

    The daemon compiles the module once and shares it between every agent
    that enables it. Each tool call runs in a fresh, sandboxed instance with
    no file or network access; a plugin can only write log lines and read
    the clock. The plugin's name, tools and instructions come from the
    module's manifest, so `name` is known only once the module is loaded.
    A daemon the SDK starts sends its log lines, the plugin's included, to
    the `borril.daemon` logger at their own level; the plugin's info lines
    show with `logging.basicConfig(level=logging.INFO)`.

    `Agent(plugins=["./plugins/convert.wasm"])` creates one for you: any
    path ending in `.wasm` is a WebAssembly plugin. Create one yourself to
    change the limits each call runs under. A limit left as `None` takes
    the daemon's default, set with its `--wasm-*` flags. Each load sends
    the module again, so an edited module, or the same one with other
    limits, becomes a new version of the plugin for agents started
    afterwards; agents already started keep theirs. Limits belong to the
    plugin version, not to an agent: two agents that enable the plugin
    share the limits of the version current when each started.

    Args:
        path: The `.wasm` file. It is resolved to an absolute path here,
            because the daemon may run in another directory.
        fuel: Fuel for one call, roughly the number of WebAssembly
            instructions it may run, including the module's start function.
            The daemon accepts 1 to 1,000,000,000,000 and defaults to
            1,000,000,000.
        memory_mb: Largest linear memory of one call, in MiB, up to 4096.
            Defaults to 64.
        timeout: Longest one call may run, in seconds or as a `timedelta`,
            up to 10 minutes. Defaults to 10 seconds.
        max_output_bytes: Largest result of one call, in bytes of JSON, up
            to 8 MiB. Defaults to 1 MiB.
        max_concurrency: Most calls of the plugin that run at once, across
            all agents, up to 256. Defaults to 4.

    Raises:
        ValueError: A limit is not a positive number. Upper bounds are
            checked by the daemon, which raises `BorrilRpcError` on load.

    Examples:
        ```python
        convert = WasmPlugin(
            "./plugins/convert.wasm", fuel=50_000_000, timeout=2, memory_mb=16
        )
        agent = Agent(model=..., plugins=[convert])
        ```
    """

    def __init__(
        self,
        path: str | os.PathLike[str],
        *,
        fuel: int | None = None,
        memory_mb: int | None = None,
        timeout: float | timedelta | None = None,
        max_output_bytes: int | None = None,
        max_concurrency: int | None = None,
    ) -> None:
        self.path = os.path.abspath(os.path.expanduser(os.fspath(path)))
        self.name: str | None = None
        limits: dict[str, int] = {}
        for key, name, value in (
            ("fuel", "fuel", fuel),
            ("memory_bytes", "memory_mb", memory_mb),
            ("max_output_bytes", "max_output_bytes", max_output_bytes),
            ("max_concurrent_calls", "max_concurrency", max_concurrency),
        ):
            if value is None:
                continue
            if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
                raise ValueError(
                    f"{name} must be a positive whole number, got {value!r}"
                )
            limits[key] = value * 1024 * 1024 if key == "memory_bytes" else value
        if timeout is not None:
            if isinstance(timeout, timedelta):
                seconds = timeout.total_seconds()
            elif isinstance(timeout, (int, float)) and not isinstance(timeout, bool):
                seconds = float(timeout)
            else:
                seconds = math.nan
            if not math.isfinite(seconds) or seconds <= 0:
                raise ValueError(
                    f"timeout must be a positive duration, got {timeout!r}"
                )
            limits["timeout_ms"] = math.ceil(seconds * 1000)
        self.limits = limits

    def to_wire(self) -> dict[str, Any]:
        """Returns the `registry.load_wasm_plugin` parameters for this plugin."""
        params: dict[str, Any] = {"path": self.path}
        if self.limits:
            params["limits"] = dict(self.limits)
        return params

    def __repr__(self) -> str:
        return f"WasmPlugin({self.path!r}, name={self.name!r}, limits={self.limits!r})"


def _tool_definition(t: Tool) -> tuple[Any, ...]:
    return (
        t.name,
        t.description,
        t.params_schema,
        t.concurrency,
        t.trust,
        t.deferred,
        t.timeout_ms,
        t.permission,
    )


class McpServer:
    """An MCP server the daemon connects to, whose tools agents can use.

    The daemon starts a stdio server as a subprocess, or connects to an
    HTTP server with the streamable HTTP transport, and keeps the
    connection: a server that goes away is reconnected on the next call,
    and its tools fail with an error the model reads until it is back.
    Only the tools named in `tools` are offered, as `mcp__NAME__TOOL`, so
    permission rules such as `"mcp__github__*=ask"` match them. Their
    output is untrusted unless `trusted` is true: the model sees it inside an
    `untrusted_data` mark and the judge never sees it.

    `Agent(plugins=[McpServer(...)])` registers the server and enables it;
    agents enable a server registered another way by its plugin name,
    `mcp-NAME`. Registering the same settings again, as a reconnect does,
    keeps the running connection; other settings reconnect it.

    Args:
        name: The server's name: 1 to 32 lowercase letters, digits, `-` or
            `_`.
        tools: The tools to offer, each `"read"` for one that only reads
            and runs without approval, or `"ask"` for one that changes
            something and asks first.
        command: The program of a stdio server. It is run on the daemon's
            machine with only `env` as its environment.
        args: The program's arguments.
        env: The program's whole environment.
        cwd: The program's working directory.
        url: The endpoint of an HTTP server, `http` or `https`.
        headers: Headers sent with every request to an HTTP server, such as
            `{"Authorization": f"Bearer {token}"}`. Redirects are not
            followed, so they never reach another host.
        trusted: Whether the server's output is trusted.
        timeout: Longest one request may take, in seconds or as a
            `timedelta`. Defaults to 15 seconds.

    Raises:
        ValueError: The name is invalid, neither or both of `command` and
            `url` are given, or a tool's kind is not `"read"` or `"ask"`.

    Examples:
        ```python
        github = McpServer(
            "github",
            url="https://api.githubcopilot.com/mcp/",
            headers={"Authorization": f"Bearer {os.environ['GITHUB_TOKEN']}"},
            tools={"search_issues": "read", "create_issue": "ask"},
        )
        agent = Agent(model=..., plugins=[github])
        ```
    """

    def __init__(
        self,
        name: str,
        *,
        tools: Mapping[str, str],
        command: str | None = None,
        args: Sequence[str] = (),
        env: Mapping[str, str] | None = None,
        cwd: str | os.PathLike[str] | None = None,
        url: str | None = None,
        headers: Mapping[str, str] | None = None,
        trusted: bool = False,
        timeout: float | timedelta | None = None,
    ) -> None:
        if not re.fullmatch(r"[a-z0-9_-]{1,32}", name):
            raise ValueError(
                f"MCP server name {name!r} must be 1 to 32 lowercase letters, "
                "digits, '-' or '_'"
            )
        if (command is None) == (url is None):
            raise ValueError("an MCP server needs either command or url")
        for tool, kind in tools.items():
            if kind not in ("read", "ask"):
                raise ValueError(
                    f"MCP tool {tool!r} is {kind!r}; expected 'read' or 'ask'"
                )
        if isinstance(timeout, timedelta):
            timeout = timeout.total_seconds()
        if timeout is not None and timeout <= 0:
            raise ValueError("timeout must be positive")
        self.name = name
        self.tools = dict(tools)
        self.command = command
        self.args = [str(a) for a in args]
        self.env = dict(env or {})
        self.cwd = os.fspath(cwd) if cwd is not None else None
        self.url = url
        self.headers = dict(headers or {})
        self.trusted = trusted
        self.timeout = timeout

    @property
    def plugin_name(self) -> str:
        """The plugin name agents enable the server by: `mcp-NAME`."""
        return f"mcp-{self.name}"

    def to_wire(self) -> dict[str, Any]:
        """Returns the `registry.register_mount` parameters for this server.

        Returns:
            The server's wire parameters, including its transport, tools,
            trust level and either the `command` or `url` settings.
        """
        wire: dict[str, Any] = {
            "id": self.name,
            "transport": "stdio" if self.command is not None else "http",
            "tools": self.tools,
            "trust": "trusted" if self.trusted else "untrusted_external",
        }
        if self.command is not None:
            wire.update(command=self.command, args=self.args, env=self.env)
            if self.cwd is not None:
                wire["cwd"] = self.cwd
        else:
            wire.update(url=self.url, headers=self.headers)
        if self.timeout is not None:
            wire["timeout_secs"] = max(1, math.ceil(self.timeout))
        return wire

    def __repr__(self) -> str:
        target = self.command if self.command is not None else self.url
        return f"McpServer({self.name!r}, {target!r})"


def plugin_name(entry: str | Plugin | WasmPlugin | McpServer) -> str:
    """Returns the name a template enables one resolved plugin entry by.

    Args:
        entry: A plugin name, or a `Plugin`, loaded `WasmPlugin` or `McpServer`.

    Returns:
        The plugin name.

    Raises:
        ValueError: A WebAssembly plugin was not loaded yet, so its manifest
            name is unknown.
    """
    if isinstance(entry, str):
        return entry
    if isinstance(entry, McpServer):
        return entry.plugin_name
    if isinstance(entry, WasmPlugin):
        if entry.name is None:
            raise ValueError(f"WebAssembly plugin {entry.path} has not been loaded")
        return entry.name
    return entry.name


def reload_entry(entry: _Reload) -> _Reload:
    """Reads a path-backed skill or plugin from disk again, keeping others as is.

    Args:
        entry: A skill, plugin or other plugin entry.

    Returns:
        A fresh skill or plugin when `entry` remembers a path, otherwise
            `entry` unchanged.

    Raises:
        ValueError: The path no longer holds a valid skill or plugin.
        OSError: A skill or plugin file cannot be read.
    """
    if isinstance(entry, Skill) and entry._path is not None:
        return cast(_Reload, Skill.from_path(entry._path))
    if isinstance(entry, Plugin) and entry._path is not None:
        return cast(_Reload, Plugin.from_path(entry._path))
    return entry


def reload_entries(entries: Iterable[_Reload]) -> list[_Reload]:
    """Reads every path-backed skill and plugin from the given entries again.

    Args:
        entries: Skill, plugin and other plugin entries.

    Returns:
        The entries, with path-backed skills and plugins loaded anew.

    Raises:
        ValueError: A path no longer holds a valid skill or plugin.
        OSError: A skill or plugin file cannot be read.
    """
    return [reload_entry(entry) for entry in entries]


def resolve_plugins(
    entries: Sequence[PluginSource],
) -> list[str | Plugin | WasmPlugin | McpServer]:
    """Resolves plugin names, paths and plugin objects into plugin entries.

    A path ending in `.wasm` becomes a `WasmPlugin`, a path or path-like
    object that points at a plugin directory becomes a `Plugin` loaded from
    it, and other strings are kept as built-in plugin names.

    Args:
        entries: Plugin entries, or a single entry.

    Returns:
        The resolved entries, ready to register with the daemon.

    Raises:
        TypeError: An entry is not a plugin name, path or plugin object.
        ValueError: A plugin is listed more than once.
    """
    if isinstance(entries, (str, os.PathLike, Plugin, WasmPlugin, McpServer)):
        entries = [entries]
    out: list[str | Plugin | WasmPlugin | McpServer] = []
    for entry in entries:
        if isinstance(entry, (Plugin, WasmPlugin, McpServer)):
            out.append(entry)
        elif isinstance(entry, (str, os.PathLike)) and os.fspath(entry).endswith(
            ".wasm"
        ):
            out.append(WasmPlugin(entry))
        elif isinstance(entry, os.PathLike) or (
            isinstance(entry, str)
            and (entry.startswith((".", "~")) or "/" in entry or os.sep in entry)
        ):
            out.append(Plugin.from_path(os.path.expanduser(os.fspath(entry))))
        elif isinstance(entry, str):
            out.append(entry)
        else:
            raise TypeError(f"expected a plugin name, path or Plugin, got {entry!r}")
    names = [
        p
        if isinstance(p, str)
        else p.path
        if isinstance(p, WasmPlugin)
        else p.plugin_name
        if isinstance(p, McpServer)
        else p.name
        for p in out
    ]
    if len(set(names)) != len(names):
        raise ValueError(f"a plugin is listed more than once: {names}")
    return out
