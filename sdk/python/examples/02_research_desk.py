from __future__ import annotations

import asyncio
from typing import Literal, Optional

from borril import Agent, TextDelta, ToolCall, TurnCompleted, tool

FAKE_ADVISORIES = {
    "urllib3": [{"id": "CVE-2026-0001", "severity": "medium", "fixed_in": "2.4.1"}],
    "cryptography": [{"id": "CVE-2026-0142", "severity": "high", "fixed_in": "45.0.2"}],
}


@tool
async def lookup_advisories(
    package: str,
    min_severity: Literal["low", "medium", "high", "critical"] = "medium",
) -> dict:
    """Look up known security advisories for a package.

    Args:
        package: Package name in lowercase.
        min_severity: Minimum severity threshold to return.
    """
    rank = {"low": 1, "medium": 2, "high": 3, "critical": 4}
    hits = [
        a
        for a in FAKE_ADVISORIES.get(package.lower(), [])
        if rank[a["severity"]] >= rank[min_severity]
    ]
    return {"package": package, "advisories": hits}


@tool
async def file_ticket(title: str, owner: Optional[str] = None) -> dict:
    """Open an engineering triage ticket.

    Args:
        title: Concise summary of the issue.
        owner: Optional team handle (e.g. "sec-eng").
    """
    if not title.strip():
        raise ValueError("Ticket title must not be empty")
    return {"ticket_id": "SEC-4042", "title": title, "owner": owner or "unassigned"}


async def main() -> None:
    async with Agent(
        model="openai/gpt-5-mini",
        instructions="Audit requested packages with lookup_advisories and file a ticket if high severity.",
        tools=[lookup_advisories, file_ticket],
    ) as agent:
        alice = agent.session("audit-alice")
        bob = agent.session("audit-bob")

        alice_reply, bob_reply = await asyncio.gather(
            alice.run(
                "Check cryptography for high-severity advisories and file a ticket if needed."
            ),
            bob.run("Check urllib3 for medium-severity advisories."),
        )
        print("Alice:", alice_reply.text)
        print("Bob:", bob_reply.text)

        chars = 0
        async with alice.stream("Write a very long postmortem template.") as stream:
            async for ev in stream:
                match ev:
                    case ToolCall(name=n):
                        print(f"[tool] {n}")
                    case TextDelta(text=t):
                        chars += len(t)
                        if chars > 80:
                            break
                    case TurnCompleted(text=txt):
                        print(txt)


if __name__ == "__main__":
    asyncio.run(main())
