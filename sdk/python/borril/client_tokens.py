from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Literal, Mapping, Optional, Sequence

from .schedules import Interval, _interval_ms

ClientPermission = Literal["read", "send", "approve"]
ClientDetail = Literal["tools", "reasoning"]


def _names(value: Sequence[str], name: str) -> list[str]:
    if isinstance(value, str):
        raise TypeError(f"{name} must be a list of names, not a string")
    return list(value)


def client_token_params(
    allow: Optional[Sequence[ClientPermission]],
    show: Optional[Sequence[ClientDetail]],
    ttl: Optional[Interval],
    principal: Optional[str],
    host_truth: Optional[Mapping[str, Any]],
) -> dict[str, Any]:
    """Builds the wire fields that say what a new client token allows.

    Args:
        allow: What the client may do, or `None` for the default.
        show: What else the client may see, or `None` for nothing.
        ttl: How long the token works, as a timedelta or seconds, or `None`.
        principal: Who holds the token, or `None`.
        host_truth: Facts to send with each of the client's messages, or `None`.

    Returns:
        The given fields under their wire names.

    Raises:
        ValueError: `ttl` is negative.
        TypeError: `allow` or `show` is a string, or `ttl` is not a timedelta or
            number of seconds.
    """
    params: dict[str, Any] = {}
    if allow is not None:
        params["allow"] = _names(allow, "allow")
    if show is not None:
        params["show"] = _names(show, "show")
    if ttl is not None:
        params["ttl_ms"] = _interval_ms(ttl, "ttl")
    if principal is not None:
        params["principal"] = principal
    if host_truth is not None:
        params["host_truth"] = dict(host_truth)
    return params


@dataclass(frozen=True)
class ClientToken:
    """A new token that lets one user's client reach one session, and nothing else.

    The daemon keeps only a hash of it, so this object is the one place that has the
    token itself. Its `repr` leaves the token out.

    Attributes:
        token: The token to hand to the client. Treat it like a password.
        token_id: Names the token in `Session.client_tokens` and revokes it with
            `Session.revoke_client_tokens`. Not a secret.
        expires_at_ms: When the token stops working, in milliseconds since the Unix
            epoch.
    """

    token: str = field(repr=False)
    token_id: str
    expires_at_ms: int

    @classmethod
    def from_wire(cls, raw: Mapping[str, Any]) -> "ClientToken":
        """Builds a `ClientToken` from the daemon's wire dictionary."""
        return cls(
            token=str(raw["token"]),
            token_id=str(raw["token_id"]),
            expires_at_ms=int(raw["expires_at_ms"]),
        )

    def to_json(self) -> dict[str, Any]:
        """Returns what the client needs, for the reply of a web route.

        Returns:
            A dictionary with `token` and `expires_at_ms`.
        """
        return {"token": self.token, "expires_at_ms": self.expires_at_ms}


@dataclass(frozen=True)
class ClientTokenInfo:
    """A client token that still works, without the token itself.

    Attributes:
        token_id: ID of the token.
        principal: Who holds the token.
        allow: What the client may do: `"read"`, `"send"`, `"approve"`.
        show: What else the client may see: `"tools"`, `"reasoning"`.
        created_at_ms: When it was issued, in milliseconds since the Unix epoch.
        expires_at_ms: When it stops working, in milliseconds since the Unix epoch.
    """

    token_id: str
    principal: str
    allow: tuple[str, ...]
    show: tuple[str, ...]
    created_at_ms: int
    expires_at_ms: int

    @classmethod
    def from_wire(cls, raw: Mapping[str, Any]) -> "ClientTokenInfo":
        """Builds a `ClientTokenInfo` from the daemon's wire dictionary."""
        return cls(
            token_id=str(raw["token_id"]),
            principal=str(raw["principal"]),
            allow=tuple(raw["allow"]),
            show=tuple(raw["show"]),
            created_at_ms=int(raw["created_at_ms"]),
            expires_at_ms=int(raw["expires_at_ms"]),
        )
