from __future__ import annotations

import asyncio
import json
import shutil
import sys
import tempfile
import unittest
import uuid
from pathlib import Path
from typing import Any, Optional

from borril import (
    Agent,
    BorrilClient,
    BorrilConnectionLost,
    BorrilRpcError,
    Permission,
    ProviderSpec,
    ResumeDecision,
    ToolContext,
    WatchEvent,
    tool,
)
from borril.wire import (
    ALREADY_ANSWERED_CODE,
    CURSOR_EXPIRED_CODE,
    CURSOR_INVALID_CODE,
    IDEMPOTENCY_CONFLICT_CODE,
    INTERACTION_NOT_PENDING_CODE,
    OUT_OF_SCOPE_CODE,
    OVERLOADED_CODE,
    ROLE_FORBIDDEN_CODE,
)

REPO_ROOT = Path(__file__).resolve().parents[3]
BORRILD_BIN = REPO_ROOT / "target" / "debug" / "borrild"
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from examples.gateway.asgi import GatewayApp  # noqa: E402
from examples.gateway.core import (  # noqa: E402
    Gateway,
    Overloaded,
    Principal,
)

AGENT = "shop"
USER_HEADER = "x-test-user"


async def fake_auth(headers: dict[str, str]) -> Optional[Principal]:
    user = headers.get(USER_HEADER)
    return Principal(user) if user else None


class Daemon:
    def __init__(self, *args: str) -> None:
        self.args = list(args)
        self.dir = Path(tempfile.mkdtemp(prefix="bgw", dir="/tmp"))
        self.sock = self.dir / "d.sock"
        self.db = self.dir / "d.db"
        self.proc: Optional[asyncio.subprocess.Process] = None

    async def start(self) -> None:
        self.proc = await asyncio.create_subprocess_exec(
            str(BORRILD_BIN),
            "--socket",
            str(self.sock),
            "--db",
            str(self.db),
            *self.args,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL,
        )
        for _ in range(400):
            if self.sock.exists():
                return
            await asyncio.sleep(0.025)
        raise RuntimeError("borrild did not create its socket")

    async def stop(self) -> None:
        if self.proc is not None and self.proc.returncode is None:
            self.proc.terminate()
            await self.proc.wait()
        self.proc = None

    def cleanup(self) -> None:
        shutil.rmtree(self.dir, ignore_errors=True)


class Http:
    def __init__(self, app: GatewayApp) -> None:
        self.app = app

    async def call(
        self,
        method: str,
        path: str,
        user: Optional[str] = None,
        body: Any = None,
        headers: Optional[dict[str, str]] = None,
    ) -> tuple[int, Any]:
        path, _, query = path.partition("?")
        hdrs = dict(headers or {})
        if user is not None:
            hdrs[USER_HEADER] = user
        raw = json.dumps(body).encode() if body is not None else b""
        sent: list[dict[str, Any]] = []
        delivered = False

        async def receive() -> dict[str, Any]:
            nonlocal delivered
            if not delivered:
                delivered = True
                return {"type": "http.request", "body": raw, "more_body": False}
            await asyncio.sleep(3600)
            return {"type": "http.disconnect"}

        async def send(msg: Any) -> None:
            sent.append(dict(msg))

        scope = {
            "type": "http",
            "method": method,
            "path": path,
            "query_string": query.encode(),
            "headers": [(k.encode(), v.encode()) for k, v in hdrs.items()],
        }
        await self.app(scope, receive, send)
        status = int(sent[0]["status"])
        data = b"".join(m.get("body", b"") for m in sent[1:])
        return status, json.loads(data) if data else None

    async def sse(
        self,
        user: str,
        *,
        last_event_id: Optional[str] = None,
        query: str = "",
        until: Any = None,
        stop: Optional[asyncio.Event] = None,
        timeout: float = 10.0,
    ) -> tuple[int, list[dict[str, Any]]]:
        hdrs = {USER_HEADER: user}
        if last_event_id is not None:
            hdrs["last-event-id"] = last_event_id
        gone = asyncio.Event()
        frames: list[dict[str, Any]] = []
        status: list[int] = []
        buf = b""

        async def receive() -> dict[str, Any]:
            waits = [asyncio.ensure_future(gone.wait())]
            if stop is not None:
                waits.append(asyncio.ensure_future(stop.wait()))
            await asyncio.wait(waits, return_when=asyncio.FIRST_COMPLETED)
            for w in waits:
                w.cancel()
            return {"type": "http.disconnect"}

        async def send(msg: Any) -> None:
            nonlocal buf
            if msg["type"] == "http.response.start":
                status.append(int(msg["status"]))
                return
            buf += msg.get("body", b"")
            while b"\n\n" in buf:
                chunk, buf = buf.split(b"\n\n", 1)
                frame: dict[str, Any] = {}
                for line in chunk.decode().splitlines():
                    k, _, v = line.partition(": ")
                    frame[k] = json.loads(v) if k == "data" else v
                frames.append(frame)
                if until is not None and until(frames):
                    gone.set()

        scope = {
            "type": "http",
            "method": "GET",
            "path": "/v1/events/stream",
            "query_string": query.encode(),
            "headers": [(k.encode(), v.encode()) for k, v in hdrs.items()],
        }
        task = asyncio.ensure_future(self.app(scope, receive, send))
        try:
            await asyncio.wait_for(asyncio.shield(task), timeout)
        except asyncio.TimeoutError:
            gone.set()
            await task
        return (status[0] if status else 0), frames


