"""A host that connects to a daemon you run yourself, with your own models.

Any number of host processes can share one `borrild` over its Unix socket.
The daemon's `--models` file adds providers and models to the built-in
catalog; `borril.models.example.json` adds a vLLM server on localhost, and
`VLLM_URL` in the daemon's environment points it elsewhere. The daemon owns
the database, so conversations outlive every host that connects.

    mkdir -p ~/.cache/borril
    target/debug/borrild --socket ~/.cache/borril/borril.sock --db borril.db \\
        --models sdk/python/examples/borril.models.example.json

Then, in another terminal:

    uv run --project sdk/python sdk/python/examples/05_shared_daemon.py
"""

from __future__ import annotations

import os
from pathlib import Path

from borril import Agent

agent = Agent(
    name="local-coder",
    model="local_vllm/qwen3-coder-32b",
    instructions="You are a terse coding assistant. Answer with code first.",
    socket=os.environ.get("BORRIL_SOCKET", Path.home() / ".cache/borril/borril.sock"),
)


if __name__ == "__main__":
    agent.repl(session="me")
