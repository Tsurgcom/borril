from __future__ import annotations

import unittest
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer

from borril import Agent, BorrilClient, ProviderSpec, ToolResult, tool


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


class TestHookResults(unittest.IsolatedAsyncioTestCase):
    async def test_a_before_tool_handler_that_returns_nothing_denies(self) -> None:
        @tool
        def refund() -> str:
            """Refund an order."""
            return "refunded"

        for policy, outcome in ((None, "malformed decision"), ("allow", "refunded")):
            with self.subTest(on_error=policy):
                agent = Agent(
                    model="scripted/m",
                    provider=ProviderSpec.scripted(
                        "scripted", [[("refund", {})], "Done."]
                    ),
                    tools=[refund],
                    borrild_bin=BORRILD_BIN,
                )
                agent.client.hook("before_tool", on_error=policy)(lambda call: None)
                async with agent:
                    results = [
                        str(event.content)
                        async for event in agent.stream("refund it")
                        if isinstance(event, ToolResult)
                    ]
                self.assertEqual(len(results), 1)
                self.assertIn(outcome, results[0])

    async def request_with(self, overrides: Any) -> tuple[dict[str, Any], str]:
        server = MockSseServer([(400, "Bad Request", '{"error": {"message": "no"}}')])
        await server.start()
        self.addAsyncCleanup(server.stop)
        agent = Agent(
            model="local/m",
            provider=ProviderSpec(
                id="local", kind="anthropic", base_url=server.base_url, api_key="sk-x"
            ),
            borrild_bin=BORRILD_BIN,
        )
        agent.client.hook("before_provider_request")(lambda request: overrides)
        async with agent:
            async for _ in agent.stream("hi"):
                pass
        return server.seen_bodies[0], server.seen_headers[0]

    async def test_extra_headers_may_be_a_dictionary_or_pairs(self) -> None:
        for headers in ({"X-Team": "a"}, [("X-Team", "a")]):
            with self.subTest(headers=headers):
                body, sent = await self.request_with(
                    {"extra_headers": headers, "extra_body": {"marker": 1}}
                )
                self.assertEqual(body["marker"], 1)
                self.assertIn("x-team: a\r\n", sent.lower())

    async def test_overrides_the_daemon_cannot_read_are_logged(self) -> None:
        with self.assertLogs("borril.daemon", "WARNING") as logs:
            body, _ = await self.request_with(
                {"extra_headers": "X-Team: a", "extra_body": {"marker": 1}}
            )
        self.assertNotIn("marker", body)
        logged = "\n".join(logs.output)
        self.assertIn(
            "ignoring the malformed result of the before_provider_request hook", logged
        )
        self.assertNotIn("X-Team", logged)


if __name__ == "__main__":
    unittest.main()