def has_terminal(n: int) -> Any:
    def check(frames: list[dict[str, Any]]) -> bool:
        ends = [
            f for f in frames if f.get("event") in ("turn.completed", "turn.suspended")
        ]
        return len(ends) >= n

    return check


@unittest.skipUnless(BORRILD_BIN.is_file(), "build borrild: cargo build --bin borrild")
class GatewayCase(unittest.IsolatedAsyncioTestCase):
    script: list[Any] = ["ok"] * 50

    async def asyncSetUp(self) -> None:
        self.daemon = Daemon()
        await self.daemon.start()
        self.gate = asyncio.Event()
        self.entered = asyncio.Event()
        self.host = self.make_host()
        await self.host.__aenter__()
        self.gateway = Gateway(self.daemon.sock, agent=AGENT)
        await self.gateway.start()
        self.http = Http(GatewayApp(self.gateway, fake_auth))

    def make_host(self) -> Agent:
        gate, entered = self.gate, self.entered

        @tool(permission=Permission.ASK)
        def transfer(ctx: ToolContext, amount: int) -> dict:
            """Moves money.

            Args:
                amount: How much.
            """
            return {"moved": amount}

        @tool(permission=Permission.ALLOW)
        async def slow(ctx: ToolContext) -> str:
            """Waits until the test releases it."""
            entered.set()
            await gate.wait()
            return "released"

        return Agent(
            name=AGENT,
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", self.script),
            tools=[transfer, slow],
            socket=self.daemon.sock,
        )

    async def asyncTearDown(self) -> None:
        self.gate.set()
        await self.gateway.close()
        try:
            await asyncio.wait_for(self.host.__aexit__(None, None, None), 5)
        except Exception:
            pass
        await self.daemon.stop()
        self.daemon.cleanup()

    async def send(self, user: str, text: str, key: Optional[str] = None) -> str:
        status, body = await self.http.call(
            "POST",
            "/v1/messages",
            user,
            {"text": text, "idempotency_key": key or uuid.uuid4().hex},
        )
        self.assertEqual(status, 202, body)
        return str(body["turn_id"])

    async def wait_event(
        self, user: str, kind: str, n: int = 1
    ) -> list[dict[str, Any]]:
        for _ in range(200):
            status, body = await self.http.call("GET", "/v1/events?cursor=0", user)
            self.assertEqual(status, 200, body)
            hits = [e for e in body["events"] if e["type"] == kind]
            if len(hits) >= n:
                return list(body["events"])
            await asyncio.sleep(0.05)
        self.fail(f"{user} never reached {n} x {kind}")

    async def raw_client(self, role: str = "client", **kw: Any) -> BorrilClient:
        client = BorrilClient(socket=str(self.daemon.sock), role=role, **kw)
        await client.connect()
        self.addAsyncCleanup(client.close)
        return client

    def as_principal(self, client: BorrilClient, principal: str) -> BorrilClient:
        return client.acting_as(principal)


class TestAuthentication(unittest.IsolatedAsyncioTestCase):
    async def test_every_route_refuses_an_unauthenticated_request(self) -> None:
        gateway = Gateway("/nonexistent.sock", agent=AGENT)
        routes = [
            ("POST", "/v1/messages"),
            ("GET", "/v1/events"),
            ("GET", "/v1/events/stream"),
            ("GET", "/v1/approvals"),
            ("POST", "/v1/approvals/x"),
            ("POST", "/v1/cancel"),
            ("GET", "/nope"),
        ]
        for app, user in (
            (GatewayApp(gateway), "alice"),
            (GatewayApp(gateway, fake_auth), None),
        ):
            http = Http(app)
            for method, path in routes:
                with self.subTest(method=method, path=path, user=user):
                    status, body = await http.call(method, path, user, {"text": "x"})
                    self.assertEqual(status, 401)
                    self.assertEqual(body, {"error": "unauthenticated"})


