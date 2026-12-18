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
    BorrilRpcError,
    Permission,
    ProviderSpec,
    ResumeDecision,
    ToolContext,
    tool,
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
    def __init__(self) -> None:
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


class TestAuthentication(unittest.IsolatedAsyncioTestCase):
    async def test_every_route_refuses_an_unauthenticated_request(self) -> None:
        gateway = Gateway("/nonexistent.sock", agent=AGENT)
        routes = [
            ("POST", "/v1/messages"),
            ("GET", "/v1/events"),
            ("GET", "/v1/events/stream"),
            ("GET", "/v1/approvals"),
            ("POST", "/v1/approvals/x"),
            ("GET", "/v1/answers"),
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
    script = [[("transfer", {"amount": 5})], "done"] + ["ok"] * 20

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
        await self.wait_event("alice", "TurnSuspended")
        alice = Principal("alice")
        self.assertNotIn("alice", self.gateway.instance_for(alice))
        self.assertNotEqual(
            self.gateway.instance_for(alice),
            self.gateway.instance_for(Principal("bob")),
        )
        client = await self.raw_client()
        self.assertFalse((await client.inspect(f"{AGENT}:bob"))["found"])

        _, pend = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(len(pend["approvals"]), 1)
        iid = pend["approvals"][0]["interaction_id"]

        for path in ("/v1/approvals", "/v1/events", "/v1/answers"):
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

    async def test_a_client_connection_reads_every_users_session(self) -> None:
        """G-03: the gateway alone stands between users; the client role sees all."""
        await self.send("alice", "pay")
        await self.wait_event("alice", "TurnSuspended")
        alice_inst = self.gateway.instance_for(Principal("alice"))
        client = await self.raw_client()
        listed = await client.list_instances(template_id=AGENT, lifecycle="suspended")
        [entry] = [i for i in listed if i["instance_id"] == alice_inst]
        self.assertEqual(
            entry["suspended_interaction"]["payload"]["args"], {"amount": 5}
        )
        hist = await client.instance_history(alice_inst)
        self.assertGreater(len(hist["entries"]), 0)

    @unittest.expectedFailure
    async def test_g04_pending_approvals_can_be_listed_for_one_user(self) -> None:
        """G-04: no daemon query lists one key's pending interactions."""
        client = await self.raw_client()
        await client.list_instances(  # type: ignore[call-arg]
            template_id=AGENT, lifecycle="suspended", key="alice"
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
        events = await self.wait_event("alice", "TurnFinished")
        self.assertEqual(len([e for e in events if e["type"] == "TurnFinished"]), 1)

    async def test_g09_idempotency_conflict_is_a_generic_store_error(self) -> None:
        """G-09: a reused key is reported only as -32002 'store error' text."""
        client = await self.raw_client()
        await client.dispatch(f"{AGENT}:k", "chat", "a", idempotency_key="z")
        with self.assertRaises(BorrilRpcError) as cm:
            await client.dispatch(f"{AGENT}:k", "chat", "b", idempotency_key="z")
        self.assertEqual(cm.exception.code, -32002)
        self.assertIn("store error", cm.exception.message)
        self.assertIsNone(cm.exception.data)


class TestStreaming(GatewayCase):
    script = [[("slow", {})], "slow done"] + ["ok"] * 20

    async def test_g12_live_state_of_a_running_turn_is_not_replayed(self) -> None:
        """G-12: a stream opened mid-turn never sees what happened before it."""
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        late = asyncio.ensure_future(self.http.sse("alice", until=has_terminal(1)))
        await asyncio.sleep(0.2)
        self.gate.set()
        status, frames = await late
        kinds = [f.get("event") for f in frames]
        self.assertEqual(status, 200)
        self.assertNotIn("tool.started", kinds)
        self.assertNotIn("turn.started", kinds)
        self.assertEqual(kinds[-1], "turn.completed")
        self.assertEqual(frames[-1]["id"], "1")

    async def test_turn_finishes_after_its_stream_client_is_dropped(self) -> None:
        stop = asyncio.Event()
        watch = asyncio.ensure_future(self.http.sse("alice", stop=stop))
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        stop.set()
        status, _ = await watch
        self.assertEqual(status, 200)
        self.gate.set()
        events = await self.wait_event("alice", "TurnFinished")
        done = [e for e in events if e["type"] == "TurnFinished"][0]
        self.assertEqual(done["data"]["outcome"]["Completed"]["output"], "slow done")

    async def test_cancel_stops_the_running_turn(self) -> None:
        await self.send("alice", "go")
        await asyncio.wait_for(self.entered.wait(), 10)
        status, body = await self.http.call("POST", "/v1/cancel", "alice")
        self.assertEqual((status, body), (200, {"status": "cancelling"}))
        events = await self.wait_event("alice", "TurnFinished")
        outcome = [e for e in events if e["type"] == "TurnFinished"][0]["data"][
            "outcome"
        ]
        self.assertIn("Cancelled", json.dumps(outcome))
        status, body = await self.http.call("POST", "/v1/cancel", "bob")
        self.assertEqual(status, 200)


class TestCursor(GatewayCase):
    async def test_reconnect_from_last_event_id_misses_no_durable_event(self) -> None:
        for i in range(3):
            await self.send("alice", f"m{i}")
        events = await self.wait_event("alice", "TurnFinished", 3)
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
        """G-06: the daemon echoes an impossible cursor; only the gateway refuses it."""
        await self.send("alice", "m")
        await self.wait_event("alice", "TurnFinished")
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        res = await client.events_since(inst, after_seq=999)
        self.assertEqual(res, {"events": [], "latest_seq": 999})
        status, body = await self.http.call("GET", "/v1/events?cursor=999", "alice")
        self.assertEqual((status, body["error"]), (409, "cursor_invalid"))
        status, _ = await self.http.sse("alice", last_event_id="999")
        self.assertEqual(status, 409)
        status, _ = await self.http.call("GET", "/v1/events?cursor=x", "alice")
        self.assertEqual(status, 400)

    @unittest.expectedFailure
    async def test_g06_daemon_refuses_a_cursor_past_the_head(self) -> None:
        """G-06: events_since should say the cursor is invalid or expired."""
        await self.send("alice", "m")
        await self.wait_event("alice", "TurnFinished")
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        with self.assertRaises(BorrilRpcError):
            await client.events_since(inst, after_seq=999)

    @unittest.expectedFailure
    async def test_g07_cursor_from_an_erased_session_is_detected(self) -> None:
        """G-07: sequence numbers restart after erasure, so an old cursor skips events."""
        await self.send("alice", "before")
        await self.wait_event("alice", "TurnFinished")
        inst = self.gateway.instance_for(Principal("alice"))
        template, key = inst.split(":", 1)
        await self.host.client.instance_delete(template, key)
        for i in range(3):
            await self.send("alice", f"after{i}")
        await self.wait_event("alice", "TurnFinished", 3)
        status, body = await self.http.call("GET", "/v1/events?cursor=1", "alice")
        self.assertEqual(status, 409, body)


class TestApprovals(GatewayCase):
    script = [[("transfer", {"amount": 5})], "paid"] + ["ok"] * 20

    async def suspend_alice(self) -> str:
        await self.send("alice", "pay")
        await self.wait_event("alice", "TurnSuspended")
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

        status, record = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "alice", {"approve": True}
        )
        self.assertEqual(status, 200, record)
        self.assertEqual(record["answered_by"], "alice")
        status, body = await self.http.call(
            "POST", f"/v1/approvals/{iid}", "alice", {"approve": True}
        )
        self.assertEqual(status, 409, body)
        await self.wait_event("alice", "TurnFinished")
        _, answers = await self.http.call("GET", "/v1/answers", "alice")
        self.assertEqual(
            [(a["interaction_id"], a["answered_by"]) for a in answers["answers"]],
            [(iid, "alice")],
        )

    async def test_g01_daemon_records_the_connection_label_as_answerer(self) -> None:
        """G-01: the daemon names the gateway connection, not the end user."""
        watcher = await self.raw_client(role="observer")
        inst = self.gateway.instance_for(Principal("alice"))
        seen: list[dict[str, Any]] = []

        async def follow() -> None:
            async for ev in watcher.watch(inst):
                seen.append(ev)

        task = asyncio.ensure_future(follow())
        try:
            iid = await self.suspend_alice()
            await self.http.call(
                "POST", f"/v1/approvals/{iid}", "alice", {"approve": True}
            )
            await self.wait_event("alice", "TurnFinished")
            for _ in range(100):
                answered = [e for e in seen if e.get("type") == "interaction_answered"]
                if answered:
                    break
                await asyncio.sleep(0.05)
        finally:
            task.cancel()
        self.assertEqual([e["by"] for e in answered], ["gateway"])
        user = [e for e in seen if e.get("type") == "user_message"]
        self.assertEqual(user[0]["source"], {"by": "gateway", "kind": "host"})

    @unittest.expectedFailure
    async def test_g01_answerer_is_durable_and_names_the_end_user(self) -> None:
        """G-01/G-02: no stored record of who answered survives a reconnect."""
        iid = await self.suspend_alice()
        await self.http.call("POST", f"/v1/approvals/{iid}", "alice", {"approve": True})
        await self.wait_event("alice", "TurnFinished")
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        stored = json.dumps(await client.events_since(inst)) + json.dumps(
            await client.instance_history(inst)
        )
        self.assertIn('"alice"', stored)

    async def test_g05_stale_and_duplicate_answers_share_one_error_code(self) -> None:
        """G-05: stale, duplicate and wrong-session answers are all -32002 text."""
        iid = await self.suspend_alice()
        client = await self.raw_client()
        inst = self.gateway.instance_for(Principal("alice"))
        codes = []
        for target, interaction in ((inst, "approve_bogus"), (f"{AGENT}:other", iid)):
            with self.assertRaises(BorrilRpcError) as cm:
                await client.resume(target, interaction, ResumeDecision.approve())
            codes.append((cm.exception.code, cm.exception.data))
        await client.resume(inst, iid, ResumeDecision.approve())
        with self.assertRaises(BorrilRpcError) as cm:
            await client.resume(inst, iid, ResumeDecision.approve())
        codes.append((cm.exception.code, cm.exception.data))
        self.assertEqual(codes, [(-32002, None)] * 3)
        self.assertIn("is not suspended on interaction", cm.exception.message)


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
        await self.wait_event("alice", "TurnSuspended")
        await self.restart_daemon()
        status, body = await self.http.call("GET", "/v1/approvals", "alice")
        self.assertEqual(status, 200, body)
        self.assertGreaterEqual(self.gateway.reconnects, 1)
        [pending] = body["approvals"]
        status, _ = await self.http.call(
            "POST",
            f"/v1/approvals/{pending['interaction_id']}",
            "alice",
            {"approve": True},
        )
        self.assertEqual(status, 200)
        events = await self.wait_event("alice", "TurnSuspended", 2)
        second = [e for e in events if e["type"] == "TurnSuspended"][1]
        status, _ = await self.http.call(
            "POST",
            f"/v1/approvals/{second['data']['interaction']['interaction_id']}",
            "alice",
            {"approve": True},
        )
        self.assertEqual(status, 200)
        events = await self.wait_event("alice", "TurnFinished")
        done = [e for e in events if e["type"] == "TurnFinished"][0]
        self.assertEqual(
            done["data"]["outcome"]["Completed"]["output"], "paid after restart"
        )
        client = await self.raw_client()
        hist = await client.instance_history(
            self.gateway.instance_for(Principal("alice"))
        )
        results = [
            e["kind"]["ToolResult"]["content"]
            for e in hist["entries"]
            if "ToolResult" in e["kind"]
        ]
        self.assertEqual(results, [{"moved": 9}, {"moved": 9}])

    async def test_g08_idle_client_connection_is_dead_after_a_restart(self) -> None:
        """G-08: an idle client-role connection does not reconnect by itself."""
        client = await self.raw_client(auto_reconnect=True)
        await client.inspect(f"{AGENT}:x")
        await self.restart_daemon()
        with self.assertRaises((ConnectionError, OSError)):
            await client.inspect(f"{AGENT}:x")
        await client.connect()
        self.assertFalse((await client.inspect(f"{AGENT}:x"))["found"])

    @unittest.expectedFailure
    async def test_g08_idle_client_connection_reconnects_itself(self) -> None:
        """G-08: expected to recover like a host connection does since #53."""
        client = await self.raw_client(auto_reconnect=True)
        await client.inspect(f"{AGENT}:x")
        await self.restart_daemon()
        await client.inspect(f"{AGENT}:x")


class TestOverload(GatewayCase):
    script = ["ok"] * 1200

    async def test_g10_overload_is_a_generic_internal_error(self) -> None:
        """G-10: a full request queue answers -32603 like any internal failure."""
        client = await self.raw_client()
        results = await asyncio.gather(
            *[client.dispatch(f"{AGENT}:o{i}", "chat", "hi") for i in range(400)],
            return_exceptions=True,
        )
        errors = [r for r in results if isinstance(r, BaseException)]
        self.assertGreater(len(errors), 0)
        for err in errors:
            self.assertIsInstance(err, BorrilRpcError)
            assert isinstance(err, BorrilRpcError)
            self.assertEqual((err.code, err.data), (-32603, None))
            self.assertIn("too many requests waiting", err.message)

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

    @unittest.expectedFailure
    async def test_g10_overload_has_its_own_retryable_error(self) -> None:
        """G-10: overload should carry a distinct code or retry data."""
        client = await self.raw_client()
        results = await asyncio.gather(
            *[client.dispatch(f"{AGENT}:o{i}", "chat", "hi") for i in range(400)],
            return_exceptions=True,
        )
        errors = [r for r in results if isinstance(r, BorrilRpcError)]
        self.assertTrue(errors)
        self.assertNotEqual(errors[0].code, -32603)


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

    async def test_g16_dispatch_streams_its_turn_to_every_subscriber_again(
        self,
    ) -> None:
        """G-16: a default dispatch fans its turn out untargeted, so a subscriber
        on the same connection gets each live event twice."""
        client = await self.raw_client()
        inst = f"{AGENT}:fan"
        await client.wait_turn(inst, await client.dispatch(inst, "chat", "a"))
        seen = await self.collect(
            client, inst, 0, lambda: client.dispatch(inst, "chat", "b")
        )
        completed = [s for s in seen if s[0] == "turn.completed"]
        self.assertEqual(sorted(s[2] for s in completed), [False, True])
        started = [s for s in seen if s[0] == "turn.started"]
        self.assertEqual(len(started), 2)

    async def test_g17_live_events_carry_a_durable_looking_seq(self) -> None:
        """G-17: a live event's event_seq repeats a stored event's seq."""
        client = await self.raw_client()
        inst = f"{AGENT}:seq"
        for text in ("a", "b"):
            await client.wait_turn(inst, await client.dispatch(inst, "chat", text))
        seen = await self.collect(
            client,
            inst,
            1,
            lambda: client.dispatch(inst, "chat", "c", stream_id="unrouted"),
        )
        started = [s for s in seen if s[0] == "turn.started"]
        self.assertEqual(started, [("turn.started", 2, True)])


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
                "steer": {"client": "ok", "observer": -32002},
                "cancel": {"client": "ok", "observer": -32002},
                "dispatch": {"client": "ok", "observer": -32002},
                "instance_delete": {"client": -32002, "observer": -32002},
                "daemon_stats": {"client": "ok", "observer": "ok"},
            },
        )
        self.assertTrue((await client.inspect(inst))["found"])


if __name__ == "__main__":
    unittest.main()
