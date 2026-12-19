from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Optional


def _outcome_parts(outcome: Any) -> tuple[Optional[str], dict[str, Any]]:
    if isinstance(outcome, dict) and len(outcome) == 1:
        kind, body = next(iter(outcome.items()))
        return str(kind), body if isinstance(body, dict) else {}
    return None, {}


@dataclass(frozen=True)
class SubagentResult:
    """How one run of a subagent ended.

    A stopped subagent keeps its history, so resume it with
    `Session.resume_subagent` instead of spawning a new one.

    Attributes:
        id: Stable subagent ID, used to resume, stop or discard it.
        template_id: Template the subagent runs.
        status: `"running"`, `"waiting"` (for an approval), `"stopped"` (interrupted,
            work kept), `"completed"` or `"failed"`.
        outcome: The run's outcome as the daemon sent it, keyed by `Completed`,
            `Failed`, `GateFailed` or `Suspended`, or `None` before the first run ends.
    """

    id: str
    template_id: str
    status: str
    outcome: Optional[dict[str, Any]] = None

    @property
    def output(self) -> Any:
        """Returns the reply of a completed run, or `None`."""
        kind, body = _outcome_parts(self.outcome)
        return body.get("output") if kind == "Completed" else None

    @property
    def error(self) -> Optional[str]:
        """Returns why a failed or stopped run ended, or `None`."""
        kind, body = _outcome_parts(self.outcome)
        if kind == "Failed":
            return str(body.get("detail", ""))
        if kind == "GateFailed":
            return str(body.get("diagnostics", ""))
        return None

    @property
    def interaction(self) -> Optional[dict[str, Any]]:
        """Returns the approval a waiting subagent asks for, or `None`."""
        kind, body = _outcome_parts(self.outcome)
        if kind == "Suspended":
            interaction = body.get("interaction")
            return interaction if isinstance(interaction, dict) else None
        return None

    @classmethod
    def from_wire(cls, data: dict[str, Any]) -> "SubagentResult":
        """Builds a result from the daemon's `subagent.resume` reply.

        Args:
            data: The reply object.

        Returns:
            The parsed result.
        """
        return cls(
            id=str(data["subagent_id"]),
            template_id=str(data.get("template_id", "")),
            status=str(data.get("status", "")),
            outcome=data.get("outcome"),
        )


@dataclass(frozen=True)
class Subagent(SubagentResult):
    """A durable subagent that an agent spawned, with its task and latest outcome.

    Subagents persist like sessions. Stopping one, by cancelling its parent's turn,
    with `Session.stop_subagent` or by restarting the daemon, keeps its history, and
    only `Session.discard_subagent` deletes it.

    Attributes:
        id: Stable subagent ID, used to resume, stop or discard it.
        template_id: Template the subagent runs.
        status: `"running"`, `"waiting"` (for an approval), `"stopped"`
            (interrupted, work kept), `"completed"` or `"failed"`.
        outcome: The latest run's outcome as the daemon sent it, or `None`
            before the first run ends.
        task: The brief the parent gave it.
        parent_id: Instance that spawned it, as `template_id:key`.
        depth: How deep it sits below the session, starting at 1.
        runs: How many times it has run.
        created_at_ms: When it was spawned, in milliseconds since the Unix epoch.
        updated_at_ms: When its status last changed, in milliseconds since the Unix epoch.
    """

    task: Any = None
    parent_id: str = ""
    depth: int = 1
    runs: int = 0
    created_at_ms: int = 0
    updated_at_ms: int = 0

    @property
    def instance_id(self) -> str:
        """Returns the subagent's own instance ID, as `template_id:subagent_id`."""
        return f"{self.template_id}:{self.id}"

    @classmethod
    def from_wire(cls, data: dict[str, Any]) -> "Subagent":
        """Builds a subagent from a record in the daemon's `subagent.list` reply.

        Args:
            data: One record from the reply.

        Returns:
            The parsed subagent.
        """
        return cls(
            id=str(data["subagent_id"]),
            template_id=str(data.get("template_id", "")),
            status=str(data.get("status", "")),
            outcome=data.get("outcome"),
            task=data.get("task"),
            parent_id=str(data.get("parent_id", "")),
            depth=int(data.get("depth", 1)),
            runs=int(data.get("runs", 0)),
            created_at_ms=int(data.get("created_at_ms", 0)),
            updated_at_ms=int(data.get("updated_at_ms", 0)),
        )