class TestIsolation(GatewayCase):
    script = [[("transfer", {"amount": 5})], [("transfer", {"amount": 5})]] + [
        "done"
    ] * 20

    async def test_session_key_comes_only_from_the_principal(self) -> None:
        status, body = await self.http.call(
            "POST",
            "/v1/messages",
            "alice",
            {
                "text": "pay",
                "idempotency_key": "k",
                "session": "bob",
                "instance_id": f"{AGENT}:bob",
            },
        )
        self.assertEqual(status, 202)
        await self.wait_event("alice", "turn.suspended")
        alice = Principal("alice")
        self.assertNotIn("alice", self.gateway.instance_for(alice))
        self.assertNotEqual(
            self.gateway.instance_for(alice),
            self.gateway.instance_for(Principal("bob")),
        )
        client = await self.raw_client()
        self.assertFalse((await client.inspect(f"{AGENT}:bob")).found)

        _, pend = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(len(pend["approvals"]), 1)
        iid = pend["approvals"][0]["interaction_id"]

        for path in ("/v1/approvals", "/v1/events"):
            _, data = await self.http.call("GET", path, "bob")
            self.assertEqual(next(iter(data.values())), [], path)
        status, frames = await self.http.sse("bob", timeout=0.5)
        self.assertEqual((status, frames), (200, []))
        status, body = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "bob", {"approve": True}
        )
        self.assertEqual(status, 409, body)
        _, pend = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(len(pend["approvals"]), 1)

    async def test_an_unscoped_client_connection_reads_every_users_session(
        self,
    ) -> None:
        """G-03: an unscoped client connection keeps access to every key."""
        await self.send("alice", "pay")
        await self.wait_event("alice", "turn.suspended")
        alice_inst = self.gateway.instance_for(Principal("alice"))
        client = await self.raw_client()
        listed = await client.list_instances(template_id=AGENT, lifecycle="suspended")
        [entry] = [i for i in listed if i.instance_id == alice_inst]
        assert entry.suspended_interaction is not None
        self.assertEqual(entry.suspended_interaction["payload"]["args"], {"amount": 5})
        hist = await client.instance_history(alice_inst)
        self.assertGreater(len(hist.entries), 0)

    async def test_g03_a_scoped_connection_is_refused_other_keys(self) -> None:
        """G-03: a connection scoped at hello reaches only its own keys."""
        await self.send("alice", "pay")
        await self.wait_event("alice", "turn.suspended")
        alice_inst = self.gateway.instance_for(Principal("alice"))
        alice_key = alice_inst.split(":", 1)[1]
        mine = await self.raw_client(scope={"keys": [alice_key]})
        self.assertTrue((await mine.inspect(alice_inst)).found)
        listed = await mine.list_instances(template_id=AGENT)
        self.assertEqual([i.instance_id for i in listed], [alice_inst])
        other = await self.raw_client(scope={"key_prefix": "u-none-"})
        for probe in (
            lambda: other.inspect(alice_inst),
            lambda: other.events_since(alice_inst),
            lambda: other.instance_history(alice_inst),
            lambda: other.dispatch(alice_inst, "chat", "x"),
            lambda: other.cancel(alice_inst),
        ):
            with self.assertRaises(BorrilRpcError) as cm:
                await probe()
            self.assertEqual(cm.exception.code, OUT_OF_SCOPE_CODE)
        self.assertEqual(await other.list_instances(template_id=AGENT), [])

    async def test_acting_as_refuses_a_principal_with_control_characters(
        self,
    ) -> None:
        client = await self.raw_client()
        for bad in ("", "a\nb", "a\x00", "x" * 257, "a\x7f"):
            with self.assertRaises(ValueError):
                client.acting_as(bad)
        client.acting_as("alice é")

    async def test_g04_pending_approvals_can_be_listed_for_one_user(self) -> None:
        """G-04: instance.list filters by key, so one user's approvals list alone."""
        await self.send("alice", "pay")
        await self.send("bob", "pay")
        await self.wait_event("alice", "turn.suspended")
        await self.wait_event("bob", "turn.suspended")
        alice_key = self.gateway.instance_for(Principal("alice")).split(":", 1)[1]
        client = await self.raw_client()
        listed = await client.list_instances(
            template_id=AGENT, lifecycle="suspended", key=alice_key
        )
        self.assertEqual(
            [i.instance_id for i in listed],
            [self.gateway.instance_for(Principal("alice"))],
        )


class TestIdempotency(GatewayCase):
    async def test_replayed_send_returns_the_same_turn(self) -> None:
        first = await self.send("alice", "hello", "key-1")
        again = await self.send("alice", "hello", "key-1")
        self.assertEqual(first, again)
        other = await self.send("bob", "hello", "key-1")
        self.assertNotEqual(first, other)
        status, body = await self.http.call(
            "POST",
            "/v1/messages",
            "alice",
            {"text": "different", "idempotency_key": "key-1"},
        )
        self.assertEqual(status, 409, body)
        events = await self.wait_event("alice", "turn.completed")
        self.assertEqual(len([e for e in events if e["type"] == "turn.completed"]), 1)

    async def test_g09_idempotency_conflict_has_its_own_code(self) -> None:
        """G-09: a reused key names the conflict and the original turn."""
        client = await self.raw_client()
        first = await client.dispatch(f"{AGENT}:k", "chat", "a", idempotency_key="z")
        with self.assertRaises(BorrilRpcError) as cm:
            await client.dispatch(f"{AGENT}:k", "chat", "b", idempotency_key="z")
        self.assertEqual(cm.exception.code, IDEMPOTENCY_CONFLICT_CODE)
        self.assertEqual((cm.exception.data or {}).get("turn_id"), first)


