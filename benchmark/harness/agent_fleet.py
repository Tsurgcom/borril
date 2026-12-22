"""Runs a fleet of other coding agents on the workload of `fleet_host`, for `fleet.py`.

`codex`, `opencode`, `pi` and `fx` start one command-line process per turn and agent, resuming the
agent's own session, with no isolation. `codex-microvm` gives every agent its own microsandbox
VM with Codex inside. `codex-server` shares one `codex app-server` between all agents, also
with no isolation between them. `eve` shares one self-hosted
`eve start` server the same way.

    python3 benchmark/harness/fleet.py --host 0.0.0.0 -- \\
        python3 benchmark/harness/agent_fleet.py codex-microvm --agents 8 --dir {dir}
"""

import argparse
import asyncio
import collections
import itertools
import json
import os
import shutil
import socket
import time
from collections.abc import Iterator
from pathlib import Path

FILL_MESSAGE = "Write 25000 tokens of notes."
MESSAGE = "Add the notes file, list the open todos in it and check the total."
CONFIG = """model = "gpt-5.3-codex"
model_provider = "sim"
approval_policy = "never"
sandbox_mode = "danger-full-access"
check_for_update_on_startup = false
[analytics]
enabled = false
[model_providers.sim]
name = "sim"
base_url = "http://127.0.0.1:%d/v1"
wire_api = "responses"
env_key = "SIM_KEY"
"""


OUTPUT_TOKENS = 128_000
CODEX_LONG_MODEL = "gpt-6.2-sol"
CODEX_LONG_WINDOW = 872_000


def codex_config(port: int, window: int) -> str:
    if not window:
        return CONFIG % port
    window = min(window, CODEX_LONG_WINDOW)
    limit = window - OUTPUT_TOKENS
    sizes = (
        f"model_context_window = {window}\nmodel_auto_compact_token_limit = {limit}\n"
    )
    return sizes + (CONFIG % port).replace("gpt-5.3-codex", CODEX_LONG_MODEL)


def pi_models(port: int, window: int) -> str:
    provider: dict[str, object] = {"baseUrl": f"http://127.0.0.1:{port}/v1"}
    if window:
        provider["modelOverrides"] = {"gpt-5.5": {"contextWindow": window}}
    return json.dumps({"providers": {"openai": provider}})


def opencode_config(port: int, window: int) -> str:
    options = {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "x"}
    provider: dict[str, object] = {"options": options}
    if window:
        limit = {"context": window, "input": window - OUTPUT_TOKENS}
        limit["output"] = OUTPUT_TOKENS
        provider["models"] = {"gpt-5.5": {"limit": limit}}
    return json.dumps(
        {"autoupdate": False, "share": "disabled", "provider": {"openai": provider}}
    )


def fx_settings(port: int, window: int) -> str:
    sizes = {"context_window": window or 1_050_000, "max_output_tokens": OUTPUT_TOKENS}
    connection = {
        "protocol": "openai-responses",
        "base_url": f"http://127.0.0.1:{port}/v1",
        "auth": {"type": "bearer", "env": "SIM_KEY"},
        "model_metadata": {"gpt-5.5": {**sizes, "supports_tool_use": True}},
    }
    return json.dumps(
        {
            "provider": "sim",
            "providers": {"sim": connection},
            "models": {"sim": "gpt-5.5"},
        }
    )


class Http:
    """A minimal HTTP client, so that the driver stays small next to what it measures."""

    def __init__(self, port: int) -> None:
        self.port = port

    async def open(
        self, method: str, path: str, body: object = None
    ) -> tuple[int, asyncio.StreamReader, asyncio.StreamWriter]:
        reader, writer = await asyncio.open_connection(
            "127.0.0.1", self.port, limit=1 << 26
        )
        data = b"" if body is None else json.dumps(body).encode()
        head = f"{method} {path} HTTP/1.0\r\nhost: 127.0.0.1:{self.port}\r\n"
        head += f"content-type: application/json\r\ncontent-length: {len(data)}\r\n\r\n"
        writer.write(head.encode() + data)
        await writer.drain()
        status = int((await reader.readline()).split()[1])
        while (await reader.readline()).strip():
            pass
        return status, reader, writer

    async def call(self, method: str, path: str, body: object = None) -> dict[str, str]:
        status, reader, writer = await self.open(method, path, body)
        raw = await reader.read()
        writer.close()
        if status >= 300:
            raise RuntimeError(f"{status}: {raw[:200].decode(errors='replace')}")
        reply: dict[str, str] = json.loads(raw)
        return reply


