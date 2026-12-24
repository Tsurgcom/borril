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
    BudgetPolicy,
    DailySpend,
    LongPromptPricing,
    ModelPricing,
    ProviderSpec,
    Usage,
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


class TestPriceWireFormat(unittest.TestCase):
    def test_optional_prices_are_sent_only_when_set(self) -> None:
        wire = {
            "input_per_mtok_usd": 1.5,
            "cached_read_per_mtok_usd": 0.1,
            "cache_write_per_mtok_usd": 1.25,
            "output_per_mtok_usd": 5.0,
        }
        self.assertEqual(ModelPricing(1.5, 0.1, 1.25, 5.0).to_wire(), wire)
        priced = ModelPricing(
            1.5,
            0.1,
            1.25,
            5.0,
            cache_write_1h_per_mtok_usd=3.0,
            long_prompt=LongPromptPricing(
                100_000, 3.0, 10.0, cached_read_per_mtok_usd=0.0
            ),
        )
        self.assertEqual(
            priced.to_wire(),
            {
                **wire,
                "cache_write_1h_per_mtok_usd": 3.0,
                "long_prompt": {
                    "above_input_tokens": 100_000,
                    "input_per_mtok_usd": 3.0,
                    "output_per_mtok_usd": 10.0,
                    "cached_read_per_mtok_usd": 0.0,
                },
            },
        )

    def test_usage_reads_the_tokens_cached_for_an_hour(self) -> None:
        raw = {"cache_write_tokens": 9, "cache_write_1h_tokens": 4}
        usage = Usage.from_wire(raw)
        self.assertEqual(
            (usage.cache_write_tokens, usage.cache_write_1h_tokens), (9, 4)
        )
        self.assertEqual(Usage.from_wire({}).cache_write_1h_tokens, 0)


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


class TestWrapUp(unittest.IsolatedAsyncioTestCase):
    async def test_a_turn_that_cannot_afford_a_call_ends_with_a_typed_closing(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / "borril.toml"
            config.write_text(CATALOG)
            agent = Agent(
                name="tight",
                model="offline/free-1",
                provider=ProviderSpec.scripted("offline", ["Never sent."]),
                borrild_bin=BORRILD_BIN,
                max_turn_spend_usd=0.01,
                wrap_up_allowance_usd=0,
                wrap_up_warning_at=0.5,
                daemon_args=["--config", str(config), "--no-sandbox"],
            )
            agent.client.add_pricing(
                "free-1",
                ModelPricing(
                    input_per_mtok_usd=1.0,
                    cached_read_per_mtok_usd=0.1,
                    cache_write_per_mtok_usd=1.0,
                    output_per_mtok_usd=100.0,
                ),
            )
            async with agent:
                reply = await agent.session("alice").run("hi")
            self.assertTrue(reply.budget_exhausted)
            self.assertIn("spending limit", reply.text)

    def test_wrap_up_settings_are_checked_before_they_are_sent(self) -> None:
        wire = BudgetPolicy(
            wrap_up_warning_at=0.75, wrap_up_allowance_usd=0.5, wrap_up_steps=2
        ).to_wire()
        self.assertEqual(wire["wrap_up_warning_permille"], 750)
        self.assertEqual(wire["wrap_up_allowance_microdollars"], 500_000)
        self.assertEqual(wire["wrap_up_steps"], 2)
        self.assertIsNone(wire["wrap_up_notice_amounts"])
        with self.assertRaises(ValueError):
            BudgetPolicy(wrap_up_warning_at=1.5).to_wire()
        with self.assertRaises(TypeError):
            BudgetPolicy(wrap_up_allowance_usd=UNLIMITED).to_wire()
