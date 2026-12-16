from __future__ import annotations

import unittest

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply

from borril import Agent, CustomPrompt, ProviderSpec
from borril.prompts import prompt_to_wire
from borril.types import ModelPolicy, ModelRef, Port, Template


def mock_provider(server: MockSseServer) -> ProviderSpec:
    return ProviderSpec(
        id="anthropic_mock",
        kind="anthropic",
        base_url=server.base_url,
        api_key="sk-mock",
    )


class TestPromptWire(unittest.TestCase):
    def test_defaults_send_nothing(self) -> None:
        self.assertEqual(prompt_to_wire(), {})

    def test_choices_and_fields_go_on_the_wire(self) -> None:
        self.assertEqual(
            prompt_to_wire(
                base_prompt="minimal",
                purpose="Coach runners.",
                project_instructions={"AGENTS.md": "Use km."},
                environment=CustomPrompt("Runs on a watch."),
                surface="a watch",
            ),
            {
                "base_prompt": "minimal",
                "environment": {"custom": "Runs on a watch."},
                "purpose": "Coach runners.",
                "project_instructions": [{"source": "AGENTS.md", "text": "Use km."}],
                "surface": "a watch",
            },
        )

    def test_a_template_sends_its_prompt_fields(self) -> None:
        template = Template(
            id="coach",
            persona="Plan runs.",
            model_policy=ModelPolicy(
                primary=ModelRef(provider="anthropic", model="claude-sonnet-5-5")
            ),
            ports=[Port(id="ask")],
            purpose="Coach runners.",
            base_prompt=CustomPrompt("Be terse."),
        )
        wire = template.to_wire()
        self.assertEqual(wire["purpose"], "Coach runners.")
        self.assertEqual(wire["base_prompt"], {"custom": "Be terse."})
        self.assertNotIn("environment", wire)

    def test_an_unknown_mode_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            prompt_to_wire(base_prompt="minmal")
        with self.assertRaises(ValueError):
            Agent(model="anthropic/claude-sonnet-5-5", environment="minimal")


class TestPromptLayersOverStdio(unittest.IsolatedAsyncioTestCase):
    async def system_text(self, **kwargs: object) -> str:
        mock_llm = MockSseServer([text_reply("Ready.")])
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Plan the week's runs.",
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
                **kwargs,  # type: ignore[arg-type]
            ) as agent:
                reply = await agent.run("Plan my week.")
                self.assertEqual(reply.text, "Ready.")
            return "".join(block["text"] for block in mock_llm.seen_bodies[0]["system"])
        finally:
            await mock_llm.stop()

    async def test_the_default_prompt_has_the_base_rules_and_purpose(self) -> None:
        system = await self.system_text(
            purpose="Coach the user through a half marathon.",
            project_instructions={"AGENTS.md": "Use kilometres."},
            surface="a chat app",
        )
        self.assertTrue(system.startswith("You are an AI agent working for the user"))
        self.assertIn("Keep going until the request is resolved.", system)
        self.assertIn("Your purpose: Coach the user through a half marathon.", system)
        self.assertLess(
            system.index("Your purpose:"), system.index("Plan the week's runs.")
        )
        self.assertIn(
            '<project_instructions source="AGENTS.md">\nUse kilometres.', system
        )
        self.assertIn("Surface: a chat app", system)

    async def test_none_leaves_only_the_instructions(self) -> None:
        system = await self.system_text(base_prompt="none", environment="none")
        self.assertEqual(system, "Plan the week's runs.")

    async def test_the_daemon_accepts_a_registered_template_with_prompt_fields(
        self,
    ) -> None:
        mock_llm = MockSseServer([])
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                reply = await agent.client.register_template(
                    Template(
                        id="registered-coach",
                        persona="Plan runs.",
                        model_policy=ModelPolicy(
                            primary=ModelRef(
                                provider="anthropic_mock", model="claude-sonnet-4-5"
                            )
                        ),
                        ports=[Port(id="ask")],
                        purpose="Coach runners.",
                        base_prompt="minimal",
                        project_instructions={"AGENTS.md": "Use km."},
                        environment=CustomPrompt("On a watch."),
                        surface="a watch",
                    )
                )
                self.assertTrue(reply.get("ok", True))
        finally:
            await mock_llm.stop()

    async def test_a_custom_base_replaces_the_rules(self) -> None:
        system = await self.system_text(
            base_prompt=CustomPrompt("You are terse."), environment="none"
        )
        self.assertEqual(system, "You are terse.\n\nPlan the week's runs.")


if __name__ == "__main__":
    unittest.main()
