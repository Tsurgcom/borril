"""Where each harness is installed and the command that runs a fleet of it."""

import shutil
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HARNESS = ROOT / "benchmark/harness"
HOST = ROOT / "target/release/examples/fleet_host"
MODULES = ROOT / "target/bench-js"
MSB_HOME = ROOT / "target/bench-msb"
FX = ROOT / "target/bench-fx/bin/fx"
EVE_APP = ROOT / "target/bench-eve"
CODEX = "/usr/lib/openai-codex/bin/codex"
PLAIN_PROFILE = ["bwrap", "--dev-bind", "/", "/", "--tmpfs", "/etc/profile.d", "--"]

NEEDS = {
    "borril": HOST,
    "borril-chat": HOST,
    "borril-default": HOST,
    "borril-cold": HOST,
    "borril-small": HOST,
    "borril-resend": HOST,
    "codex": Path(CODEX),
    "codex-server": Path(CODEX),
    "opencode": Path("/usr/bin/opencode"),
    "pi": Path("/usr/bin/pi"),
    "pi-durable": MODULES / "node_modules/@earendil-works/pi-durable",
    "fx": FX,
    "eve": EVE_APP / ".output/server/index.mjs",
}
MICROVM = ["codex", "opencode", "pi", "pi-durable", "fx", "eve"]
NEEDS |= {f"{harness}-microvm": MSB_HOME / "bin/msb" for harness in MICROVM}


def build() -> None:
    for package, example in [
        ("borril-eval", "sim_model"),
        ("borril-plugins", "fleet_host"),
    ]:
        command = ["cargo", "build", "--locked", "--release", "-j", "4"]
        subprocess.run(
            [*command, "-p", package, "--example", example], cwd=ROOT, check=True
        )


def prepare() -> None:
    if MODULES.is_dir():
        shutil.copyfile(
            HARNESS / "pi_durable_fleet.mjs", MODULES / "pi_durable_fleet.mjs"
        )


def fleet_command(
    harness: str, agents: int, options: list[str], port: int
) -> list[str]:
    common = ["--agents", str(agents), "--dir", "{dir}", *options]
    common += ["--turns-log", "{record}/turns.jsonl"]
    if harness in ("borril-resend", "borril-cold", "borril-small"):
        common += ["--resend-history", "1"]
    if harness.startswith("borril"):
        return [*PLAIN_PROFILE, str(HOST), *common, "--base-url", "{url}"]
    if harness == "pi-durable":
        script = str(MODULES / "pi_durable_fleet.mjs")
        return [*PLAIN_PROFILE, "node", script, *common, "--base-url", "{url}"]
    driver = [
        "python3",
        str(HARNESS / "agent_fleet.py"),
        harness,
        *common,
        "--port",
        str(port),
    ]
    if harness.endswith("-microvm"):
        return [*driver, "--msb-home", str(MSB_HOME), "--fx", "/usr/bin/fx"]
    installed = ["--codex", CODEX, "--fx", str(FX), "--eve-app", str(EVE_APP)]
    return [*PLAIN_PROFILE, *driver, *installed]
