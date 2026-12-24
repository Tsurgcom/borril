from __future__ import annotations

import asyncio
import shutil
import socket
import ssl
import tempfile
import unittest
from pathlib import Path
from typing import Optional

from borril import Agent, BorrilClient, BorrilRpcError, ProviderSpec, tool
from borril.wire import OUT_OF_SCOPE_CODE

REPO_ROOT = Path(__file__).resolve().parents[3]
BORRILD_BIN = REPO_ROOT / "target" / "debug" / "borrild"
TLS = REPO_ROOT / "crates" / "borrild" / "tests" / "fixtures" / "tls"
CA = TLS / "ca.pem"
TOKEN = "python-tcp-token-0123456789abcdef0123456789"
UNAUTHORIZED_CODE = -32004


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


class Daemon:
    def __init__(self, *, tls: bool = True) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="btcp", dir="/tmp"))
        self.sock = self.dir / "d.sock"
        self.token = self.dir / "token"
        self.token.write_text(TOKEN + "\n")
        self.port = free_port()
        self.tls = tls
        self.proc: Optional[asyncio.subprocess.Process] = None

    @property
    def address(self) -> str:
        scheme = "tls" if self.tls else "tcp"
        return f"{scheme}://localhost:{self.port}"

    async def start(self) -> None:
        listen = ["--listen", f"127.0.0.1:{self.port}"]
        listen += (
            [
                "--tls-cert",
                str(TLS / "server.pem"),
                "--tls-key",
                str(TLS / "server.key"),
            ]
            if self.tls
            else ["--listen-plaintext"]
        )
        self.proc = await asyncio.create_subprocess_exec(
            str(BORRILD_BIN),
            "--socket",
            str(self.sock),
            "--db",
            str(self.dir / "d.db"),
            "--auth-token-file",
            str(self.token),
            *listen,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL,
        )
        for _ in range(400):
            try:
                _, writer = await asyncio.open_connection("127.0.0.1", self.port)
            except OSError:
                await asyncio.sleep(0.025)
                continue
            writer.close()
            return
        raise RuntimeError("borrild did not listen on TCP")

    async def stop(self) -> None:
        if self.proc is not None and self.proc.returncode is None:
            self.proc.terminate()
            await self.proc.wait()
        self.proc = None

    def cleanup(self) -> None:
        shutil.rmtree(self.dir, ignore_errors=True)


ran: list[str] = []


@tool
def order_status(order: str) -> dict[str, str]:
    """Looks up an order.

    Args:
        order: The order number.
    """
    ran.append(order)
    return {"order": order, "status": "shipped"}


class TcpCase(unittest.IsolatedAsyncioTestCase):
    tls = True

    async def asyncSetUp(self) -> None:
        if not BORRILD_BIN.exists():
            self.skipTest(f"borrild binary not found at {BORRILD_BIN}")
        ran.clear()
        self.daemon = Daemon(tls=self.tls)
        await self.daemon.start()

    async def asyncTearDown(self) -> None:
        await self.daemon.stop()
        self.daemon.cleanup()

    def host(self, replies: list[object]) -> Agent:
        return Agent(
            name="support",
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", replies),  # type: ignore[arg-type]
            tools=[order_status],
            address=self.daemon.address,
            auth_token=TOKEN,
            tls_ca_file=CA if self.tls else None,
        )

    def worker(self, **options: object) -> BorrilClient:
        return BorrilClient.connect_tcp(
            self.daemon.address,
            auth_token=TOKEN,
            tls_ca_file=CA if self.tls else None,
            role="client",
            **options,  # type: ignore[arg-type]
        )


class TestTls(TcpCase):
    async def test_a_host_runs_tools_and_a_scoped_worker_drives_it(self) -> None:
        script: list[object] = [
            [("order_status", {"order": "A-1"})],
            "A-1 has shipped.",
            [("order_status", {"order": "B-2"})],
            "B-2 has shipped.",
        ]
        async with self.host(script) as agent:
            reply = await agent.run("Where is A-1?", session="u-alice")
            self.assertEqual(reply.text, "A-1 has shipped.")
            async with self.worker(scope={"key_prefix": "u-"}) as worker:
                texts = [
                    ev.text_delta
                    async for ev in worker.dispatch_stream(
                        "support:u-bob", "chat", "Where is B-2?"
                    )
                    if ev.text_delta
                ]
                self.assertEqual("".join(texts), "B-2 has shipped.")
                with self.assertRaises(BorrilRpcError) as refused:
                    await worker.inspect("support:admin")
                self.assertEqual(refused.exception.code, OUT_OF_SCOPE_CODE)
        self.assertEqual(ran, ["A-1", "B-2"])

    async def test_a_wrong_token_is_refused_at_the_handshake(self) -> None:
        client = BorrilClient.connect_tcp(
            self.daemon.address,
            auth_token=TOKEN + "x",
            tls_ca_file=CA,
            auto_reconnect=False,
        )
        with self.assertRaises(BorrilRpcError) as refused:
            await client.connect()
        self.assertEqual(refused.exception.code, UNAUTHORIZED_CODE)
        self.assertNotIn(TOKEN, str(refused.exception))

    async def test_the_token_can_come_from_the_environment(self) -> None:
        from unittest import mock

        with mock.patch.dict("os.environ", {"BORRIL_AUTH_TOKEN": TOKEN}):
            async with BorrilClient.connect_tcp(
                f"localhost:{self.daemon.port}", tls_ca_file=CA
            ) as client:
                stats = await client.daemon_stats()
        self.assertEqual(stats["status"], "ok")

    async def test_an_untrusted_certificate_is_refused(self) -> None:
        client = BorrilClient.connect_tcp(
            self.daemon.address, auth_token=TOKEN, auto_reconnect=False
        )
        with self.assertRaises(ssl.SSLError):
            await client.connect()
        renamed = BorrilClient.connect_tcp(
            self.daemon.address,
            auth_token=TOKEN,
            tls_ca_file=CA,
            tls_server_name="borrild.example",
            auto_reconnect=False,
        )
        with self.assertRaises(ssl.SSLError):
            await renamed.connect()

    async def test_a_reconnect_authenticates_again(self) -> None:
        async with self.worker(reconnect_timeout=10.0) as worker:
            await worker.daemon_stats()
            await self.daemon.stop()
            await self.daemon.start()
            stats = await worker.daemon_stats()
        self.assertEqual(stats["status"], "ok")


