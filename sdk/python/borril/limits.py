from __future__ import annotations

from enum import Enum
from typing import Any, Optional, Union


class Unlimited:
    """The type of `UNLIMITED`, which lifts a limit instead of leaving it to the profile."""

    _instance: Optional["Unlimited"] = None

    def __new__(cls) -> "Unlimited":
        if cls._instance is None:
            cls._instance = super().__new__(cls)
        return cls._instance

    def __repr__(self) -> str:
        return "UNLIMITED"


UNLIMITED = Unlimited()
"""Lifts a limit explicitly. `None` leaves it to the daemon's profile instead."""

Limit = Union[int, Unlimited, None]
MoneyLimit = Union[float, int, Unlimited, None]


class Profile(str, Enum):
    """The daemon profile whose defaults and startup checks apply.

    `DEVELOPMENT` is lenient. `PRODUCTION` sets tighter limits, needs a
    durable database and refuses to start with a misconfigured model.
    """

    DEVELOPMENT = "development"
    PRODUCTION = "production"


def limit_to_wire(name: str, value: Any, *, minimum: int = 0) -> Any:
    if value is None:
        return None
    if isinstance(value, Unlimited):
        return "unlimited"
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"{name} must be an int, UNLIMITED or None")
    if value < minimum:
        raise ValueError(f"{name} must be at least {minimum}")
    return value


def fraction_to_wire(name: str, value: Any) -> Any:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a fraction from 0 to 1 or None")
    if not 0 <= value <= 1:
        raise ValueError(f"{name} must be a fraction from 0 to 1")
    return round(value * 1_000)


def allowance_to_wire(name: str, value: Any) -> Any:
    if isinstance(value, Unlimited):
        raise TypeError(f"{name} must be a number of dollars or None, not UNLIMITED")
    return usd_to_wire(name, value)


def steps_to_wire(name: str, value: Any) -> Any:
    if isinstance(value, Unlimited):
        raise TypeError(f"{name} must be an int or None, not UNLIMITED")
    return limit_to_wire(name, value)


def switch_to_wire(name: str, value: Any) -> Any:
    if value is None or isinstance(value, bool):
        return value
    raise TypeError(f"{name} must be True, False or None")


def wrap_up_to_wire(
    warning_at: Any, allowance_usd: Any, steps: Any, notice_amounts: Any
) -> dict[str, Any]:
    return {
        "wrap_up_warning_permille": fraction_to_wire("wrap_up_warning_at", warning_at),
        "wrap_up_allowance_microdollars": allowance_to_wire(
            "wrap_up_allowance_usd", allowance_usd
        ),
        "wrap_up_steps": steps_to_wire("wrap_up_steps", steps),
        "wrap_up_notice_amounts": switch_to_wire(
            "wrap_up_notice_amounts", notice_amounts
        ),
    }


def usd_to_wire(name: str, value: Any) -> Any:
    if value is None:
        return None
    if isinstance(value, Unlimited):
        return "unlimited"
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a number of dollars, UNLIMITED or None")
    if value < 0 or value != value or value == float("inf"):
        raise ValueError(f"{name} must be a non-negative number of dollars")
    return round(value * 1_000_000)
