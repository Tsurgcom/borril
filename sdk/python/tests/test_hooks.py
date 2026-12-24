from __future__ import annotations

import unittest
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN

from borril import Agent, BorrilClient, ProviderSpec, tool


class TestHooksGuardEveryAgent(unittest.IsolatedAsyncioTestCase):
    async def test_hooks_are_registered_before_any_agent(self) -> None:
        client = BorrilClient(role="host")
        client._simple_templates["support"] = {"id": "support", "model": "a/b"}
        client.hook("before_tool")(lambda call: {"action": "allow"})
        sent: list[str] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            sent.append(method)
            return {}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        await client._handshake_and_sync()
        self.assertEqual(
            sent, ["host.hello", "registry.register_hooks", "template.upsert"]
        )

    async def test_a_hook_added_to_a_connected_client_guards_the_next_agent(
        self,
    ) -> None:
        ran: list[int] = []

        @tool
        def refund(amount: int) -> str:
            """Refund an order.

            Args:
                amount: How much.
            """
            ran.append(amount)
            return "refunded"

        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()
        try:
            client.hook("before_tool")(
                lambda call: {"action": "deny", "reason": "Ask a manager."}
            )
            agent = Agent(
                name="shop",
                model="scripted/m",
                provider=ProviderSpec.scripted(
                    "scripted", [[("refund", {"amount": 900})], "Denied."]
                ),
                tools=[refund],
                client=client,
            )
            await agent.start()
            self.assertEqual((await agent.run("refund it")).text, "Denied.")
        finally:
            await client.close()
        self.assertEqual(ran, [])


if __name__ == "__main__":
    unittest.main()
