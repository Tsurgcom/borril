from __future__ import annotations

import asyncio
import sys

from borril import Agent, BorrilClient


async def main() -> None:
    if len(sys.argv) < 2:
        print("Usage: python3 03_custom_models_and_uds.py <socket_path>")
        return
    socket_path = sys.argv[1]

    async with BorrilClient.connect_uds(socket_path, role="observer") as obs:
        stats = await obs.daemon_stats()
        print("Connected to borrild:", stats)

    async with Agent(
        model="local_vllm/qwen3-coder-32b",
        instructions="You are a fast local coding assistant.",
        socket_path=socket_path,
    ) as agent:
        reply = await agent.session("dev-1").run(
            "Explain Rust's Send vs Sync in two sentences."
        )
        print("Local vLLM reply:", reply.text)
        print("Cost:", reply.cost)


if __name__ == "__main__":
    asyncio.run(main())