class TestStreaming(GatewayCase):
    script: list[Any] = [[("slow", {})], "slow done"] + ["ok"] * 20

    async def test_g12_subscribing_mid_turn_returns_a_snapshot(self) -> None:
        """G-12: a subscription opened mid-turn learns the running turn and tool."""
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        reply = await client._rpc(
            "instance.subscribe", {"instance_id": inst, "after_seq": 0}
        )
        snapshot = reply["active_turn"]
        self.assertEqual(snapshot["tool"]["name"], "slow")
        self.assertIn("turn_id", snapshot)

    async def test_g12_stored_and_streamed_events_share_one_vocabulary(self) -> None:
        """G-12: events_since names a durable event as its notification does."""
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        self.gate.set()
        await self.wait_event("alice", "turn.completed")
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        [record] = (await client.events_since(inst)).events
        self.assertEqual(record.type, "turn.completed")
        self.assertIs(record.durable, True)

    async def test_turn_finishes_after_its_stream_client_is_dropped(self) -> None:
        stop = asyncio.Event()
        watch = asyncio.ensure_future(self.http.sse("alice", stop=stop))
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        stop.set()
        status, _ = await watch
        self.assertEqual(status, 200)
        self.gate.set()
        events = await self.wait_event("alice", "turn.completed")
        done = [e for e in events if e["type"] == "turn.completed"][0]
        self.assertEqual(done["data"]["output"], "slow done")

    async def test_cancel_stops_the_running_turn(self) -> None:
        turn = await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        status, body = await self.http.call("POST", "/v1/cancel", "alice")
        self.assertEqual((status, body), (200, {"cancelled": True, "turn_id": turn}))
        events = await self.wait_event("alice", "turn.failed")
        failed = [e for e in events if e["type"] == "turn.failed"][0]["data"]
        self.assertIn("cancel", json.dumps(failed).lower())
        status, body = await self.http.call("POST", "/v1/cancel", "bob")
        self.assertEqual(status, 200)

    async def test_g15_cancel_by_turn_id_says_whether_it_cancelled(self) -> None:
        """G-15: cancel names the turn and reports whether it stopped anything."""
        turn = await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        res = await client.cancel(inst, turn_id="not-this-turn")
        self.assertEqual(res.cancelled, False)
        res = await client.cancel(inst, turn_id=turn)
        self.assertEqual((res.cancelled, res.turn_id), (True, turn))
        await self.wait_event("alice", "turn.failed")
        res = await client.cancel(inst, turn_id=turn)
        self.assertEqual(res.cancelled, False)


class TestCursor(GatewayCase):
    async def test_reconnect_from_last_event_id_misses_no_durable_event(self) -> None:
        for i in range(3):
            await self.send("alice", f"m{i}")
        events = await self.wait_event("alice", "turn.completed", 3)
        stored = [e["seq"] for e in events]
        self.assertEqual(stored, [1, 2, 3])

        _, first = await self.http.sse(
            "alice", until=lambda f: any("id" in x for x in f)
        )
        last_id = [f["id"] for f in first if "id" in f][-1]
        self.assertEqual(last_id, "1")
        await self.send("alice", "m3")
        _, rest = await self.http.sse(
            "alice", last_event_id=last_id, until=has_terminal(3)
        )
        ids = [int(f["id"]) for f in rest if "id" in f]
        self.assertEqual(ids, [2, 3, 4])

    async def test_cursor_past_the_head(self) -> None:
        """G-06: the gateway refuses impossible and malformed cursors."""
        await self.send("alice", "m")
        await self.wait_event("alice", "turn.completed")
        status, body = await self.http.call("GET", "/v1/events?cursor=999", "alice")
        self.assertEqual((status, body["error"]), (409, "cursor_invalid"))
        status, _ = await self.http.sse("alice", last_event_id="999")
        self.assertEqual(status, 409)
        status, _ = await self.http.call("GET", "/v1/events?cursor=x", "alice")
        self.assertEqual(status, 400)

    async def test_g06_daemon_refuses_a_cursor_past_the_head(self) -> None:
        """G-06: events_since should say the cursor is invalid or expired."""
        await self.send("alice", "m")
        await self.wait_event("alice", "turn.completed")
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        with self.assertRaises(BorrilRpcError) as cm:
            await client.events_since(inst, after_seq=999)
        self.assertEqual(cm.exception.code, CURSOR_INVALID_CODE)
        self.assertEqual((cm.exception.data or {}).get("latest_seq"), 1)
        res = await client.events_since(inst, after_seq=1)
        self.assertEqual((res.events, res.latest_seq), ([], 1))

    async def test_g07_cursor_from_an_erased_session_is_detected(self) -> None:
        """G-07: sequence numbers restart after erasure, so an old cursor skips events."""
        await self.send("alice", "before")
        await self.wait_event("alice", "turn.completed")
        inst = self.gateway.instance_for(Principal("alice"))
        template, key = inst.split(":", 1)
        await self.host.client.instance_delete(template, key)
        for i in range(3):
            await self.send("alice", f"after{i}")
        await self.wait_event("alice", "turn.completed", 3)
        status, body = await self.http.call("GET", "/v1/events?cursor=1", "alice")
        self.assertEqual(status, 409, body)

    async def test_g07_daemon_keeps_seqs_monotonic_across_erasure(self) -> None:
        """G-07: a recreated session continues past its erased seqs, and the
        erased cursor is reported as expired."""
        await self.send("alice", "before")
        await self.wait_event("alice", "turn.completed")
        inst = self.gateway.instance_for(Principal("alice"))
        template, key = inst.split(":", 1)
        await self.host.client.instance_delete(template, key)
        await self.send("alice", "after")
        await self.wait_event("alice", "turn.completed")
        client = await self.raw_client()
        res = await client.events_since(inst, after_seq=0)
        self.assertGreater(res.events[0].event_seq, 1)
        self.assertEqual(res.oldest_seq, res.events[0].event_seq)
        with self.assertRaises(BorrilRpcError) as cm:
            await client.events_since(inst, after_seq=1)
        self.assertEqual(cm.exception.code, CURSOR_EXPIRED_CODE)


