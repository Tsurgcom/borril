from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Mapping, Optional, Union

BASE_PROMPT_MODES = ("default", "minimal", "none")
ENVIRONMENT_MODES = ("default", "none")


@dataclass(frozen=True)
class CustomPrompt:
    """Your own text for a built-in prompt layer, in place of Borril's.

    Pass it as `base_prompt` or `environment` to `Agent` or `upsert_template`.

    Args:
        text: The text the layer shows the model.

    Examples:
        ```python
        Agent(model=..., base_prompt=CustomPrompt("You are terse and exact."))
        ```
    """

    text: str


PromptChoice = Union[str, CustomPrompt]


def _choice_to_wire(name: str, value: PromptChoice, modes: tuple[str, ...]) -> Any:
    """Converts a named prompt mode or custom prompt to its wire form."""
    if isinstance(value, CustomPrompt):
        return {"custom": value.text}
    if isinstance(value, str) and value in modes:
        return value
    allowed = ", ".join(repr(m) for m in modes)
    raise ValueError(
        f"{name} must be one of {allowed} or a CustomPrompt, got {value!r}"
    )


def prompt_to_wire(
    *,
    base_prompt: PromptChoice = "default",
    purpose: Optional[str] = None,
    project_instructions: Optional[Mapping[str, str]] = None,
    environment: PromptChoice = "default",
    surface: Optional[str] = None,
) -> dict[str, Any]:
    """Builds the wire fields for an agent's prompt configuration.

    Default choices are omitted so the daemon applies its own defaults.

    Args:
        base_prompt: Built-in base prompt mode or custom text.
        purpose: What the agent is for, shown in its prompt, or `None`.
        project_instructions: Project instruction texts keyed by source path.
        environment: Built-in environment prompt mode or custom text.
        surface: Named interface surface, such as `"cli"`, or `None`.

    Returns:
        Wire field names mapped to their configured values.

    Raises:
        ValueError: A prompt choice is not a known mode or `CustomPrompt`.
    """
    wire: dict[str, Any] = {}
    base = _choice_to_wire("base_prompt", base_prompt, BASE_PROMPT_MODES)
    if base != "default":
        wire["base_prompt"] = base
    env = _choice_to_wire("environment", environment, ENVIRONMENT_MODES)
    if env != "default":
        wire["environment"] = env
    if purpose is not None:
        wire["purpose"] = purpose
    if project_instructions:
        wire["project_instructions"] = [
            {"source": str(source), "text": str(text)}
            for source, text in project_instructions.items()
        ]
    if surface is not None:
        wire["surface"] = surface
    return wire
