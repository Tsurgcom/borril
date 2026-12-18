from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional

from .wire import CONFIRMATION_REQUIRED_CODE as CONFIRMATION_REQUIRED_CODE

ASK_USER_TOOL = "ask_user"
"""Name of the built-in `ask_user` tool: the model writes one to four
multiple-choice questions and the turn suspends until a person answers with
`Session.answer` or declines."""
ASK_USER_KIND = "ask_user"
TOOL_APPROVAL_KIND = "tool_approval"
_LEGACY_TOOL_APPROVAL_KIND = "tainted_tool_approval"
PLAN_APPROVAL_KIND = "plan_approval"
"""The `kind` of a suspension asking a person to approve a plan. Its payload
holds the `plan` text."""
APPROVAL_QUESTION = "decision"
APPROVE_OPTION = "approve"
ALWAYS_OPTION = "always"
REJECT_OPTION = "reject"
_MAX_TITLE_CHARS = 120
_MAX_BODY_CHARS = 8_000
_MAX_QUESTION_CHARS = 500


@dataclass(frozen=True)
class DialogOption:
    """One choice of a dialog question.

    Attributes:
        id: Identifies the option within its question.
        label: A short label.
        description: What choosing it means, or `None`.
    """

    id: str
    label: str
    description: Optional[str] = None

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "DialogOption":
        """Reads an option from its wire form.

        Args:
            raw: The option as the daemon sends it.

        Returns:
            The option.
        """
        return cls(
            id=str(raw.get("id", "")),
            label=str(raw.get("label", "")),
            description=raw.get("description"),
        )


@dataclass(frozen=True)
class DialogQuestion:
    """One multiple-choice question of a dialog.

    Attributes:
        id: Identifies the question within its dialog.
        text: The question as the person reads it.
        options: Two to six options.
        multi_select: Whether more than one option may be chosen.
        allow_free_text: Whether the person may answer in their own words.
        recommended: The id of the option the asker recommends, or `None`.
    """

    id: str
    text: str
    options: tuple[DialogOption, ...]
    multi_select: bool = False
    allow_free_text: bool = False
    recommended: Optional[str] = None

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "DialogQuestion":
        """Reads a question from its wire form.

        Args:
            raw: The question as the daemon sends it.

        Returns:
            The question.
        """
        return cls(
            id=str(raw.get("id", "")),
            text=str(raw.get("text", "")),
            options=tuple(DialogOption.from_wire(o) for o in raw.get("options", [])),
            multi_select=bool(raw.get("multi_select", False)),
            allow_free_text=bool(raw.get("allow_free_text", False)),
            recommended=raw.get("recommended"),
        )


@dataclass(frozen=True)
class Dialog:
    """Multiple-choice questions for a person, in the shape every client shares.

    The same shape carries a question the model asked with `ask_user`, the
    choices of a tool or plan approval, and a confirmation a command needs,
    such as a switch of a large conversation to another model.

    Attributes:
        id: Identifies the dialog.
        title: One line that says what is asked.
        body: Markdown shown under the title; may be empty.
        questions: One to four questions, answered together.
    """

    id: str
    title: str
    body: str = ""
    questions: tuple[DialogQuestion, ...] = field(default_factory=tuple)

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "Dialog":
        """Reads a dialog from its wire form.

        Args:
            raw: The dialog as the daemon sends it.

        Returns:
            The dialog.
        """
        return cls(
            id=str(raw.get("id", "")),
            title=str(raw.get("title", "")),
            body=str(raw.get("body", "") or ""),
            questions=tuple(
                DialogQuestion.from_wire(q) for q in raw.get("questions", [])
            ),
        )


@dataclass(frozen=True)
class DialogAnswer:
    """A person's answer to one question of a dialog.

    Attributes:
        question_id: The question answered.
        selected: The ids of the chosen options; at most one for a
            single-select question.
        text: The person's own words, when the question allows them.
    """

    question_id: str
    selected: tuple[str, ...] = ()
    text: Optional[str] = None

    @classmethod
    def choose(cls, question_id: str, *options: str) -> "DialogAnswer":
        """Answers `question_id` by choosing `options`.

        Args:
            question_id: The question answered.
            *options: The ids of the chosen options.

        Returns:
            The answer.
        """
        return cls(question_id=question_id, selected=tuple(options))

    def to_wire(self) -> dict[str, Any]:
        """Returns the answer in its wire form.

        Returns:
            The answer as the daemon reads it.
        """
        out: dict[str, Any] = {
            "question_id": self.question_id,
            "selected": list(self.selected),
        }
        if self.text is not None:
            out["text"] = self.text
        return out

    @classmethod
    def from_wire(cls, raw: dict[str, Any]) -> "DialogAnswer":
        """Reads an answer from its wire form.

        Args:
            raw: The answer as the daemon sends it.

        Returns:
            The answer.
        """
        return cls(
            question_id=str(raw.get("question_id", "")),
            selected=tuple(str(s) for s in raw.get("selected", [])),
            text=raw.get("text"),
        )