class TestApprovals(GatewayCase):
    script = [[("transfer", {"amount": 5})], "paid"] + ["ok"] * 20

    async def suspend_alice(self) -> str:
        await self.send("alice", "pay")
        await self.wait_event("alice", "turn.suspended")
        status, body = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(status, 200)
        [pending] = body["approvals"]
        self.assertEqual(pending["tool_name"], "transfer")
        self.assertEqual(pending["args"], {"amount": 5})
        return str(pending["interaction_id"])

    async def test_pending_approval_lifecycle_and_answerer(self) -> None:
        iid = await self.suspend_alice()
        _, bob = await self.http.call("GET", "/v1/approvals", "bob")
        self.assertEqual(bob["approvals"], [])
        status, body = await self.http.call(
            "POST", "/v1/approvals/approve_bogus", "alice", {"approve": True}
        )
        self.assertEqual((status, body["error"]), (409, "conflict"))
        status, body = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "alice", {"approve": "false"}
        )
        self.assertEqual(status, 400, body)

        status, record = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "alice", {"approve": True}
        )
        self.assertEqual(status, 200, record)
        self.assertEqual((record["interaction_id"], record["replayed"]), (iid, False))
        status, body = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "alice", {"approve": True}
        )
        self.assertEqual(status, 409, body)
        await self.wait_event("alice", "turn.completed")

    async def principal_answers(self) -> tuple[BorrilClient, str, str]:
        client = await self.raw_client(label="gateway")
        alice = self.as_principal(client, "alice")
        inst = self.gateway.instance_for(Principal("alice"))
        await alice.dispatch(inst, "chat", "pay")
        await self.wait_event("alice", "turn.suspended")
        state = (await client.inspect(inst)).instance
        assert state is not None and state.suspended_interaction is not None
        iid = str(state.suspended_interaction["interaction_id"])
        await alice.resume(inst, iid, ResumeDecision.approve())
        await self.wait_event("alice", "turn.completed")
        return client, inst, iid

    async def test_g01_events_name_the_principal_and_a_client_source(self) -> None:
        """G-01: live events carry the principal the request asserted, and a
        client connection's messages are sourced as a client, not the host."""
        watcher = await self.raw_client(role="observer")
        inst = self.gateway.instance_for(Principal("alice"))
        seen: list[WatchEvent] = []

        async def follow() -> None:
            async for ev in watcher.watch(inst):
                seen.append(ev)

        task = asyncio.ensure_future(follow())
        try:
            await self.principal_answers()
            for _ in range(100):
                answered = [e for e in seen if e.type == "interaction_answered"]
                if answered:
                    break
                await asyncio.sleep(0.05)
        finally:
            task.cancel()
        self.assertEqual(
            [(e.data["by"], e.data["principal"]) for e in answered],
            [("gateway", "alice")],
        )
        user = [e for e in seen if e.type == "user_message"]
        self.assertEqual(
            user[0].data["source"],
            {"by": "gateway", "kind": "client", "principal": "alice"},
        )

    async def test_g02_answer_is_durable_with_its_principal(self) -> None:
        """G-02: who answered is stored, in events_since and in history."""
        client, inst, iid = await self.principal_answers()
        events = (await client.events_since(inst)).events
        answered = [e for e in events if e.type == "interaction.answered"]
        self.assertEqual(len(answered), 1)
        self.assertEqual(answered[0].data["interaction_id"], iid)
        self.assertEqual(answered[0].data["principal"], "alice")
        self.assertEqual(answered[0].data["approved"], True)
        hist = await client.instance_history(inst)
        results = [e for e in hist.entries if "ToolResult" in e["kind"]]
        self.assertEqual(results[0]["principal"], "alice")
        users = [e for e in hist.entries if "UserInput" in e["kind"]]
        self.assertEqual(users[0]["principal"], "alice")

    async def test_g05_answer_failures_have_distinct_codes(self) -> None:
        """G-05: unknown or wrong-session answers differ from already-answered."""
        iid = await self.suspend_alice()
        client = await self.raw_client()
        alice = self.as_principal(client, "alice")
        inst = self.gateway.instance_for(Principal("alice"))
        for target, interaction in ((inst, "approve_bogus"), (f"{AGENT}:other", iid)):
            with self.assertRaises(BorrilRpcError) as cm:
                await client.resume(target, interaction, ResumeDecision.approve())
            self.assertEqual(cm.exception.code, INTERACTION_NOT_PENDING_CODE)
        first = await alice.resume(inst, iid, ResumeDecision.approve())
        with self.assertRaises(BorrilRpcError) as cm:
            await client.resume(inst, iid, ResumeDecision.approve())
        self.assertEqual(cm.exception.code, ALREADY_ANSWERED_CODE)
        data = cm.exception.data or {}
        self.assertEqual(
            (data.get("principal"), data.get("approved"), data.get("turn_id")),
            ("alice", True, first.turn_id),
        )

    async def test_g18_retried_answer_with_the_same_key_is_applied_once(self) -> None:
        """G-18: a resume retried with its idempotency key replays the result."""
        iid = await self.suspend_alice()
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        first = await client.resume(
            inst, iid, ResumeDecision.approve(), idempotency_key="answer-1"
        )
        again = await client.resume(
            inst, iid, ResumeDecision.approve(), idempotency_key="answer-1"
        )
        self.assertEqual(first.turn_id, again.turn_id)
        self.assertIs(again.replayed, True)
        await self.wait_event("alice", "turn.completed")
        events = (await client.events_since(inst)).events
        self.assertEqual(
            len([e for e in events if e.type == "interaction.answered"]), 1
        )
        with self.assertRaises(BorrilRpcError) as cm:
            await client.resume(
                inst, iid, ResumeDecision.approve(), idempotency_key="answer-2"
            )
        self.assertEqual(cm.exception.code, ALREADY_ANSWERED_CODE)


