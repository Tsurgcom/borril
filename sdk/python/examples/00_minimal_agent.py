"""The smallest agent: one typed tool and a two-turn conversation.

`@tool` turns a function into a tool; its docstring is the description the
model reads. `agent.ask(..., stream=True)` runs a turn and streams its
reasoning, tool calls and answer to the terminal. Both questions go to the
same session, so the second is answered with the first in context.

    uv run --project sdk/python sdk/python/examples/00_minimal_agent.py

Without credentials for the model's provider it runs offline: a scripted
model, registered with `ProviderSpec.scripted`, plays the model's part, and
everything else is real. Set `BORRIL_MODEL` to choose a provider/model and its
API key to talk to it, and pass --repl to chat with the agent yourself.
"""

from __future__ import annotations

import os
import sys

from borril import Agent, ProviderSpec, ReasoningEffort, tool


@tool
async def get_weather(city: str) -> dict:
    """Get the weekend weather forecast for a city."""
    forecasts = {
        "paris": {"temperature_c": 18, "condition": "partly cloudy", "rain": "40%"},
        "tokyo": {"temperature_c": 22, "condition": "sunny", "rain": "10%"},
    }
    default = {"temperature_c": 20, "condition": "mild", "rain": "20%"}
    return {"city": city, **forecasts.get(city.lower(), default)}


MODEL = os.environ.get("BORRIL_MODEL", "anthropic/claude-sonnet-5-5")
PROVIDER = MODEL.split("/", 1)[0]
PROVIDER_KEY = {"anthropic": "ANTHROPIC_API_KEY", "openai": "OPENAI_API_KEY"}.get(
    PROVIDER, ""
)

OFFLINE_MODEL = ProviderSpec.scripted(
    PROVIDER,
    [
        [("get_weather", {"city": "Paris"}), ("get_weather", {"city": "Tokyo"})],
        "Tokyo: sunny, 22 °C and only a 10% chance of rain. Paris is cloudier.",
        "Light layers and sunglasses; Tokyo will be warm and bright.",
    ],
)

agent = Agent(
    model=MODEL,
    provider=None if PROVIDER_KEY and os.environ.get(PROVIDER_KEY) else OFFLINE_MODEL,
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
