from __future__ import annotations

import sys

from borril import Agent, ReasoningEffort, tool


@tool
async def get_weather(city: str) -> dict:
    """Get the weekend weather forecast for a city."""
    forecasts = {
        "paris": {"temperature_c": 18, "condition": "partly cloudy", "rain": "40%"},
        "tokyo": {"temperature_c": 22, "condition": "sunny", "rain": "10%"},
    }
    default = {"temperature_c": 20, "condition": "mild", "rain": "20%"}
    return {"city": city, **forecasts.get(city.lower(), default)}


agent = Agent(
    model="anthropic/claude-sonnet-5-5",
    reasoning_effort=ReasoningEffort.MEDIUM,
    instructions=(
        "Use get_weather to check the weather before answering. "
        "Recommend the city with the better weather for a picnic."
    ),
    tools=[get_weather],
)


if __name__ == "__main__":
    if "--repl" in sys.argv:
        agent.repl()
    else:
        agent.ask("Paris or Tokyo for a picnic this weekend?", stream=True)
        agent.ask("What should I wear there?", stream=True)