@dataclass(frozen=True)
class Confirmation:
    """The answer to a confirmation, passed when the command is repeated.

    Attributes:
        dialog_id: The id of the dialog that was shown.
        option: The option the person chose.
    """

    dialog_id: str
    option: str

    def to_wire(self) -> dict[str, Any]:
        """Returns the confirmation in its wire form.

        Returns:
            The confirmation as the daemon reads it.
        """
        return {"dialog_id": self.dialog_id, "option": self.option}


def _truncate(text: str, limit: int) -> str:
    if len(text) <= limit:
        return text
    return text[: limit - 1] + "…"


def is_tool_approval(kind: str) -> bool:
    """Returns whether an interaction kind asks for tool approval.

    Accepts the pre-0.15 `tainted_tool_approval` kind from older daemons as
    well as `tool_approval`.

    Args:
        kind: The interaction's kind.

    Returns:
        Whether the kind is a tool approval.
    """
    return kind in (TOOL_APPROVAL_KIND, _LEGACY_TOOL_APPROVAL_KIND)


def interaction_dialog(
    kind: str, interaction_id: str, prompt: str, payload: Any
) -> Optional[Dialog]:
    """Returns the dialog a pending interaction asks, or `None`.

    A question from `ask_user` carries its dialog. A tool approval offers
    approve, approve and allow similar calls, and reject with a reason; a plan
    approval offers approve and keep planning with feedback. A host hook's own
    question or any other interaction kind has none.

    Args:
        kind: The interaction's kind.
        interaction_id: The interaction's id.
        prompt: The interaction's prompt.
        payload: The interaction's payload.

    Returns:
        The dialog, or `None`.
    """
    payload = payload if isinstance(payload, dict) else {}
    title = _truncate(prompt, _MAX_TITLE_CHARS)
    if kind == ASK_USER_KIND:
        raw = payload.get("dialog")
        if not isinstance(raw, dict):
            return None
        dialog = Dialog.from_wire(raw)
        return dialog if dialog.id == interaction_id else None
    if is_tool_approval(kind):
        tool = payload.get("tool_name")
        tool = tool if isinstance(tool, str) else "the tool"
        return Dialog(
            id=interaction_id,
            title=title,
            questions=(
                DialogQuestion(
                    id=APPROVAL_QUESTION,
                    text=_truncate(f"Run {tool}?", _MAX_QUESTION_CHARS),
                    options=(
                        DialogOption(APPROVE_OPTION, "Approve", "Run this call once."),
                        DialogOption(
                            ALWAYS_OPTION,
                            "Approve and allow similar calls",
                            "Run it, and run matching calls in this conversation "
                            "without asking.",
                        ),
                        DialogOption(
                            REJECT_OPTION,
                            "Reject",
                            "Don't run it. Your words, if any, tell the model why.",
                        ),
                    ),
                    allow_free_text=True,
                ),
            ),
        )
    if kind == PLAN_APPROVAL_KIND:
        plan = payload.get("plan")
        return Dialog(
            id=interaction_id,
            title=title,
            body=_truncate(plan if isinstance(plan, str) else "", _MAX_BODY_CHARS),
            questions=(
                DialogQuestion(
                    id=APPROVAL_QUESTION,
                    text="Approve this plan and leave plan mode?",
                    options=(
                        DialogOption(
                            APPROVE_OPTION,
                            "Approve",
                            "Leave plan mode and carry out the plan.",
                        ),
                        DialogOption(
                            REJECT_OPTION,
                            "Keep planning",
                            "Stay in plan mode. Your words, if any, are feedback "
                            "on the plan.",
                        ),
                    ),
                    allow_free_text=True,
                ),
            ),
        )
    return None