class TestRestart(GatewayCase):
    script = [[("transfer", {"amount": 9})], "paid after restart"]

    async def restart_daemon(self) -> None:
        await self.daemon.stop()
        await self.daemon.start()
        for _ in range(60):
            try:
                if (await self.host.client.registry_list(include=["templates"]))[
                    "templates"
                ]:
                    return
            except Exception:
                pass
            await asyncio.sleep(0.05)
        try:
            await asyncio.wait_for(self.host.__aexit__(None, None, None), 5)
        except Exception:
            pass
        self.host = self.make_host()
        await self.host.__aenter__()

    async def test_suspended_turn_survives_a_daemon_restart(self) -> None:
        await self.send("alice", "pay")
        await self.wait_event("alice", "turn.suspended")
        await self.restart_daemon()
        status, body = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(status, 200, body)
        [pending] = body["approvals"]
        status, _ = await self.http.call(
            "POST",
            f"/v1/approvals/{pending['interaction_id']}",
            "alice",
            {"approve": True},
        )
        self.assertEqual(status, 200)
        events = await self.wait_event("alice", "turn.suspended", 2)
        second = [e for e in events if e["type"] == "turn.suspended"][1]
        status, _ = await self.http.call(
            "POST",
            f"/v1/approvals/{second['data']['interaction']['interaction_id']}",
            "alice",
            {"approve": True},
        )
        self.assertEqual(status, 200)
        events = await self.wait_event("alice", "turn.completed")
        done = [e for e in events if e["type"] == "turn.completed"][0]
        self.assertEqual(done["data"]["output"], "paid after restart")
        client = await self.raw_client()
        hist = await client.instance_history(
            self.gateway.instance_for(Principal("alice"))
        )
        results = [
            e["kind"]["ToolResult"]["content"]
            for e in hist.entries
            if "ToolResult" in e["kind"]
        ]
        self.assertEqual(results, [{"moved": 9}, {"moved": 9}])

    async def test_g08_a_dead_connection_raises_a_typed_error(self) -> None:
        """G-08: without auto_reconnect a lost connection is BorrilConnectionLost."""
        client = await self.raw_client(auto_reconnect=False)
        await client.inspect(f"{AGENT}:x")
        await self.restart_daemon()
        with self.assertRaises(BorrilConnectionLost):
            await client.inspect(f"{AGENT}:x")

    async def test_g08_idle_client_connection_reconnects_itself(self) -> None:
        """G-08: an idle client connection reconnects on its next request."""
        client = await self.raw_client(auto_reconnect=True)
        await client.inspect(f"{AGENT}:x")
        await self.restart_daemon()
        await client.inspect(f"{AGENT}:x")


