from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional


@dataclass(frozen=True)
class ProactiveEvent:
    """Something that happened because of a proactive wake, passed to `Agent.on_proactive`.

    Checks that decide not to act, or are skipped, send no event. The daemon
    stores every event but `"turn_started"`, and sends stored events in order
    once a host that registered the template is connected, so they also cover
    time the host was away and proactive turns that recovery ended after a
    restart. A failed check is also listed in the session's `events_since` as a
    `ProactiveCheckFailed` event.

    Attributes:
        kind: `"turn_started"`, `"turn_suspended"`, `"turn_finished"` or
            `"check_failed"`.
        template_id: Template of the session.
        key: Key of the session, as passed to `Agent.session`.
        instance_id: Session as `template_id:key`.
        turn_id: The proactive turn, or `None` for `"check_failed"`.
        outcome: For `"turn_finished"`: `"completed"`, `"failed"` or `"gate_failed"`.
        text: The turn's answer when it completed with text.
        error: What went wrong, for `"check_failed"` and failed turns.
        cursor: Position of a stored event in the daemon's event log, or `None`
            for `"turn_started"`. Later events have larger cursors.
        data: The raw notification from the daemon.
    """

    kind: str
    template_id: str
    key: str
    instance_id: str
    turn_id: Optional[str] = None
    outcome: Optional[str] = None
    text: Optional[str] = None
    error: Optional[str] = None
    cursor: Optional[int] = None
    data: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_wire(cls, method: str, params: dict[str, Any]) -> "ProactiveEvent":
        """Builds an event from a `proactive.*` notification.

        Args:
            method: Notification method, such as `proactive.turn_finished`.
            params: Notification parameters.

        Returns:
            The event.
        """
        output = params.get("output")
        error = params.get("error")
        cursor = params.get("cursor")
        if error is None and params.get("detail") is not None:
            error = str(params["detail"])
        return cls(
            kind=method.split(".", 1)[-1],
            template_id=str(params.get("template_id", "")),
            key=str(params.get("key", "")),
            instance_id=str(params.get("instance_id", "")),
            turn_id=params.get("turn_id"),
            outcome=params.get("outcome"),
            text=output if isinstance(output, str) else None,
            error=error,
            cursor=cursor if isinstance(cursor, int) else None,
            data=dict(params),
        )
