from __future__ import annotations

from dataclasses import dataclass
from datetime import timedelta
from typing import Any, Optional, Union

Duration = Union[timedelta, float, int]


def _duration_ms(value: Duration, name: str) -> int:
    if isinstance(value, timedelta):
        ms = round(value.total_seconds() * 1000)
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        ms = round(float(value) * 1000)
    else:
        raise TypeError(f"{name} must be a timedelta or a number of seconds")
    if ms <= 0:
        raise ValueError(f"{name} must be positive")
    return ms


@dataclass(frozen=True)
class Proactive:
    """A standing instruction the agent checks on an interval or on demand.

    The daemon checks proactive wakes only inside the active hours, in the
    session's time zone, and at most `max_per_day` times a day. With no
    `every`, nothing is checked on a timer: the host calls
    `Session.check_proactive`, usually with the event that prompted it.

    Attributes:
        instructions: What the agent checks for on each wake.
        every: How often to check, as a timedelta or seconds. At least one
            hour. `None` checks only when the host asks.
        active_hours: Local start and end time as `("HH:MM", "HH:MM")`, such
            as `("08:00", "21:00")`. An end before the start wraps past
            midnight. `None` allows any time.
        max_per_day: Most wakes that may start a turn per local day.

    Examples:
        ```python
        Proactive(
            every=timedelta(hours=2),
            instructions="Remind the user of overdue tasks.",
            active_hours=("08:00", "21:00"),
        )
        Proactive(instructions="Tell the user when a flight they booked is delayed.")
        ```
    """

    instructions: str
    every: Optional[Duration] = None
    active_hours: Optional[tuple[str, str]] = None
    max_per_day: int = 4

    def to_wire(self) -> dict[str, Any]:
        """Returns the `proactive` object of the template's `time` field.

        Returns:
            The settings in the daemon's wire format.

        Raises:
            TypeError: `instructions` is not a string, `every` is not a
                timedelta or number, or `active_hours` is not a pair of
                strings.
            ValueError: `every` is not positive.
        """
        if not isinstance(self.instructions, str):
            raise TypeError("instructions must be a string")
        wire: dict[str, Any] = {
            "instructions": self.instructions,
            "max_per_day": self.max_per_day,
        }
        if self.every is not None:
            wire["every_ms"] = _duration_ms(self.every, "every")
        if self.active_hours is not None:
            if len(self.active_hours) != 2 or not all(
                isinstance(t, str) for t in self.active_hours
            ):
                raise TypeError('active_hours must be a pair like ("08:00", "21:00")')
            start, end = self.active_hours
            wire["active_hours"] = {"start": start, "end": end}
        return wire


@dataclass(frozen=True)
class TimeSettings:
    """How an agent keeps time.

    Each message that starts a turn is stamped once, when it is committed,
    with its local date, weekday, time, UTC offset and time zone, plus the
    time since the previous message, such as
    `[2026-12-14 Mon 09:05 +01:00 Europe/Berlin · 3h 12m since last message]`.

    Attributes:
        scheduling: Give the model the `schedule_wakeup`, `list_schedules` and
            `cancel_schedule` tools so it can follow up later on its own. Use a
            database file so schedules survive a restart. Scheduling and
            cancelling a wake-up are mutating calls, so they are judged in
            `auto` and ask a person in `ask`.
        timestamps: Stamp messages that start a turn. On by default.
        timezone: IANA time zone for new sessions, such as `Europe/Berlin`.
            `None` means UTC. `Session.set_timezone` overrides it per session.
        turn_budget: Wall-clock time a turn may take, as a timedelta or
            seconds. Each tool result then notes the time used and left, and a
            turn that runs out answers with what it has.
        proactive: Proactive wakes, or `None` for none.

    Examples:
        ```python
        Agent(
            model="anthropic/claude-sonnet-5-5",
            time=TimeSettings(
                scheduling=True,
                timezone="Europe/Berlin",
                turn_budget=timedelta(minutes=10),
            ),
        )
        ```
    """

    scheduling: bool = False
    timestamps: bool = True
    timezone: Optional[str] = None
    turn_budget: Optional[Duration] = None
    proactive: Optional[Proactive] = None

    def to_wire(self) -> dict[str, Any]:
        """Returns the template's `time` field.

        Returns:
            The settings in the daemon's wire format.

        Raises:
            TypeError: A duration has the wrong type.
            ValueError: A duration is not positive.
        """
        wire: dict[str, Any] = {
            "scheduling": self.scheduling,
            "timestamps": self.timestamps,
        }
        if self.timezone is not None:
            wire["timezone"] = self.timezone
        if self.turn_budget is not None:
            wire["turn_budget_ms"] = _duration_ms(self.turn_budget, "turn_budget")
        if self.proactive is not None:
            wire["proactive"] = self.proactive.to_wire()
        return wire
