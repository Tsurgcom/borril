from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from typing import Any, Optional, Union

Interval = Union[timedelta, float, int]


def _interval_ms(value: Interval, name: str) -> int:
    """Converts a timedelta or number of seconds to non-negative milliseconds."""
    if isinstance(value, timedelta):
        ms = round(value.total_seconds() * 1000)
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        ms = round(float(value) * 1000)
    else:
        raise TypeError(f"{name} must be a timedelta or a number of seconds")
    if ms < 0:
        raise ValueError(f"{name} must not be negative")
    return ms


def schedule_timing(
    at: Optional[datetime], delay: Optional[Interval], every: Optional[Interval]
) -> dict[str, int]:
    """Builds the wire timing fields for a schedule request.

    Args:
        at: Absolute time to fire, or `None`.
        delay: Delay before firing, as a timedelta or seconds, or `None`.
        every: Repeat interval, as a timedelta or seconds, or `None`.

    Returns:
        Wire timing field names mapped to milliseconds.

    Raises:
        ValueError: No timing was given, both `at` and `delay` were given, or an
            interval is negative.
        TypeError: `at` is not a datetime or an interval is not a timedelta or
            number of seconds.
    """
    if at is not None and delay is not None:
        raise ValueError("give at most one of `at` and `delay`")
    if at is None and delay is None and every is None:
        raise ValueError("give `at`, `delay` or `every`")
    timing: dict[str, int] = {}
    if at is not None:
        if not isinstance(at, datetime):
            raise TypeError("at must be a datetime")
        timing["at_ms"] = max(0, round(at.timestamp() * 1000))
    if delay is not None:
        timing["delay_ms"] = _interval_ms(delay, "delay")
    if every is not None:
        timing["every_ms"] = _interval_ms(every, "every")
    return timing


@dataclass(frozen=True)
class Schedule:
    """A durable schedule that sends a message to an agent session later.

    Schedules survive daemon restarts when the daemon uses a database file, and wake a
    hibernated session when they fire. The turn a schedule starts is recorded like any
    other, so read its result with `Session.history` or by subscribing to the instance.

    Attributes:
        id: Schedule ID, used to cancel it.
        instance_id: Session the schedule sends to, as `template_id:key`.
        kind: `"once"` or `"every"`.
        next_fire_at_ms: Next firing in milliseconds since the Unix epoch, or `None` once
            a one-off schedule has fired or the schedule is cancelled.
        interval_ms: Repeat interval in milliseconds, or `None` for a one-off schedule.
        message: Message payload the schedule sends.
        created_by: `"host"` for schedules the application created, `"agent"` for wake-ups
            the agent set itself.
        fire_count: How many times the schedule has fired.
        port_id: Port that receives the message.
    """

    id: str
    instance_id: str
    kind: str
    next_fire_at_ms: Optional[int]
    interval_ms: Optional[int]
    message: Any
    created_by: str
    fire_count: int = 0
    port_id: str = ""

    @property
    def next_fire_at(self) -> Optional[datetime]:
        """Returns the next firing as a UTC datetime, or `None` if it will not fire again."""
        if self.next_fire_at_ms is None:
            return None
        return datetime.fromtimestamp(self.next_fire_at_ms / 1000, tz=timezone.utc)

    @property
    def interval(self) -> Optional[timedelta]:
        """Returns the repeat interval, or `None` for a one-off schedule."""
        if self.interval_ms is None:
            return None
        return timedelta(milliseconds=self.interval_ms)

    @classmethod
    def from_wire(cls, data: dict[str, Any]) -> "Schedule":
        """Builds a schedule from the daemon's wire representation.

        Args:
            data: A schedule object as returned by `schedule.create` or `schedule.list`.

        Returns:
            The parsed schedule.
        """
        return cls(
            id=str(data["schedule_id"]),
            instance_id=str(data.get("instance_id", "")),
            kind=str(data.get("kind", "once")),
            next_fire_at_ms=data.get("next_fire_at_ms"),
            interval_ms=data.get("interval_ms"),
            message=data.get("message"),
            created_by=str(data.get("created_by", "host")),
            fire_count=int(data.get("fire_count", 0)),
            port_id=str(data.get("port_id", "")),
        )
