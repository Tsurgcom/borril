from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional


@dataclass(frozen=True)
class Reply:
    """The reply of a turn the host did not start, passed to `Agent.on_reply`.

    Turns that a schedule starts, including wake-ups the agent set itself with
    `schedule_wakeup`, and turns that a proactive check starts both end in a
    reply nobody is waiting for. The host decides how it reaches the user.

    Attributes:
        source: `"schedule"` or `"proactive"`.
        template_id: Template of the session.
        key: Key of the session, as passed to `Agent.session`.
        instance_id: Session as `template_id:key`.
        turn_id: The turn.
        outcome: `"completed"`, `"failed"`, `"gate_failed"`, or `"suspended"`
            when the turn waits for an approval.
        text: The answer, when the turn completed with text.
        error: What went wrong, for failed turns.
        interaction: The pending approval, for suspended turns. Answer it with
            `Session.resume`.
        data: The raw notification from the daemon.
    """

    source: str
    template_id: str
    key: str
    instance_id: str
    turn_id: str
    outcome: str
    text: Optional[str] = None
    error: Optional[str] = None
    interaction: Optional[dict[str, Any]] = None
    data: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_wire(cls, method: str, params: dict[str, Any]) -> "Reply":
        """Builds a reply from a `schedule.turn_*` or `proactive.turn_*` notification.

        Args:
            method: Notification method, such as `schedule.turn_finished`.
            params: Notification parameters.

        Returns:
            The reply.
        """
        suspended = method.endswith("turn_suspended")
        output = params.get("output")
        error = params.get("error")
        if error is None and params.get("detail") is not None:
            error = str(params["detail"])
        interaction = params.get("interaction")
        return cls(
            source="schedule" if method.startswith("schedule.") else "proactive",
            template_id=str(params.get("template_id", "")),
            key=str(params.get("key", "")),
            instance_id=str(params.get("instance_id", "")),
            turn_id=str(params.get("turn_id", "")),
            outcome="suspended" if suspended else str(params.get("outcome", "")),
            text=output if isinstance(output, str) else None,
            error=error,
            interaction=interaction if isinstance(interaction, dict) else None,
            data=dict(params),
        )
