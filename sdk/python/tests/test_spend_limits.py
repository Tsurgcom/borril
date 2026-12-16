from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_schedules import text_sse

from borril import (
    UNLIMITED,
    Agent,
    BorrilDailyLimitError,
    BorrilRpcError,
    DailySpend,
    ModelPricing,
    ProviderSpec,
)

CATALOG = """
[catalog.providers.offline]
api = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[catalog.providers.offline.models.free-1]
context_window = 32768
"""


def production_agent(tmp: str) -> Agent:
    config = Path(tmp) / "borril.toml"
    config.write_text(CATALOG)
    return Agent(
        name="priced",
        model="offline/free-1",
        provider=ProviderSpec.scripted("offline", ["Hello."]),
        borrild_bin=BORRILD_BIN,
        profile="production",
        db=str(Path(tmp) / "prod.db"),
        daemon_args=["--config", str(config), "--no-sandbox"],
    )


class TestProductionPricing(unittest.IsolatedAsyncioTestCase):
    async def test_an_unpriced_model_is_refused_until_the_host_prices_it(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            agent = production_agent(tmp)
            with self.assertRaises(BorrilRpcError) as refused:
                async with agent:
                    pass
            self.assertIn("has no price", str(refused.exception))
            self.assertIn("register it in code", str(refused.exception))

        with tempfile.TemporaryDirectory() as tmp:
            agent = production_agent(tmp)
            agent.client.add_pricing(
                "free-1",
                ModelPricing(
                    input_per_mtok_usd=1.0,
                    cached_read_per_mtok_usd=0.1,
                    cache_write_per_mtok_usd=1.25,
                    output_per_mtok_usd=5.0,
                ),
            )
            async with agent:
                reply = await agent.session("alice").run("hi")
                self.assertEqual(reply.text, "Hello.")


def capped_agent(base_url: str) -> Agent:
    return Agent(
        name="capped",
        model="anthropic_mock/claude-sonnet-5-5",
        provider=ProviderSpec(
            id="anthropic_mock",
            kind="anthropic",
            base_url=base_url,
            api_key="sk-mock",
        ),
        borrild_bin=BORRILD_BIN,
        daemon_args=["--daily-spend-per-user-usd", "0"],
    )


class TestDailySpendCap(unittest.IsolatedAsyncioTestCase):
    async def test_a_user_at_the_cap_is_refused_until_the_host_lifts_it(self) -> None:
        mock_llm = MockSseServer([text_sse("Hello.")])
        await mock_llm.start()
        try:
            async with capped_agent(mock_llm.base_url) as agent:
                with self.assertRaises(BorrilDailyLimitError) as refused:
                    await agent.session("alice").run("hi")
                error = refused.exception
                self.assertIsInstance(error, BorrilRpcError)
                self.assertEqual(error.key, "alice")
                self.assertEqual(error.cap_usd, 0)
                self.assertTrue(
                    str(error).startswith("daily limit reached for user 'alice'"),
                    str(error),
                )
                self.assertIn("resets in", str(error))

                spend = await agent.set_daily_spend_cap("alice", UNLIMITED)
                self.assertIsInstance(spend, DailySpend)
                self.assertEqual(spend.cap_usd, UNLIMITED)
                self.assertEqual(spend.cap_source, "host")
                self.assertFalse(spend.limit_reached)
                reply = await agent.session("alice").run("hi")
                self.assertEqual(reply.text, "Hello.")

                paid = await agent.set_daily_spend_cap("alice", 20)
                self.assertEqual(paid.cap_usd, 20)
                cleared = await agent.set_daily_spend_cap("alice", None)
                self.assertEqual(cleared.cap_source, "flag")
                self.assertTrue(cleared.limit_reached)
                self.assertEqual((await agent.daily_spend("bob")).cap_usd, 0)
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
