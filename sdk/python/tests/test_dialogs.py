from __future__ import annotations

import json
import unittest
from pathlib import Path

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply, tool_use

from borril import (
    Agent,
    BorrilConfirmationRequired,
    BorrilRpcError,
    BorrilSuspendedError,
    Dialog,
    DialogAnswer,
    ProviderSpec,
    ResumeDecision,
    Suspended,
    interaction_dialog,
)

GOLDENS = (
    Path(__file__).resolve().parents[3]
    / "crates"
    / "borrild"
    / "tests"
    / "fixtures"
    / "dialogs_wire.json"
)

QUESTION = {
    "title": "Which database?",
    "questions": [
        {
            "id": "db",
            "text": "Which database should the service use?",
            "options": [
                {"id": "sqlite", "label": "SQLite"},
                {"id": "pg", "label": "Postgres"},
            ],
            "recommended": "sqlite",
            "allow_free_text": True,
        }
    ],
}


def provider(base_url: str) -> ProviderSpec:
    return ProviderSpec(
        id="anthropic_mock", kind="anthropic", base_url=base_url, api_key="sk-mock"
    )


class TestDialogShape(unittest.TestCase):
    def test_the_sdk_derives_the_dialogs_the_kernel_derives(self) -> None:
        cases = json.loads(GOLDENS.read_text())
        self.assertGreaterEqual(len(cases), 4)
        for case in cases:
            interaction = case["interaction"]
            derived = interaction_dialog(
                interaction["kind"],
                interaction["interaction_id"],
                interaction["prompt"],
                interaction["payload"],
            )
            expected = case["dialog"]
            if expected is None:
                self.assertIsNone(derived, interaction["kind"])
            else:
                self.assertEqual(
                    derived, Dialog.from_wire(expected), interaction["kind"]
                )

    def test_a_pre_0_15_tainted_approval_derives_the_tool_approval_dialog(self) -> None:
        payload = {
            "call_id": "c1",
            "tool_name": "write_note",
            "args": {"text": "hi"},
        }
        current = interaction_dialog("tool_approval", "approve_c1", "Approve?", payload)
        legacy = interaction_dialog(
            "tainted_tool_approval", "approve_c1", "Approve?", payload
        )
        self.assertIsNotNone(current)
        self.assertEqual(legacy, current)
        event = Suspended(
            interaction_id="approve_c1",
            kind="tainted_tool_approval",
            prompt="Approve?",
            payload=payload,
        )
        self.assertEqual(event.dialog, current)

    def test_an_answer_decision_goes_on_the_wire(self) -> None:
        decision = ResumeDecision.answer(
            [DialogAnswer.choose("db", "pg"), DialogAnswer("note", text="hi")]
        )
        self.assertEqual(
            decision.to_wire(),
            {
                "kind": "answer",
                "answers": [
                    {"question_id": "db", "selected": ["pg"]},
                    {"question_id": "note", "selected": [], "text": "hi"},
                ],
            },
        )


class TestDialogsAgainstTheDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_a_question_round_trips_and_an_approval_is_refused(self) -> None:
        mock_llm = MockSseServer(
            [tool_use("toolu_q1", "ask_user", QUESTION), text_reply("Postgres it is.")]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                ask_user=True,
                provider=provider(mock_llm.base_url),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("user-1")
                with self.assertRaises(BorrilSuspendedError) as asked:
                    await session.run("Set up storage.")
                pending = asked.exception.suspended
                dialog = pending.dialog
                assert dialog is not None
                self.assertEqual(dialog.id, pending.interaction_id)
                self.assertEqual(dialog.questions[0].recommended, "sqlite")
                self.assertEqual(
                    [o.label for o in dialog.questions[0].options],
                    ["SQLite", "Postgres"],
                )

                with self.assertRaises(BorrilRpcError) as refused:
                    await session.resume(
                        pending.interaction_id, ResumeDecision.approve()
                    )
                self.assertIn("can't be approved", refused.exception.message)
                with self.assertRaises(BorrilRpcError):
                    await session.answer(
                        pending.interaction_id, [DialogAnswer.choose("db", "mysql")]
                    )

                reply = await session.answer(
                    pending.interaction_id,
                    [DialogAnswer("db", ("pg",), "version 17")],
                )
                self.assertEqual(reply.text, "Postgres it is.")
                result = json.dumps(mock_llm.seen_bodies[-1]["messages"])
                self.assertIn("Postgres", result)
                self.assertIn("version 17", result)
        finally:
            await mock_llm.stop()

    async def test_a_large_switch_asks_first_and_a_confirmed_repeat_switches(
        self,
    ) -> None:
        mock_llm = MockSseServer([text_reply("Hello.")])
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                switchable_models=["anthropic_mock/claude-opus-4-5"],
                provider=provider(mock_llm.base_url),
                daemon_args=["--switch-confirm-context-tokens", "1"],
                borrild_bin=BORRILD_BIN,
            ) as agent:
                session = agent.session("user-1")
                await session.run("Hello.")
                with self.assertRaises(BorrilConfirmationRequired) as asked:
                    await session.switch_model("claude-opus-4-5")
                required = asked.exception
                self.assertIn("uncached", required.dialog.body)
                self.assertEqual(required.confirm_option, "switch")
                status = await session.model_status()
                self.assertEqual(status["current"]["model"], "claude-sonnet-4-5")

                with self.assertRaises(BorrilRpcError) as kept:
                    await session.switch_model(
                        "claude-opus-4-5", confirm=required.confirm("keep")
                    )
                self.assertNotIsInstance(kept.exception, BorrilConfirmationRequired)

                switch = await session.switch_model(
                    "claude-opus-4-5", confirm=required.confirm()
                )
                self.assertEqual(switch["current"]["model"], "claude-opus-4-5")

                with self.assertRaises(BorrilConfirmationRequired) as back:
                    await session.reset_model()
                done = await session.reset_model(confirm=back.exception.confirm())
                self.assertFalse(done["overridden"])
        finally:
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
