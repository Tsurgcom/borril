"""Runs a fleet of other coding agents on the workload of `fleet_host`, for `fleet.py`.

`codex`, `opencode` and `pi` start one command-line process per turn and agent, resuming the
agent's own session, with no isolation. `codex-microvm` gives every agent its own microsandbox
VM with Codex inside. `codex-server` shares one `codex app-server` between all agents, also
with no isolation between them.

    python3 benchmarks/harness/fleet.py --host 0.0.0.0 -- \\
        python3 benchmarks/harness/agent_fleet.py codex-microvm --agents 8 --dir {dir}
"""

import argparse
import asyncio
import collections
import json
import os
import time
from pathlib import Path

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


MODELS = """{"providers": {"openai": {"baseUrl": "http://127.0.0.1:%d/v1"}}}"""
OPENCODE = """{"$schema": "https://opencode.ai/config.json", "autoupdate": false,
"share": "disabled",
"provider": {"openai": {"options": {"baseURL": "http://127.0.0.1:%d/v1", "apiKey": "x"}}}}"""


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
        (home / "config.toml").write_text(CONFIG % self.args.port)
        (home / "models.json").write_text(MODELS % self.args.port)
        opencode = home / ".config/opencode/opencode.json"
        opencode.parent.mkdir(parents=True, exist_ok=True)
        opencode.write_text(OPENCODE % self.args.port)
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

    def turn_command(self, turn: int) -> list[str]:
        resume = ["-c"] if turn else []
        model = "openai/gpt-5.5"
        match self.args.mode:
            case "pi":
                return ["/usr/bin/pi", "-p", *resume, "--model", model, MESSAGE]
            case "opencode":
                run = ["/usr/bin/opencode", "run", "--standalone", "--auto"]
                return [*run, *resume, "-m", model, MESSAGE]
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
        return ["exec", "--skip-git-repo-check", *resume, MESSAGE]

    async def record(self, sent: float, code: int, tail: str) -> None:
        if code:
            self.failures[tail] += 1
            await asyncio.sleep(1)
        else:
            self.latencies.append((time.monotonic() - sent) * 1000)

    async def process_user(self, n: int, until: float) -> None:
        work = self.dir / f"work-{n}"
        work.mkdir(exist_ok=True)
        env = self.env(n)
        turn = 0
        while time.monotonic() < until:
            sent = time.monotonic()
            command = self.turn_command(turn)
            await self.record(sent, *await self.run(*command, env=env, cwd=work))
            turn += 1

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
        turn = 0
        while time.monotonic() < until:
            sent = time.monotonic()
            url = f"http://host.microsandbox.internal:{self.args.port}/v1"
            command = [msb, "exec", name, "--env", "SIM_KEY=x", "--", "codex"]
            command += ["-c", f'model_providers.sim.base_url="{url}"']
            command += self.exec_command(turn)
            await self.record(sent, *await self.run(*command, env=env))
            turn += 1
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
            while time.monotonic() < until:
                sent = time.monotonic()
                done = asyncio.get_running_loop().create_future()
                ended[thread] = done
                text = [{"type": "text", "text": MESSAGE}]
                await call("turn/start", {"threadId": thread, "input": text})
                status = await done
                await self.record(sent, int(status != "completed"), status)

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

    async def main(self) -> None:
        started = time.monotonic()
        until = started + self.args.seconds
        if self.args.mode == "codex-server":
            await self.server(until)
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
        "mode", choices=["codex", "opencode", "pi", "codex-microvm", "codex-server"]
    )
    parser.add_argument("--agents", type=int, default=4)
    parser.add_argument("--seconds", type=float, default=30)
    parser.add_argument("--ramp-s", type=float, default=5)
    parser.add_argument("--dir", required=True)
    parser.add_argument("--port", type=int, default=8100)
    parser.add_argument("--codex", default="/usr/lib/openai-codex/bin/codex")
    parser.add_argument("--image", default="borril-bench/codex:0.179.0")
    parser.add_argument("--msb-home", default="target/bench-msb")
    parser.add_argument("--vm-memory", default="512M")
    parser.add_argument("--prefix", default=f"vm{os.getpid()}")
    asyncio.run(Fleet(parser.parse_args()).main())
