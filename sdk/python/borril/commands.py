from __future__ import annotations

import inspect
import re
from typing import Any, Callable, Optional, TypedDict

from .tools import Tool, _parse_docstring

_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_.:-]{0,63}$")
HANDLER_TOOL_PREFIX = "command__"


class CommandInfo(TypedDict, total=False):
    """A slash command as `Session.commands` lists it.

    Attributes:
        name: The name typed after `/`.
        description: One line for a menu.
        kind: `"ui"`, `"session"`, `"prompt"`, `"skill"` or `"handler"`.
        source: `"builtin"`, `"skill"`, `"plugin"` or `"host"`.
        plugin: The plugin that registered it, if any.
        args_schema: JSON Schema of the arguments.
        arg_hint: Placeholder a menu shows after the name.
    """

    name: str
    description: str
    kind: str
    source: str
    plugin: str
    args_schema: dict[str, Any]
    arg_hint: str


class CommandResult(TypedDict, total=False):
    """What a command returned, when a line ran a command instead of a turn.

    Attributes:
        name: The command's name.
        kind: The command's kind. A `"ui"` command is left to the interface.
        result: The command's result, such as a compaction report or a
            handler's return value.
        switch_to: Session key to continue in, after `/new` or `/fork`.
        is_error: Whether a handler reported an error.
    """

    name: str
    kind: str
    result: Any
    switch_to: str
    is_error: bool


class Command:
    """A slash command users can type in a chat interface.

    Build one with `Command.prompt`, `Command.skill`, `Command.ui` or the
    `@command` decorator, and pass it to `Agent(commands=[...])`. A command
    the host registers overrides a built-in, skill or plugin command of the
    same name.

    Attributes:
        name: The name typed after `/`.
        kind: `"prompt"`, `"skill"`, `"ui"` or `"handler"`.
        description: One line for a menu.
        prompt_text: For a `"prompt"` command, the instructions the model
            reads before the rest of the line.
        skill_id: For a `"skill"` command, the skill it loads.
        handler: For a `"handler"` command, the tool that runs it.
        arg_hint: Placeholder a menu shows after the name.
    """

    def __init__(
        self,
        name: str,
        *,
        kind: str,
        description: str = "",
        prompt: Optional[str] = None,
        skill: Optional[str] = None,
        handler: Optional[Tool] = None,
        arg_hint: Optional[str] = None,
    ) -> None:
        """Creates a command; prefer `Command.prompt`, `Command.skill`,
        `Command.ui` or `@command`.

        Args:
            name: The name typed after `/`: lowercase letters, digits, `-`,
                `_`, `.` and `:`.
            kind: `"prompt"`, `"skill"`, `"ui"` or `"handler"`.
            description: One line for a menu.
            prompt: For `"prompt"`, the instructions the model reads before
                the rest of the line.
            skill: For `"skill"`, the name of the skill to load.
            handler: For `"handler"`, the tool that runs when the user types
                the command; its parameters are the command's arguments.
            arg_hint: Placeholder a menu shows after the name.

        Raises:
            ValueError: `name` has characters outside the allowed set.
        """
        if not _NAME_RE.match(name):
            raise ValueError(
                f"invalid command name {name!r}: use lowercase letters, digits, "
                "'-', '_', '.' and ':'"
            )
        self.name = name
        self.kind = kind
        self.description = description
        self.prompt_text = prompt
        self.skill_id = skill
        self.handler = handler
        self.arg_hint = arg_hint

    @classmethod
    def prompt(
        cls,
        name: str,
        instructions: str,
        *,
        description: str = "",
        arg_hint: Optional[str] = "[message]",
    ) -> "Command":
        """Adds instructions ahead of the rest of the line, then sends it.

        Args:
            name: The name typed after `/`.
            instructions: Text the model reads before the message.
            description: One line for a menu.
            arg_hint: Placeholder a menu shows after the name.

        Returns:
            The command.
        """
        return cls(
            name,
            kind="prompt",
            description=description,
            prompt=instructions,
            arg_hint=arg_hint,
        )

    @classmethod
    def skill(cls, name: str, skill: str, *, description: str = "") -> "Command":
        """Loads one of the agent's skills under another name.

        Every skill already appears as `/skill-name`; use this for an alias.

        Args:
            name: The name typed after `/`.
            skill: Name of the skill to load.
            description: One line for a menu.

        Returns:
            The command.
        """
        return cls(name, kind="skill", description=description, skill=skill)

    @classmethod
    def ui(cls, name: str, *, description: str = "") -> "Command":
        """Lists a command that only the user interface handles.

        Args:
            name: The name typed after `/`.
            description: One line for a menu.

        Returns:
            The command.
        """
        return cls(name, kind="ui", description=description)

    def to_wire(self) -> dict[str, Any]:
        """Returns the command as the daemon's template registration takes it."""
        wire: dict[str, Any] = {
            "name": self.name,
            "kind": self.kind,
            "description": self.description,
        }
        if self.prompt_text is not None:
            wire["prompt"] = self.prompt_text
        if self.skill_id is not None:
            wire["skill"] = self.skill_id
        if self.handler is not None:
            wire["tool"] = self.handler.name
            wire["args_schema"] = self.handler.params_schema
        if self.arg_hint is not None:
            wire["arg_hint"] = self.arg_hint
        return wire


def command(
    fn: Optional[Callable[..., Any]] = None,
    *,
    name: Optional[str] = None,
    description: Optional[str] = None,
    arg_hint: Optional[str] = None,
) -> Any:
    """Turns a function into a slash command the user invokes, like a tool.

    The function's parameters are the command's typed arguments, and its
    return value is the command's result. The model never sees it. The
    docstring's first line is the menu description.

    Args:
        fn: The function, when used as `@command` without arguments.
        name: The name typed after `/`; defaults to the function name with
            `_` replaced by `-`.
        description: Menu description to use instead of the docstring's first
            line.
        arg_hint: Placeholder a menu shows after the name.

    Returns:
        A `Command`, or a decorator that makes one.

    Raises:
        ValueError: The name has characters outside the set `Command` allows.
        TypeError: The annotation of a parameter names a type that cannot be
            found.

    Examples:
        ```python
        @command(arg_hint="<order>")
        def refund_status(order_id: str) -> str:
            '''Show the refund status of an order.'''
            return lookup_refund(order_id)

        agent = Agent(model=..., commands=[refund_status])
        ```
    """

    def wrap(f: Callable[..., Any]) -> Command:
        command_name = name or f.__name__.replace("_", "-")
        summary = _parse_docstring(inspect.getdoc(f))[0].partition("\n")[0]
        tool = Tool(
            f,
            name=HANDLER_TOOL_PREFIX + command_name.replace("-", "_").replace(".", "_"),
            description=description or summary or command_name,
        )
        return Command(
            command_name,
            kind="handler",
            description=(description or summary or "").strip(),
            handler=tool,
            arg_hint=arg_hint,
        )

    return wrap(fn) if fn is not None else wrap
