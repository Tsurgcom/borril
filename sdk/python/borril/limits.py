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

    Attributes:
        DEVELOPMENT: Lenient defaults for local work; the default profile.
        PRODUCTION: Tighter limits, a durable database and model checks at
            startup.
    """

    DEVELOPMENT = "development"
    PRODUCTION = "production"


def limit_to_wire(name: str, value: Any, *, minimum: int = 0) -> Any:
    """Validates an integer limit and converts it to its wire form.

    Args:
        name: Parameter name used in error messages.
        value: An integer, `UNLIMITED`, or `None`.
        minimum: Smallest accepted integer value.

    Returns:
        The integer, `"unlimited"`, or `None`.

    Raises:
        TypeError: The value is not an int, `UNLIMITED`, or `None`.
        ValueError: The integer is below `minimum`.
    """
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
    """Converts a fraction from 0 to 1 to wire permille, or `None`.

    Args:
        name: Parameter name used in error messages.
        value: A fraction between 0 and 1 inclusive, or `None`.

    Returns:
        The value in thousandths as an integer, or `None`.

    Raises:
        TypeError: The value is not a number or `None`.
        ValueError: The value is outside 0 through 1.
    """
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a fraction from 0 to 1 or None")
    if not 0 <= value <= 1:
        raise ValueError(f"{name} must be a fraction from 0 to 1")
    return round(value * 1_000)


def allowance_to_wire(name: str, value: Any) -> Any:
    """Converts a dollar allowance to microdollars, rejecting `UNLIMITED`.

    Args:
        name: Parameter name used in error messages.
        value: A non-negative number of dollars, or `None`.

    Returns:
        The amount in microdollars as an integer, or `None`.

    Raises:
        TypeError: The value is `UNLIMITED` or not a number or `None`.
        ValueError: The value is negative or not finite.
    """
    if isinstance(value, Unlimited):
        raise TypeError(f"{name} must be a number of dollars or None, not UNLIMITED")
    return usd_to_wire(name, value)


def steps_to_wire(name: str, value: Any) -> Any:
    """Converts a step limit to the wire, rejecting `UNLIMITED`.

    Args:
        name: Parameter name used in error messages.
        value: A non-negative integer, or `None`.

    Returns:
        The integer, or `None`.

    Raises:
        TypeError: The value is `UNLIMITED` or not an int or `None`.
        ValueError: The integer is negative.
    """
    if isinstance(value, Unlimited):
        raise TypeError(f"{name} must be an int or None, not UNLIMITED")
    return limit_to_wire(name, value)


def switch_to_wire(name: str, value: Any) -> Any:
    """Validates an optional boolean switch for the wire.

    Args:
        name: Parameter name used in error messages.
        value: `True`, `False`, or `None`.

    Returns:
        The value unchanged.

    Raises:
        TypeError: The value is not a bool or `None`.
    """
    if value is None or isinstance(value, bool):
        return value
    raise TypeError(f"{name} must be True, False or None")


def wrap_up_to_wire(
    warning_at: Any, allowance_usd: Any, steps: Any, notice_amounts: Any
) -> dict[str, Any]:
    """Builds the wire fields for the wrap-up settings.

    Args:
        warning_at: Fraction of the budget at which to warn, from 0 to 1.
        allowance_usd: Dollar allowance for continuing after the budget, or `None`.
        steps: Number of wrap-up steps, or `None`.
        notice_amounts: Whether to append amounts to notices, or `None`.

    Returns:
        Wire field names mapped to their validated values.
    """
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
    """Converts a dollar amount to wire microdollars, or `UNLIMITED` to `"unlimited"`.

    Args:
        name: Parameter name used in error messages.
        value: A non-negative number of dollars, `UNLIMITED`, or `None`.

    Returns:
        The amount in microdollars as an integer, `"unlimited"`, or `None`.

    Raises:
        TypeError: The value is not a number, `UNLIMITED`, or `None`.
        ValueError: The value is negative or not finite.
    """
    if value is None:
        return None
    if isinstance(value, Unlimited):
        return "unlimited"
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a number of dollars, UNLIMITED or None")
    if value < 0 or value != value or value == float("inf"):
        raise ValueError(f"{name} must be a non-negative number of dollars")
    return round(value * 1_000_000)
