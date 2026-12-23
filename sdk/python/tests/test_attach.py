from __future__ import annotations

import asyncio
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply

from borril import Agent, BorrilRpcError, ProviderSpec, attach, attach_socket_path


@unittest.skipUnless(BORRILD_BIN.is_file(), "build borrild: cargo build --bin borrild")
class TestAttach(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory(dir="/tmp")
        runtime = Path(self.dir.name) / "runtime"
        runtime.mkdir(mode=0o700)
        self.env = mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": str(runtime)})
        self.env.start()
        self.mock = MockSseServer(
            [text_reply("From the app."), text_reply("From the client.")]
        )
        await self.mock.start()

    async def asyncTearDown(self) -> None:
        await self.mock.stop()
        self.env.stop()
        self.dir.cleanup()

    async def test_a_client_joins_the_app_that_holds_the_database(self) -> None:
        db = Path(self.dir.name) / "app.db"
        async with Agent(
            name="app",
            model="anthropic_mock/claude-sonnet-4-5",
            provider=ProviderSpec(
                id="anthropic_mock",
                kind="anthropic",
                base_url=self.mock.base_url,
                api_key="sk-mock",
            ),
            db=db,
            borrild_bin=BORRILD_BIN,
        ) as agent:
            instance = f"{agent.template_id}:u1"
            socket = attach_socket_path(db)
            self.assertTrue(socket.startswith(os.environ["XDG_RUNTIME_DIR"]))
            self.assertTrue(Path(socket).exists())

            async with attach(db, label="notebook") as client:
                events: list[dict] = []

                async def follow() -> None:
                    async for event in client.watch(instance):
                        events.append(event.data)
                        if (
                            event.type == "turn_finished"
                            and len([e for e in events if e["type"] == "turn_finished"])
                            == 2
                        ):
                            return

                watching = asyncio.create_task(follow())
                await asyncio.sleep(0.2)
                reply = await agent.session("u1").run("hello")
                self.assertEqual(reply.text, "From the app.")

                sent = await client.dispatch(instance, "chat", {"message": "hi"})
                self.assertTrue(sent)
                await asyncio.wait_for(watching, 20)
                texts = [e.get("text") for e in events if e["type"] == "message_end"]
                self.assertEqual(texts, ["From the app.", "From the client."])
                self.assertIn("usage", [e["type"] for e in events])

                with self.assertRaises(BorrilRpcError) as refused:
                    await client.upsert_template(id="other", model="anthropic_mock/x")
                self.assertIn("only the host", str(refused.exception))

            async with attach(db, read_only=True) as viewer:
                with self.assertRaises(BorrilRpcError):
                    await viewer.dispatch(instance, "chat", {"message": "no"})
        self.assertFalse(Path(socket).exists())
        self.assertEqual(len(self.mock.seen_bodies), 2)


class TestPeerCheck(unittest.TestCase):
    def test_only_a_process_of_the_same_user_is_accepted(self) -> None:
        import socket
        import struct

        from borril.client import _verify_peer_uid

        if not hasattr(socket, "SO_PEERCRED"):
            self.skipTest("SO_PEERCRED is Linux only")
        left, right = socket.socketpair()
        with left, right:
            _verify_peer_uid(left, "/run/borril/attach.sock")

        class Stranger:
            def getsockopt(self, *_args: object) -> bytes:
                return struct.pack("3i", 1, os.geteuid() + 1, 0)

        with self.assertRaises(PermissionError):
            _verify_peer_uid(Stranger(), "/run/borril/attach.sock")

    def test_a_trusted_daemon_uid_accepts_that_user_only(self) -> None:
        import struct

        from borril.client import _verify_peer_uid, _verify_socket_owner

        other = os.geteuid() + 1

        class Stranger:
            def getsockopt(self, *_args: object) -> bytes:
                return struct.pack("3i", 1, other, 0)

        _verify_peer_uid(Stranger(), "/run/borril.sock", other)
        with self.assertRaises(PermissionError):
            _verify_peer_uid(Stranger(), "/run/borril.sock", other + 1)
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "borril.sock")
            Path(path).touch()
            _verify_socket_owner(path)
            with self.assertRaises(PermissionError):
                _verify_socket_owner(path, other)

    def test_clients_pass_the_trusted_daemon_uid_on(self) -> None:
        from borril import BorrilClient

        client = BorrilClient.connect_uds("/run/borril.sock", trusted_daemon_uid=42)
        self.assertEqual(client.trusted_daemon_uid, 42)
        with tempfile.TemporaryDirectory() as d:
            db = Path(d) / "x.db"
            db.touch()
            self.assertIsNone(attach(db).trusted_daemon_uid)
        agent = Agent(
            model="scripted/x",
            name="a",
            socket="/run/borril.sock",
            trusted_daemon_uid=42,
        )
        self.assertEqual(agent.client.trusted_daemon_uid, 42)