class TestOverload(GatewayCase):
    script = ["ok"] * 1200

    async def test_gateway_reports_overload(self) -> None:
        self.gateway._client._rpc_sem = None
        self.gateway._client._max_overload_retries = 0
        sends = await asyncio.gather(
            *[self.gateway.send(Principal(f"p{i}"), "hi", f"k{i}") for i in range(400)],
            return_exceptions=True,
        )
        self.assertTrue(any(isinstance(r, Overloaded) for r in sends))
        self.assertFalse(
            [
                r
                for r in sends
                if isinstance(r, BaseException) and not isinstance(r, Overloaded)
            ]
        )

    async def test_g10_overload_has_its_own_retryable_error(self) -> None:
        """G-10: overload should carry a distinct code or retry data."""
        client = await self.raw_client()
        client._rpc_sem = None
        client._max_overload_retries = 0
        results = await asyncio.gather(
            *[client.dispatch(f"{AGENT}:o{i}", "chat", "hi") for i in range(400)],
            return_exceptions=True,
        )
        errors = [r for r in results if isinstance(r, BaseException)]
        self.assertTrue(errors)
        for err in errors:
            assert isinstance(err, BorrilRpcError)
            self.assertEqual(err.code, OVERLOADED_CODE)
            self.assertGreater((err.data or {}).get("retry_after_ms", 0), 0)


@unittest.skipUnless(BORRILD_BIN.is_file(), "build borrild: cargo build --bin borrild")
class TestConfiguredOverload(unittest.IsolatedAsyncioTestCase):
    async def test_g10_the_in_flight_limit_is_configurable(self) -> None:
        """G-10: the daemon's per-connection limit comes from its flag."""
        daemon = Daemon("--max-inflight-requests", "2")
        self.addCleanup(daemon.cleanup)
        self.addAsyncCleanup(daemon.stop)
        await daemon.start()
        client = BorrilClient(socket=str(daemon.sock), role="client")
        await client.connect()
        self.addAsyncCleanup(client.close)
        stats = await client.daemon_stats()
        self.assertEqual(stats["max_inflight_requests"], 2)


class TestFanout(GatewayCase):
    async def collect(
        self, client: BorrilClient, inst: str, after_seq: int, dispatch: Any
    ) -> list[tuple[str, int, bool]]:
        seen: list[tuple[str, int, bool]] = []
        synced = asyncio.Event()
        done = asyncio.Event()

        async def follow() -> None:
            async for ev in client.subscribe_stream(
                inst, after_seq=after_seq, idle_timeout=None
            ):
                if not synced.is_set():
                    synced.set()
                    continue
                seen.append((ev.type, ev.event_seq, "stream_id" in ev.data))
                if [k for k, _, _ in seen].count("turn.completed") >= 2:
                    done.set()

        task = asyncio.ensure_future(follow())
        try:
            await asyncio.wait_for(synced.wait(), 10)
            await dispatch()
            await asyncio.wait_for(done.wait(), 3)
        except asyncio.TimeoutError:
            pass
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
        return seen

    async def test_g16_a_default_dispatch_reaches_each_subscriber_once(
        self,
    ) -> None:
        """G-16/G-11: a dispatch without a stream does not fan its turn out
        again, so a subscriber sees each event once, in seq order."""
        client = await self.raw_client()
        inst = f"{AGENT}:fan"
        await client.wait_turn(inst, await client.dispatch(inst, "chat", "a"))
        seen = await self.collect(
            client, inst, 0, lambda: client.dispatch(inst, "chat", "b")
        )
        self.assertEqual([s[0] for s in seen].count("turn.started"), 1)
        self.assertEqual([s[0] for s in seen].count("turn.completed"), 1)
        self.assertTrue(all(s[2] for s in seen))
        durable = [s[1] for s in seen if s[0] == "turn.completed"]
        self.assertEqual(durable, sorted(set(durable)))

    async def test_g17_live_events_are_marked_not_durable(self) -> None:
        """G-17: only stored events carry an event_seq, and every event says
        whether it is durable."""
        client = await self.raw_client()
        inst = f"{AGENT}:seq"
        for text in ("a", "b"):
            await client.wait_turn(inst, await client.dispatch(inst, "chat", text))
        events: list[Any] = []
        stream = client.subscribe_stream(inst, after_seq=1, idle_timeout=None)

        async def follow() -> None:
            async for ev in stream:
                events.append(ev)
                if ev.type == "turn.completed" and len(events) > 1:
                    return

        task = asyncio.ensure_future(follow())
        await asyncio.sleep(0.3)
        await client.dispatch(inst, "chat", "c")
        await asyncio.wait_for(task, 5)
        for ev in events:
            durable = ev.data.get("durable")
            self.assertIn(durable, (True, False))
            if durable:
                self.assertIsNotNone(ev.event_seq)
            else:
                self.assertIsNone(ev.event_seq)
        self.assertIn(False, [ev.data.get("durable") for ev in events])


