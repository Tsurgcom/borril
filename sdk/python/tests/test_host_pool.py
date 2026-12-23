from __future__ import annotations

import asyncio
import json
import os
import signal
import sys
import tempfile
import textwrap
import unittest
from collections import Counter
from pathlib import Path

from test_tcp import BORRILD_BIN, Daemon

from borril import Agent, BorrilClient, BorrilRpcError, ProviderSpec, tool

WORKER = textwrap.dedent(
    '''
    import asyncio
    import json
    import os
    import sys
    from pathlib import Path

    from borril import Agent, ProviderSpec, tool

    sock, logs, script = sys.argv[1], Path(sys.argv[2]), json.loads(sys.argv[3])
    replies = [r if isinstance(r, str) else [tuple(c) for c in r] for r in script]


    @tool
    async def work(phase: str, wait_for: int) -> str:
        """Does a unit of work.

        Args:
            phase: The test phase.
            wait_for: How many calls of the phase to wait for.
        """
        log = logs / f"{phase}.log"
        with log.open("a") as f:
            f.write(f"{os.getpid()}\\n")
        for _ in range(1500):
            if len(log.read_text().splitlines()) >= wait_for:
                break
            await asyncio.sleep(0.02)
        return "worked"


    async def main() -> None:
        async with Agent(
            name="shop",
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", replies),
            tools=[work],
            socket=sock,
            pool="web",
        ):
            (logs / f"ready-{os.getpid()}").touch()
            await asyncio.Event().wait()


    asyncio.run(main())
    '''
)


def calls(phase: str, n: int, wait_for: int) -> list[object]:
    return [[("work", {"phase": phase, "wait_for": wait_for})] for _ in range(n)]


SCRIPT: list[object] = [
    *calls("spread", 8, 8),
    *["done"] * 8,
    *calls("kill", 4, 5),
    *["done"] * 4,
    *[item for _ in range(3) for item in (*calls("after", 1, 0), "done")],
]


@tool
def refund(order: str) -> str:
    """Refunds an order.

    Args:
        order: The order number.
    """
    return order