class TestSilentServer(unittest.IsolatedAsyncioTestCase):
    async def test_a_server_that_never_answers_tls_fails_the_connect(self) -> None:
        dropped = asyncio.Event()

        async def ignore(
            reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            try:
                while await reader.read(4096):
                    pass
            except OSError:
                pass
            writer.close()
            dropped.set()

        server = await asyncio.start_server(ignore, "127.0.0.1", 0)
        self.addCleanup(server.close)
        address = f"127.0.0.1:{server.sockets[0].getsockname()[1]}"
        client = BorrilClient.connect_tcp(address, auth_token=TOKEN, rpc_timeout=0.2)
        with self.assertRaisesRegex(
            TimeoutError, f"{address}: no answer within 0.2 seconds"
        ):
            await asyncio.wait_for(client.connect(), 5)
        await asyncio.wait_for(dropped.wait(), 5)
        await client.close()


class TestSeveralHosts(TcpCase):
    async def test_tool_calls_fall_back_to_a_live_host_when_the_newest_leaves(
        self,
    ) -> None:
        ran_second: list[str] = []

        @tool(name="order_status")
        def second_order_status(order: str) -> dict[str, str]:
            """Looks up an order.

            Args:
                order: The order number.
            """
            ran_second.append(order)
            return {"order": order, "status": "shipped"}

        script: list[object] = [
            [("order_status", {"order": "A-1"})],
            "one",
            [("order_status", {"order": "B-2"})],
            "two",
        ]
        async with self.host(script) as first:
            second_client = BorrilClient.connect_tcp(
                self.daemon.address,
                auth_token=TOKEN,
                tls_ca_file=CA,
                role="host",
                takeover=True,
                host_id="borril-agent",
            )
            async with second_client:
                second = Agent(
                    name="support",
                    model="scripted/m",
                    provider=ProviderSpec.scripted("scripted", script),  # type: ignore[arg-type]
                    tools=[second_order_status],
                    client=second_client,
                )
                await second.start()
                self.assertEqual((await first.run("A-1?", session="u-a")).text, "one")
            self.assertEqual((await first.run("B-2?", session="u-b")).text, "two")
        self.assertEqual(ran_second, ["A-1"])
        self.assertEqual(ran, ["B-2"])


class TestPlaintextLoopback(TcpCase):
    tls = False

    async def test_plaintext_works_on_loopback_with_the_token(self) -> None:
        async with self.host(["Hello."]) as agent:
            reply = await agent.run("Hi", session="u-carol")
        self.assertEqual(reply.text, "Hello.")


class TestAddresses(unittest.TestCase):
    def test_plaintext_is_refused_off_loopback_and_addresses_need_a_port(self) -> None:
        with self.assertRaises(ValueError):
            BorrilClient.connect_tcp("tcp://borrild:7443", auth_token=TOKEN)
        for bad in ["borrild", "borrild:", "http://borrild:7443", "borrild:99999"]:
            with self.assertRaises(ValueError, msg=bad):
                BorrilClient.connect_tcp(bad, auth_token=TOKEN)
        BorrilClient.connect_tcp("tcp://[::1]:7443", auth_token=TOKEN)
        BorrilClient.connect_tcp("borrild:7443", auth_token=TOKEN)

    def test_an_agent_takes_one_way_to_reach_its_daemon(self) -> None:
        with self.assertRaises(ValueError):
            Agent(name="a", model="m/m", socket="/tmp/x.sock", address="borrild:7443")
        with self.assertRaises(ValueError):
            Agent(name="a", model="m/m", auth_token=TOKEN)


if __name__ == "__main__":
    unittest.main()
