from __future__ import annotations

import asyncio
from typing import Literal

from borril import (
    Agent,
    TextDelta,
    ToolCall,
    ToolResult,
    TurnCompleted,
    TurnFailed,
    tool,
)


@tool
async def get_weather(
    city: str, unit: Literal["celsius", "fahrenheit"] = "celsius"
) -> dict:
    """Get current weather conditions for a city.

    Args:
        city: City name to look up.
        unit: Preferred temperature scale.
    """
    table = {
        "paris": (18, "partly cloudy"),
        "berlin": (15, "breezy"),
        "tokyo": (22, "sunny"),
    }
    temp_c, cond = table.get(city.lower(), (20, "mild"))
    temp = temp_c if unit == "celsius" else round(temp_c * 9 / 5 + 32)
    return {"city": city, "temperature": temp, "unit": unit, "condition": cond}


async def main() -> None:
    async with Agent(
        model="anthropic/claude-sonnet-4-6",
        instructions="Be concise and always use get_weather for weather questions.",
        tools=[get_weather],
    ) as agent:
        session = agent.session("user-1")

        async for ev in session.stream("What is the weather in Paris?"):
            match ev:
                case ToolCall(name=name, args=args):
                    print(f"\n[tool] {name}({args})")
                case ToolResult(name=name, is_error=err):
                    print(f"[tool done] {name} error={err}")
                case TextDelta(text=chunk):
                    print(chunk, end="", flush=True)
                case TurnCompleted(usage=u, cost=c):
                    print(f"\n[usage] {u}  [cost] {c}")
                case TurnFailed(code=code, detail=detail):
                    print(f"\n[failed] {code}: {detail}")

        reply = await session.run("And Berlin?")
        print(f"\nBerlin reply: {reply.text}")


if __name__ == "__main__":
    asyncio.run(main())
