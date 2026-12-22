from __future__ import annotations

import unittest

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_schedules import text_sse
from test_subagents import tool_use_sse

from borril import Agent, PermissionMode, ProviderSpec


class TestErasure(unittest.IsolatedAsyncioTestCase):
    async def test_sessions_export_and_delete_their_data_and_subagents(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_use_sse(
                    "toolu_spawn",
                    "spawn_subagent",
                    {"template_id": "researcher", "brief": "Find the release date."},
                ),
                text_sse("It ships in May."),
                text_sse("The researcher says May."),
                text_sse("Noted."),
                text_sse("Hello again."),
            ]
        )
        await mock_llm.start()
        provider = ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=mock_llm.base_url,
            api_key="sk-mock",
        )
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-5-5",
                name="lead",
                provider=provider,
                borrild_bin=BORRILD_BIN,
                subagents=["researcher"],
                permission_mode=PermissionMode.ALLOW_ALL,
            ) as lead:
                async with Agent(
                    model="anthropic_mock/claude-sonnet-5-5",
                    name="researcher",
                    client=lead.client,
                ) as researcher:
                    alice = lead.session("alice")
                    await alice.run("When does it ship?")
                    await researcher.session("alice").run("Remember this.")
                    await lead.client.vault_insert(
                        entry_id="v_alice",
                        instance_id=alice.instance_id,
                        content="alice prefers marmalade",
                        source_turn_id="t1",
                    )

                    await alice.notebook_put("plan.md", "ship in May")

                    export = await alice.export()
                    assert export is not None
                    [doc] = export["notebook"]
                    self.assertEqual(doc["path"], "plan.md")
                    self.assertEqual(doc["content"], "ship in May")
                    self.assertEqual(export["instance_id"], alice.instance_id)
                    self.assertTrue(export["history"])
                    self.assertEqual(len(export["vault"]), 1)
                    self.assertEqual(len(export["subagents"]), 1)
                    child = export["subagents"][0]
                    self.assertEqual(child["record"]["task"], "Find the release date.")
                    self.assertTrue(child["export"]["history"])

                    deleted = await alice.delete()
                    self.assertTrue(deleted["existed"])
                    self.assertEqual(deleted["vault_entries"], 1)
                    self.assertEqual(deleted["notebook_documents"], 1)
                    self.assertEqual(len(deleted["subagents"]), 1)
                    self.assertIsNone(await alice.export())
                    self.assertEqual(await alice.subagents(), [])
                    self.assertEqual(
                        await lead.client.vault_recall(alice.instance_id, "marmalade"),
                        [],
                    )
                    self.assertFalse((await alice.delete())["existed"])

                    reports = await lead.delete_user("alice")
                    self.assertEqual(
                        [r["instance_id"] for r in reports], ["researcher:alice"]
                    )
                    self.assertIsNone(await researcher.session("alice").export())

                    reply = await alice.run("Hello?")
                    self.assertEqual(reply.text, "Hello again.")
                    fresh = await alice.export()
                    assert fresh is not None
                    self.assertNotIn("When does it ship?", str(fresh["history"]))
        finally:
            await mock_llm.stop()

    async def test_deleting_an_agent_removes_every_users_sessions_and_keeps_others(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [
                text_sse("Hi Alice."),
                text_sse("Hi Bob."),
                text_sse("Hi from notes."),
                text_sse("Hello again."),
            ]
        )
        await mock_llm.start()
        provider = ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=mock_llm.base_url,
            api_key="sk-mock",
        )
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-5-5",
                name="support",
                provider=provider,
                borrild_bin=BORRILD_BIN,
            ) as support:
                async with Agent(
                    model="anthropic_mock/claude-sonnet-5-5",
                    name="notes",
                    client=support.client,
                ) as notes:
                    alice = support.session("alice")
                    bob = support.session("bob")
                    await alice.run("Hello")
                    await bob.run("Hello")
                    await notes.session("alice").run("Hello")

                    result = await support.delete()
                    self.assertEqual(
                        [r["instance_id"] for r in result["deleted"]],
                        ["support:alice", "support:bob"],
                    )
                    self.assertIsNone(await alice.export())
                    self.assertIsNone(await bob.export())
                    self.assertIsNotNone(await notes.session("alice").export())
                    self.assertEqual((await support.delete())["deleted"], [])

                    reply = await alice.run("Hello?")
                    self.assertEqual(reply.text, "Hello again.")
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
