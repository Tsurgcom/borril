from __future__ import annotations

import os
import unittest
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply

from borril import Agent, BorrilRpcError, ProviderSpec, ReasoningEffort


class TestProviderSpec(unittest.TestCase):
    def test_repr_hides_credentials(self) -> None:
        spec = ProviderSpec(
            id="p",
            kind="openai_compat",
            api_key="sk-secret",
            extra_headers=[("Authorization", "Bearer sk-secret")],
        )
        self.assertNotIn("sk-secret", repr(spec))


class TestMissingKeyAgainstTheDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_a_builtin_provider_without_its_key_names_the_variable(self) -> None:
        env = {k: v for k, v in os.environ.items() if k != "OPENAI_API_KEY"}
        with mock.patch.dict(os.environ, env, clear=True):
            with self.assertRaises(BorrilRpcError) as refused:
                async with Agent(
                    model="openai/gpt-5", name="keyless", borrild_bin=BORRILD_BIN
                ) as agent:
                    await agent.run("Hello.")
        self.assertEqual(refused.exception.code, -32002)
        self.assertEqual(
            refused.exception.message,
            "provider 'openai' is not set up: set OPENAI_API_KEY",
        )


class TestModelSwitchingAgainstTheDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_a_session_switches_model_and_effort_and_goes_back(self) -> None:
        mock_llm = MockSseServer(
            [text_reply("From sonnet."), text_reply("From opus."), text_reply("Back.")]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                switchable_models=["anthropic_mock/claude-opus-4-5"],
                provider=ProviderSpec(
                    id="anthropic_mock",
                    kind="anthropic",
                    base_url=mock_llm.base_url,
                    api_key="sk-mock",
                ),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("user-1")
                status = await session.model_status()
                self.assertEqual(status["current"]["model"], "claude-sonnet-4-5")
                self.assertFalse(status["overridden"])
                self.assertEqual(
                    [m["model"] for m in status["allowed"]],
                    ["claude-sonnet-4-5", "claude-opus-4-5"],
                )

                await session.run("Hello.")
                with self.assertRaises(BorrilRpcError) as refused:
                    await session.switch_model("anthropic_mock/claude-haiku-4-5")
                self.assertIn("does not allow", refused.exception.message)

                switch = await session.switch_model("claude-opus-4-5")
                self.assertEqual(switch["previous"]["model"], "claude-sonnet-4-5")
                self.assertEqual(switch["current"]["model"], "claude-opus-4-5")
                self.assertTrue(switch["overridden"])
                self.assertGreater(switch["cold_prefix_tokens"], 0)
                self.assertIn("context_window", switch["context"])

                effort = await session.set_reasoning_effort(ReasoningEffort.HIGH)
                self.assertEqual(effort["current"]["reasoning_effort"], "high")
                self.assertEqual(effort["cold_prefix_tokens"], 0)

                reply = await session.run("Again.")
                self.assertEqual(reply.text, "From opus.")
                self.assertEqual(mock_llm.seen_bodies[-1]["model"], "claude-opus-4-5")
                inspected = (await session.inspect()).instance
                assert inspected is not None
                self.assertEqual(inspected.raw["model"]["model"], "claude-opus-4-5")
                self.assertEqual(
                    inspected.raw["model_override"]["reasoning_effort"], "high"
                )

                back = await session.reset_model()
                self.assertFalse(back["overridden"])
                reply = await session.run("And now?")
                self.assertEqual(reply.text, "Back.")
                self.assertEqual(mock_llm.seen_bodies[-1]["model"], "claude-sonnet-4-5")
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