class TestHostPool(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        if not BORRILD_BIN.exists():
            self.skipTest(f"borrild binary not found at {BORRILD_BIN}")
        self.daemon = Daemon(tls=False)
        await self.daemon.start()
        self.logs = Path(tempfile.mkdtemp(prefix="bpool", dir="/tmp"))
        self.workers: list[asyncio.subprocess.Process] = []

    async def asyncTearDown(self) -> None:
        for proc in self.workers:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()
        await self.daemon.stop()
        self.daemon.cleanup()
        for path in self.logs.iterdir():
            path.unlink()
        self.logs.rmdir()

    async def start_workers(self, n: int) -> None:
        env = dict(os.environ)
        env["PYTHONPATH"] = os.pathsep.join(sys.path)
        for _ in range(n):
            self.workers.append(
                await asyncio.create_subprocess_exec(
                    sys.executable,
                    "-c",
                    WORKER,
                    str(self.daemon.sock),
                    str(self.logs),
                    json.dumps(SCRIPT),
                    env=env,
                    stdout=asyncio.subprocess.DEVNULL,
                )
            )
            ready = self.logs / f"ready-{self.workers[-1].pid}"
            for _ in range(1500):
                if ready.exists():
                    break
                await asyncio.sleep(0.02)
            self.assertTrue(ready.exists(), "a worker joined the pool")

    def pids(self, phase: str) -> list[int]:
        log = self.logs / f"{phase}.log"
        return [int(line) for line in log.read_text().split()] if log.exists() else []

    async def until_logged(self, phase: str, n: int) -> None:
        for _ in range(1500):
            if len(self.pids(phase)) >= n:
                return
            await asyncio.sleep(0.02)
        self.fail(f"{n} calls of {phase} did not arrive: {self.pids(phase)}")

    async def test_four_workers_share_calls_and_a_killed_one_fails_only_its_own(
        self,
    ) -> None:
        await self.start_workers(4)
        async with BorrilClient.connect_uds(self.daemon.sock, role="client") as client:

            async def run(session: str) -> str:
                return "".join(
                    [
                        ev.text_delta
                        async for ev in client.dispatch_stream(
                            f"shop:{session}", "chat", "go"
                        )
                        if ev.text_delta
                    ]
                )

            spread = await asyncio.gather(*(run(f"s{i}") for i in range(8)))
            self.assertEqual(spread, ["done"] * 8)
            counts = Counter(self.pids("spread"))
            self.assertEqual(set(counts), {p.pid for p in self.workers})
            for pid, n in counts.items():
                self.assertLessEqual(abs(n - 2) * 4, 2, f"{pid}: {counts}")

            killed = asyncio.gather(*(run(f"k{i}") for i in range(4)))
            await self.until_logged("kill", 4)
            victim = self.pids("kill")[0]
            os.kill(victim, signal.SIGKILL)
            with (self.logs / "kill.log").open("a") as log:
                log.write("0\n")
            self.assertEqual(await killed, ["done"] * 4)
            self.assertEqual(Counter(self.pids("kill"))[victim], 1)

            for i in range(3):
                self.assertEqual(await run(f"a{i}"), "done")
            after = self.pids("after")
            self.assertEqual(len(after), 3)
            self.assertNotIn(victim, after)

            histories = await asyncio.gather(
                *(client.instance_history(f"shop:k{i}") for i in range(4))
            )
            disconnected = [h for h in histories if "host peer disconnected" in repr(h)]
            self.assertEqual(len(disconnected), 1, histories)

    async def test_a_worker_with_other_tools_is_refused_and_named(self) -> None:
        await self.start_workers(1)
        drifted = Agent(
            name="shop",
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", ["done"]),
            tools=[refund],
            socket=str(self.daemon.sock),
            pool="web",
        )
        with self.assertRaises(BorrilRpcError) as refused:
            await drifted.start()
        self.assertEqual(refused.exception.code, -32005)
        self.assertIn("+refund", str(refused.exception))
        self.assertIn("-work", str(refused.exception))
        await drifted.close()

        lone = BorrilClient.connect_uds(
            self.daemon.sock, role="host", auto_reconnect=False
        )
        with self.assertRaises(BorrilRpcError) as conflict:
            await lone.connect()
        self.assertEqual(conflict.exception.code, -32005)
        await lone.close()

    async def test_a_member_takes_over_only_on_its_first_connection(self) -> None:
        steady = BorrilClient.connect_uds(self.daemon.sock, pool="web")
        deploy = BorrilClient.connect_uds(self.daemon.sock, pool="web", takeover=True)
        try:
            await steady.connect()
            await deploy.connect()

            async def takeovers() -> dict[int, bool]:
                stats = await steady.daemon_stats()
                return {
                    m["conn_id"]: m["takeover"]
                    for m in stats["host_pools"][0]["members"]
                }

            self.assertEqual(
                await takeovers(), {steady.conn_id: False, deploy.conn_id: True}
            )
            await deploy.connect()
            self.assertEqual(
                await takeovers(), {steady.conn_id: False, deploy.conn_id: False}
            )
        finally:
            await deploy.close()
            await steady.close()

    def test_the_pool_goes_with_a_daemon_the_agent_connects_to(self) -> None:
        with self.assertRaises(ValueError):
            Agent(name="shop", model="scripted/m", pool="web")
        with self.assertRaises(ValueError):
            BorrilClient.connect_uds("/tmp/x.sock", role="client", pool="web")
        with self.assertRaises(ValueError):
            BorrilClient.connect_uds("/tmp/x.sock", pool=" ")
        client = BorrilClient.connect_uds("/tmp/x.sock", pool="web")
        self.assertEqual((client.role, client.host_id), ("host", "web"))


if __name__ == "__main__":
    unittest.main()
