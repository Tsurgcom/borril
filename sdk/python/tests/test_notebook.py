from __future__ import annotations

import unittest

from test_borril_uds_e2e import BORRILD_BIN

from borril import (
    Agent,
    BorrilRpcError,
    ContentPart,
    FileSent,
    NotebookConfig,
    Proactive,
    ProviderSpec,
    TimeSettings,
)


class NotebookSdkTests(unittest.IsolatedAsyncioTestCase):
    async def test_notebook_crud_upload_routing_macros_and_send_file(self) -> None:
        script = ProviderSpec.scripted(
            "sp",
            [
                [
                    (
                        "write",
                        {
                            "path": "summary.md",
                            "content": "# Summary\nAll checks green.\n",
                        },
                    ),
                    (
                        "send_file",
                        {
                            "path": "%/summary.md",
                            "caption": "Final summary",
                        },
                    ),
                ],
                "Done and delivered.",
            ],
        )

        async with Agent(
            name="notebook_py",
            model="sp/mock-1",
            instructions="Manage notes and deliver reports.",
            provider=script,
            borrild_bin=BORRILD_BIN,
            notebook=NotebookConfig(
                route_uploads_over_bytes=64,
                expand_macros=True,
                send_file=True,
            ),
        ) as agent:
            session = agent.session("ada")

            seeded = await session.notebook_put(
                "heartbeat.md",
                "- check inbox\n",
                pinned=True,
            )
            self.assertTrue(seeded.pinned)
            self.assertEqual(seeded.last_writer, "user")

            await session.notebook_put(
                "checklist.md", "Verify all outputs.", pinned=False
            )

            got = await session.notebook_get("heartbeat.md")
            self.assertIsNotNone(got)
            assert got is not None
            self.assertEqual(got.content, "- check inbox\n")

            pinned = await session.notebook_pinned()
            self.assertEqual([d.path for d in pinned], ["heartbeat.md"])

            entries = await session.notebook_list()
            self.assertEqual(
                [e.path for e in entries],
                ["checklist.md", "heartbeat.md"],
            )

            usage = await session.notebook_usage()
            self.assertEqual(usage.file_count, 2)
            self.assertGreater(usage.total_bytes, 0)

            big_upload = ContentPart.from_text(
                '<file path="logs/run.log">\n' + ("INFO ok line\n" * 10) + "</file>"
            )
            sent_events: list[FileSent] = []
            async with session.stream(
                "Run %checklist on the attached log",
                attachments=[big_upload],
            ) as stream:
                async for ev in stream:
                    if isinstance(ev, FileSent):
                        sent_events.append(ev)

            self.assertEqual(len(sent_events), 1)
            ev = sent_events[0]
            self.assertEqual(ev.path, "%/summary.md")
            self.assertEqual(ev.filename, "summary.md")
            self.assertEqual(ev.encoding, "utf-8")
            self.assertEqual(ev.caption, "Final summary")

            artifact = await session.get_artifact(ev.artifact_id)
            self.assertIsNotNone(artifact)
            assert artifact is not None
            self.assertIn("All checks green.", artifact["content"])

            page = await agent.client.events_since(session.instance_id, after_seq=0)
            durable_sent = [r for r in page.events if r.type == "file.sent"]
            self.assertEqual(len(durable_sent), 1)
            self.assertEqual(durable_sent[0].data["artifact_id"], ev.artifact_id)
            self.assertEqual(durable_sent[0].data["filename"], "summary.md")
            self.assertEqual(durable_sent[0].data["encoding"], "utf-8")

            forked = await session.fork("ada-fork")
            forked_hb = await forked.notebook_get("heartbeat.md")
            self.assertIsNotNone(forked_hb)
            assert forked_hb is not None
            self.assertEqual(forked_hb.content, "- check inbox\n")
            self.assertTrue(forked_hb.pinned)

            uploaded = await session.notebook_get("uploads/run.log")
            self.assertIsNotNone(uploaded)
            assert uploaded is not None
            self.assertIn("INFO ok line", uploaded.content)

            with self.assertRaises(BorrilRpcError):
                await session.notebook_put(
                    "heartbeat.md",
                    "duplicate create\n",
                    pinned=True,
                    expected_rev="",
                )
            with self.assertRaises(BorrilRpcError):
                await session.notebook_put(
                    "heartbeat.md",
                    "stale update\n",
                    pinned=True,
                    expected_rev="deadbeef",
                )

            updated = await session.notebook_put(
                "heartbeat.md",
                "- check inbox\n- check alerts\n",
                pinned=True,
                expected_rev=seeded.rev,
            )
            self.assertIn("- check alerts", updated.content)

            self.assertTrue(await session.notebook_delete("checklist.md"))
            self.assertFalse(await session.notebook_delete("checklist.md"))

    async def test_proactive_heartbeat_doc_zero_cost_skip(self) -> None:
        script = ProviderSpec.scripted(
            "sp",
            [
                '{"act": true, "message": "Check pending alert."}',
                "Alert handled.",
            ],
        )
        async with Agent(
            name="heartbeat_py",
            model="sp/mock-1",
            instructions="Monitor heartbeat items.",
            provider=script,
            borrild_bin=BORRILD_BIN,
            notebook=NotebookConfig(),
            time=TimeSettings(
                proactive=Proactive(heartbeat_doc="heartbeat.md"),
            ),
        ) as agent:
            session = agent.session("ada")

            missing = await session.check_proactive()
            self.assertEqual(missing["outcome"], "skipped")
            self.assertEqual(missing["reason"], "empty_heartbeat")

            await session.notebook_put("heartbeat.md", "  \n\t ", pinned=True)
            blank = await session.check_proactive()
            self.assertEqual(blank["outcome"], "skipped")
            self.assertEqual(blank["reason"], "empty_heartbeat")

            await session.notebook_put(
                "heartbeat.md", "- Check pending alert\n", pinned=True
            )
            acted = await session.check_proactive()
            self.assertEqual(acted["outcome"], "acted")


if __name__ == "__main__":
    unittest.main()
