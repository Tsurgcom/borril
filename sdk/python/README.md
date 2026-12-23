# borril

The Python SDK for [Borril](https://borril.com), an agent harness you embed in your own application. You define agents, typed tools and models in code; the `borrild` daemon runs each turn durably, so conversations, approvals and schedules survive restarts. The package includes the daemon and the `borril` command, and has no Python dependencies.

Borril is in beta: a new `0.x` release can still change the API.

## Install

It needs Python 3.10 or later. With [uv](https://docs.astral.sh/uv/), in your project:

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

The signature and docstring of a tool are what the model sees. Save the file as `agent.py` and run it with the provider's key in the environment:

```sh
export OPENAI_API_KEY=sk-...
uv run agent.py
```

To chat with the same agent in your terminal, run `uv run borril repl agent.py`.

## Documentation

- [Quickstart](https://borril.com/docs/quickstart)
- [Python reference](https://borril.com/docs/reference/python)
- [Examples](https://github.com/Tsurgcom/borril/tree/master/sdk/python/examples)

## License

MIT
