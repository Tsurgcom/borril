from __future__ import annotations

import asyncio

from borril import (
    Agent,
    ReasoningDelta,
    ReasoningEffort,
    Session,
    ToolCall,
    TurnCompleted,
    tool,
)


@tool
async def get_weather(city: str) -> dict:
    """Get the weekend weather forecast for a city."""
    forecasts = {
        "paris": {
            "city": "Paris",
            "temperature_c": 18,
            "condition": "partly cloudy",
            "chance_of_rain_percent": 40,
        },
        "tokyo": {
            "city": "Tokyo",
            "temperature_c": 22,
            "condition": "sunny",
            "chance_of_rain_percent": 10,
        },
    }
    default_forecast = {
        "city": city,
        "temperature_c": 20,
        "condition": "mild",
        "chance_of_rain_percent": 20,
    }
    return forecasts.get(city.lower(), default_forecast)


async def run_turn(session: Session, prompt: str) -> None:
    """Run one turn, printing the agent's reasoning before its answer."""
    reasoning_chunks: list[str] = []

    async for event in session.stream(prompt):
        match event:
            case ReasoningDelta(text=reasoning_chunk):
                reasoning_chunks.append(reasoning_chunk)
            case ToolCall():
                # The next provider step starts fresh thinking.
                reasoning_chunks.append("\n")
            case TurnCompleted(text=answer):
                reasoning = "".join(reasoning_chunks).strip()
                if reasoning:
                    print(f"[thinking] {reasoning}")
                print(answer)


async def main() -> None:
    async with Agent(
        model="anthropic/claude-sonnet-5-5",
        reasoning_effort=ReasoningEffort.MEDIUM,
        instructions=(
            "Use get_weather to check the weather before answering. "
            "Recommend the city with the better weather for a picnic."
        ),
        tools=[get_weather],
    ) as agent:
        session = agent.session("user-1")

        await run_turn(
            session,
            "I am planning a picnic in Paris or Tokyo this weekend. "
            "Which city has better picnic weather?",
        )
        await run_turn(session, "What should I wear there?")


if __name__ == "__main__":
    asyncio.run(main())