class Fleet:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.dir = Path(args.dir)
        self.latencies: list[float] = []
        self.failures: collections.Counter[str] = collections.Counter()
        self.create_ms: list[float] = []

    def env(self, n: int) -> dict[str, str]:
        home = self.dir / f"home-{n}"
        home.mkdir(exist_ok=True)
        port, window = self.args.port, self.args.window
        (home / "config.toml").write_text(codex_config(port, window))
        (home / "models.json").write_text(pi_models(port, window))
        fx = home / ".fx/settings.json"
        fx.parent.mkdir(exist_ok=True)
        fx.write_text(fx_settings(port, window))
        opencode = home / ".config/opencode/opencode.json"
        opencode.parent.mkdir(parents=True, exist_ok=True)
        opencode.write_text(opencode_config(port, window))
        return {
            "PATH": "/usr/bin",
            "HOME": str(home),
            "CODEX_HOME": str(home),
            "SIM_KEY": "x",
            "OPENAI_API_KEY": "x",
            "PI_CODING_AGENT_DIR": str(home),
            "PI_OFFLINE": "1",
            "OPENCODE_DISABLE_AUTOUPDATE": "1",
            "OPENCODE_DISABLE_MODELS_FETCH": "1",
        }

    def message(self, turn: int) -> str:
        return FILL_MESSAGE if turn < self.args.fill_turns else MESSAGE

    def turn_command(self, turn: int) -> list[str]:
        message = self.message(turn)
        resume = ["-c"] if turn else []
        model = "openai/gpt-5.5"
        match self.args.mode:
            case "pi":
                return ["/usr/bin/pi", "-p", *resume, "--model", model, message]
            case "fx":
                command = [self.args.fx, "ask", "--full-access", "--quiet"]
                return [*command, *(["--resume", "last"] if turn else []), message]
            case "opencode":
                run = ["/usr/bin/opencode", "run", "--standalone", "--auto"]
                return [*run, *resume, "-m", model, message]
            case _:
                return [self.args.codex, *self.exec_command(turn)]

    async def run(
        self, *command: str, env: dict[str, str] | None = None, cwd: Path | None = None
    ) -> tuple[int, str]:
        proc = await asyncio.create_subprocess_exec(
            *command,
            env=env,
            cwd=cwd,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )
        out, _ = await proc.communicate()
        return proc.returncode or 0, out.decode(errors="replace")[-300:]

    def exec_command(self, turn: int) -> list[str]:
        resume = ["resume", "--last"] if turn else []
        return ["exec", "--skip-git-repo-check", *resume, self.message(turn)]

    async def record(
        self, agent: int, turn: int, sent: float, code: int, tail: str
    ) -> None:
        now = time.monotonic()
        fill = turn < self.args.fill_turns
        if self.args.turns_log:
            ended_ms = time.time() * 1000
            line = {
                "agent": agent,
                "turn": turn,
                "fill": fill,
                "sent_ms": ended_ms - (now - sent) * 1000,
                "ended_ms": ended_ms,
                "failure": tail if code else None,
            }
            with open(self.args.turns_log, "a") as log:
                log.write(json.dumps(line) + "\n")
        if code:
            self.failures[tail] += 1
            await asyncio.sleep(1)
        elif not fill:
            self.latencies.append((now - sent) * 1000)

    def turns(self, until: float) -> Iterator[int]:
        for turn in itertools.count():
            if turn and turn == self.args.fill_turns:
                until = time.monotonic() + self.args.seconds
            if turn >= self.args.fill_turns and time.monotonic() >= until:
                return
            yield turn

    async def process_user(self, n: int, until: float) -> None:
        work = self.dir / f"work-{n}"
        work.mkdir(exist_ok=True)
        env = self.env(n)
        for turn in self.turns(until):
            sent = time.monotonic()
            command = self.turn_command(turn)
            await self.record(
                n, turn, sent, *await self.run(*command, env=env, cwd=work)
            )

    def msb_env(self) -> dict[str, str]:
        home = str(Path(self.args.msb_home).resolve())
        return {**os.environ, "HOME": home, "MSB_HOME": home}

    async def microvm_user(self, n: int, until: float) -> None:
        msb = str(Path(self.args.msb_home).resolve() / "bin/msb")
        env = self.msb_env()
        name = f"{self.args.prefix}-{n}"
        started = time.monotonic()
        code, tail = await self.run(
            msb, "create", self.args.image, "--pull", "never", "--name", name,
            "-c", "1", "-m", self.args.vm_memory, "--net", "public,host",
            env=env,
        )  # fmt: skip
        if code:
            self.failures[f"create: {tail}"] += 1
            return
        self.create_ms.append((time.monotonic() - started) * 1000)
        for turn in self.turns(until):
            sent = time.monotonic()
            url = f"http://host.microsandbox.internal:{self.args.port}/v1"
            command = [msb, "exec", name, "--env", "SIM_KEY=x", "--", "codex"]
            command += ["-c", f'model_providers.sim.base_url="{url}"']
            command += self.exec_command(turn)
            await self.record(n, turn, sent, *await self.run(*command, env=env))
        await self.run(msb, "stop", name, env=env)

    async def server(self, until: float) -> None:
        proc = await asyncio.create_subprocess_exec(
            self.args.codex,
            "app-server",
            env=self.env(0),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            limit=1 << 26,
        )
        assert proc.stdin and proc.stdout
        replies: dict[int, asyncio.Future[dict[str, object]]] = {}
        ended: dict[str, asyncio.Future[str]] = {}
        ids = iter(range(1, 1 << 62))

        async def read() -> None:
            assert proc.stdout
            async for line in proc.stdout:
                message = json.loads(line)
                if "id" in message and "method" not in message:
                    waiter = replies.pop(message["id"], None)
                    if waiter:
                        waiter.set_result(message)
                elif message.get("method") == "turn/completed":
                    params = message["params"]
                    waiter = ended.pop(params["threadId"], None)
                    if waiter:
                        waiter.set_result(params["turn"]["status"])

        async def call(method: str, params: object) -> dict[str, object]:
            n = next(ids)
            replies[n] = asyncio.get_running_loop().create_future()
            assert proc.stdin
            body = {"id": n, "method": method, "params": params}
            proc.stdin.write(json.dumps(body).encode() + b"\n")
            reply = await replies[n]
            if "error" in reply:
                raise RuntimeError(json.dumps(reply["error"])[:200])
            return reply["result"]

        async def user(n: int) -> None:
            await asyncio.sleep(self.args.ramp_s * n / self.args.agents)
            work = self.dir / f"work-{n}"
            work.mkdir(exist_ok=True)
            started = await call("thread/start", {"cwd": str(work)})
            thread = started["thread"]["id"]
            for turn in self.turns(until):
                sent = time.monotonic()
                done = asyncio.get_running_loop().create_future()
                ended[thread] = done
                text = [{"type": "text", "text": self.message(turn)}]
                await call("turn/start", {"threadId": thread, "input": text})
                status = await done
                code = int(status != "completed")
                await self.record(n, turn, sent, code, status)

        reader = asyncio.create_task(read())
        info = {"name": "bench", "version": "1", "title": "bench"}
        await call("initialize", {"clientInfo": info})
        proc.stdin.write(b'{"method":"initialized"}\n')
        users = (user(n) for n in range(self.args.agents))
        for outcome in await asyncio.gather(*users, return_exceptions=True):
            if isinstance(outcome, Exception):
                self.failures[repr(outcome)[:200]] += 1
        proc.terminate()
        await proc.wait()
        reader.cancel()

    async def eve_server(self, until: float) -> None:
        source, app = Path(self.args.eve_app).resolve(), self.dir / "app"
        for name in (".output", "agent"):
            shutil.copytree(source / name, app / name, symlinks=True)
        shutil.copyfile(source / "package.json", app / "package.json")
        (app / "node_modules").symlink_to(source / "node_modules")
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            http = Http(probe.getsockname()[1])
        env = {
            "PATH": "/usr/bin",
            "HOME": str(self.dir),
            "BENCH_DIR": str(self.dir),
            "SIM_URL": f"http://127.0.0.1:{self.args.port}/v1",
            "EVE_TELEMETRY_DISABLED": "1",
        }
        if self.args.window:
            env["SIM_WINDOW"] = str(self.args.window)
        with open(self.dir / "eve.log", "w") as log:
            proc = await asyncio.create_subprocess_exec(
                "node", "node_modules/eve/bin/eve.js", "start",
                "--host", "127.0.0.1", "--port", str(http.port),
                cwd=app, env=env, stdout=log, stderr=log,
            )  # fmt: skip
        for _ in range(100):
            try:
                await http.call("GET", "/eve/v1/health")
                break
            except (OSError, RuntimeError, IndexError):
                await asyncio.sleep(0.1)
        else:
            raise RuntimeError((self.dir / "eve.log").read_text()[-300:])
        started = time.monotonic()
        if not self.args.fill_turns:
            until = started + self.args.seconds

        async def user(n: int) -> None:
            await asyncio.sleep(self.args.ramp_s * n / self.args.agents)
            sessions = "/eve/v1/session"
            session = (await http.call("POST", sessions))["sessionId"]
            path = f"{sessions}/{session}"
            line = 0
            reader: asyncio.StreamReader | None = None
            for turn in self.turns(until):
                sent = time.monotonic()
                delivery = await http.call(
                    "POST", path, {"message": self.message(turn)}
                )
                outcome = None
                while outcome is None:
                    if reader is None:
                        _, reader, _ = await http.open(
                            "GET", f"{path}/stream?startIndex={line}"
                        )
                    raw = await reader.readline()
                    if not raw:
                        reader = None
                        continue
                    record = json.loads(raw)
                    if "$eve" in record:
                        if record["$eve"] == "stream.lease-ended":
                            reader = None
                        continue
                    line += 1
                    for fact in record.get("facts", []):
                        data = fact["data"]
                        if (
                            fact["type"] == "delivery.settled"
                            and data["deliveryId"] == delivery["deliveryId"]
                        ):
                            outcome = data["outcome"]
                await self.record(n, turn, sent, int(outcome != "handled"), outcome)

        users = (user(n) for n in range(self.args.agents))
        for outcome in await asyncio.gather(*users, return_exceptions=True):
            if isinstance(outcome, Exception):
                self.failures[repr(outcome)[:200]] += 1
        proc.terminate()
        await proc.wait()

    async def main(self) -> None:
        started = time.monotonic()
        until = started + self.args.seconds
        if self.args.mode == "codex-server":
            await self.server(until)
        elif self.args.mode == "eve":
            await self.eve_server(until)
        else:

            async def one(n: int) -> None:
                await asyncio.sleep(self.args.ramp_s * n / self.args.agents)
                if self.args.mode == "codex-microvm":
                    await self.microvm_user(n, until)
                else:
                    await self.process_user(n, until)

            await asyncio.gather(*(one(n) for n in range(self.args.agents)))
        elapsed = time.monotonic() - started
        ordered = sorted(self.latencies)

        def at(share: float) -> int:
            if not ordered:
                return 0
            return round(ordered[min(len(ordered) - 1, int(len(ordered) * share))])

        result = {
            "agents": self.args.agents,
            "mode": self.args.mode,
            "elapsed_s": round(elapsed),
            "turns": len(ordered),
            "turns_per_s": round(len(ordered) / elapsed, 2),
            "failures": dict(self.failures),
            "turn_ms": {"p50": at(0.5), "p95": at(0.95), "p99": at(0.99)},
        }
        for line in Path("/proc/self/status").read_text().splitlines():
            if line.startswith("RssAnon"):
                result["driver_mib"] = round(int(line.split()[1]) / 1024, 1)
        if self.create_ms:
            result["create_ms_p50"] = round(
                sorted(self.create_ms)[len(self.create_ms) // 2]
            )
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "mode",
        choices=[
            "codex",
            "opencode",
            "pi",
            "fx",
            "eve",
            "codex-microvm",
            "codex-server",
        ],
    )
    parser.add_argument("--agents", type=int, default=4)
    parser.add_argument("--seconds", type=float, default=30)
    parser.add_argument("--ramp-s", type=float, default=5)
    parser.add_argument("--fill-turns", type=int, default=0)
    parser.add_argument("--window", type=int, default=0)
    parser.add_argument("--turns-log")
    parser.add_argument("--dir", required=True)
    parser.add_argument("--port", type=int, default=8100)
    parser.add_argument("--codex", default="/usr/lib/openai-codex/bin/codex")
    parser.add_argument("--fx", default="target/bench-fx/bin/fx")
    parser.add_argument("--eve-app", default="target/bench-eve")
    parser.add_argument("--image", default="borril-bench/codex:0.179.0")
    parser.add_argument("--msb-home", default="target/bench-msb")
    parser.add_argument("--vm-memory", default="512M")
    parser.add_argument("--prefix", default=f"vm{os.getpid()}")
    asyncio.run(Fleet(parser.parse_args()).main())