class TestRoles(GatewayCase):
    async def test_what_a_client_and_an_observer_may_call(self) -> None:
        inst = f"{AGENT}:roles"
        client = await self.raw_client("client")
        observer = await self.raw_client("observer")
        await client.dispatch(inst, "chat", "hi")
        await client.wait_turn(inst, (await client.dispatch(inst, "chat", "again")))
        probes = {
            "inspect": lambda c: c.inspect(inst),
            "list": lambda c: c.list_instances(),
            "history": lambda c: c.instance_history(inst),
            "events_since": lambda c: c.events_since(inst),
            "steer": lambda c: c.steer(inst, "x"),
            "cancel": lambda c: c.cancel(inst),
            "dispatch": lambda c: c.dispatch(inst, "chat", "x"),
            "instance_delete": lambda c: c.instance_delete(AGENT, "roles"),
            "daemon_stats": lambda c: c.daemon_stats(),
        }
        self.maxDiff = None
        outcome: dict[str, dict[str, Any]] = {}
        for role, conn in (("client", client), ("observer", observer)):
            for name, probe in probes.items():
                try:
                    await probe(conn)
                    outcome.setdefault(name, {})[role] = "ok"
                except BorrilRpcError as exc:
                    refused = f"is not permitted on a '{role}' connection"
                    self.assertIn(refused, exc.message)
                    outcome.setdefault(name, {})[role] = exc.code
        self.assertEqual(
            outcome,
            {
                "inspect": {"client": "ok", "observer": "ok"},
                "list": {"client": "ok", "observer": "ok"},
                "history": {"client": "ok", "observer": "ok"},
                "events_since": {"client": "ok", "observer": "ok"},
                "steer": {"client": "ok", "observer": ROLE_FORBIDDEN_CODE},
                "cancel": {"client": "ok", "observer": ROLE_FORBIDDEN_CODE},
                "dispatch": {"client": "ok", "observer": ROLE_FORBIDDEN_CODE},
                "instance_delete": {
                    "client": ROLE_FORBIDDEN_CODE,
                    "observer": ROLE_FORBIDDEN_CODE,
                },
                "daemon_stats": {"client": "ok", "observer": "ok"},
            },
        )
        self.assertTrue((await client.inspect(inst)).found)


class TestSdkSurface(GatewayCase):
    async def test_g13_inspect_returns_a_typed_result(self) -> None:
        """G-13: inspect returns InstanceInspection, not a dict."""
        from borril import InstanceInspection

        client = await self.raw_client()
        await client.wait_turn(
            f"{AGENT}:t", await client.dispatch(f"{AGENT}:t", "chat", "hi")
        )
        inspected = await client.inspect(f"{AGENT}:t")
        self.assertIsInstance(inspected, InstanceInspection)
        self.assertEqual(inspected.pending_messages, 0)
        self.assertIsNone(inspected.blocked)
        stats = await client.daemon_stats()
        self.assertTrue(stats["ready"], stats)
        self.assertEqual(stats["recovery"], {"blocked_sessions": 0, "blocked": []})

    def test_an_inspection_says_why_stored_messages_wait(self) -> None:
        from borril import Blocked, InstanceInspection

        waiting = InstanceInspection.from_wire(
            {
                "found": False,
                "instance": None,
                "pending_messages": 3,
                "blocked": {
                    "reason": "tools_missing",
                    "missing": ["lookup"],
                    "detail": "no lookup",
                },
            }
        )
        self.assertEqual(waiting.pending_messages, 3)
        self.assertEqual(
            waiting.blocked, Blocked("tools_missing", ("lookup",), "no lookup")
        )

    async def test_g14_connect_uds_takes_a_label_and_a_reconnect_budget(
        self,
    ) -> None:
        """G-14: the documented factory builds a labelled client connection."""
        client = BorrilClient.connect_uds(
            self.daemon.sock,
            role="client",
            label="gateway",
            max_reconnect_attempts=50,
            reconnect_timeout=30.0,
        )
        await client.connect()
        self.addAsyncCleanup(client.close)

    async def test_colon_agent_names_are_refused(self) -> None:
        """Colon ban: an agent name with a colon is refused before it reaches the wire."""
        with self.assertRaises(ValueError):
            Agent(
                name="shop:pro",
                model="scripted/m",
                provider=ProviderSpec.scripted("scripted", ["ok"]),
                socket=self.daemon.sock,
            )


if __name__ == "__main__":
    unittest.main()
