# borril

Python SDK for [Borril](https://borril.com), an open-source runtime for durable AI agents. Define agents, models, and typed tools in Python while the bundled `borrild` daemon handles the conversation loop and persists state across restarts. Zero Python dependencies, with the daemon and `borril` CLI included.

*Borril is in beta, so APIs may still change before 1.0.*

## Install

Requires Python 3.10+. Add it to your project with [uv](https://docs.astral.sh/uv/):

```sh
uv add borril
```

## Quickstart

```python
from borril import Agent, tool


@tool
def get_weather(city: str) -> dict:
    """Gets the current weather for a city."""
    return {"city": city, "condition": "sunny", "degrees": 21}


agent = Agent(
    model="openai/gpt-6.3-astra",
    instructions="Check the weather before you answer.",
    tools=[get_weather],
)

print(agent.ask("Do I need a coat in Paris?"))
```

The model sees each tool's function signature and docstring. Save this as `agent.py` and run it with your provider's API key:

```sh
export OPENAI_API_KEY=sk-...
uv run agent.py
```

To chat with the agent in your terminal, run `uv run borril repl agent.py`.

## Documentation

- [Quickstart](https://borril.com/docs/quickstart)
- [Python reference](https://borril.com/docs/reference/python)
- [Examples](https://github.com/Tsurgcom/borril/tree/master/sdk/python/examples)

## License

MIT
