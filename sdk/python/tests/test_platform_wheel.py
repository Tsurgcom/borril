from __future__ import annotations

import asyncio
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import textwrap
import unittest
import zipfile
from pathlib import Path
from unittest import mock

from test_borril_uds_e2e import BORRILD_BIN, REPO_ROOT

import borril.client as client_mod
from borril import BorrilClient
from borril.types import BorrilRpcError

SDK = REPO_ROOT / "sdk" / "python"
REPACK = SDK / "scripts" / "platform_wheel.py"

AGENT = textwrap.dedent(
    """
    import shutil, sys
    from borril import Agent, ProviderSpec
    import borril._clihost
    import borril.client

    borril._clihost._mark_cli_daemon()
    assert shutil.which("borrild") is None or sys.argv[1] == "shadowed"
    if sys.argv[1] != "user":
        assert borril.client._find_borrild_bin() == borril.client.BUNDLED_BORRILD
    agent = Agent(
        name="wheel",
        model="scripted/model",
        provider=ProviderSpec.scripted("scripted", ["hello from the wheel"]),
    )
    print(agent.ask("hi"))
    """
)


def _strip_copy(binary: Path, into: Path) -> Path:
    target = into / binary.name
    shutil.copy2(binary, target)
    subprocess.run(["strip", str(target)], check=True)
    return target


def _build_wheel(work: Path) -> Path:
    pure_dir = work / "pure"
    subprocess.run(
        ["uv", "build", "--project", str(SDK), "--wheel", "--out-dir", str(pure_dir)],
        check=True,
        capture_output=True,
    )
    pure = next(pure_dir.glob("borril-*-py3-none-any.whl"))
    stripped = work / "bin"
    stripped.mkdir()
    args = [
        sys.executable,
        str(REPACK),
        str(pure),
        "--borrild",
        str(_strip_copy(BORRILD_BIN, stripped)),
        "--out",
        str(work / "dist"),
    ]
    cli = BORRILD_BIN.parent / "borril"
    if cli.is_file():
        args += ["--borril", str(_strip_copy(cli, stripped))]
    out = subprocess.run(args, check=True, capture_output=True, text=True)
    return Path(out.stdout.strip())


@unittest.skipUnless(shutil.which("uv"), "the wheel test installs with uv")
class PlatformWheelTests(unittest.TestCase):
    """Installs the platform wheel into a clean environment with no `borrild` on PATH.

    Set BORRIL_TEST_WHEEL to test a wheel built elsewhere, such as a release wheel.
    """

    work: Path
    wheel: Path
    venv: Path

    @classmethod
    def setUpClass(cls) -> None:
        cls.work = Path(tempfile.mkdtemp(prefix="borril-wheel-test-"))
        given = os.environ.get("BORRIL_TEST_WHEEL")
        if given:
            cls.wheel = Path(given)
        elif BORRILD_BIN.is_file() and shutil.which("strip"):
            cls.wheel = _build_wheel(cls.work)
        else:
            shutil.rmtree(cls.work, True)
            raise unittest.SkipTest("build borrild first")
        cls.venv = cls.work / "venv"
        env = {k: v for k, v in os.environ.items() if k != "VIRTUAL_ENV"}
        subprocess.run(
            ["uv", "venv", "--quiet", "--python", sys.executable, str(cls.venv)],
            check=True,
            env=env,
        )
        subprocess.run(
            [
                "uv",
                "pip",
                "install",
                "--quiet",
                "--no-index",
                "--python",
                str(cls.venv / "bin" / "python"),
                str(cls.wheel),
            ],
            check=True,
            env=env,
        )

    @classmethod
    def tearDownClass(cls) -> None:
        shutil.rmtree(cls.work, True)

    def run_agent(
        self, path: str, mode: str, **extra: str
    ) -> subprocess.CompletedProcess[str]:
        env = {
            "HOME": str(self.work),
            "PATH": path,
            "VIRTUAL_ENV": str(self.venv),
            **extra,
        }
        return subprocess.run(
            [str(self.venv / "bin" / "python"), "-I", "-c", AGENT, mode],
            env=env,
            cwd=self.work,
            capture_output=True,
            text=True,
            timeout=120,
        )

    def test_wheel_is_tagged_for_the_platform_and_keeps_executable_bits(self) -> None:
        self.assertRegex(
            self.wheel.name,
            r"-py3-none-(manylinux_2_\d+|musllinux_1_2|macosx_\d+_\d+)_",
        )
        with zipfile.ZipFile(self.wheel) as whl:
            mode = whl.getinfo("borril/_bin/borrild").external_attr >> 16
        self.assertEqual(mode & 0o777, 0o755)
        self.assertLess(self.wheel.stat().st_size, 100 * 1024 * 1024)

    def test_agent_turn_runs_with_only_the_wheel_installed(self) -> None:
        path = f"{self.venv / 'bin'}:/usr/bin:/bin"
        self.assertIsNone(shutil.which("borrild", path=path))
        result = self.run_agent(path, "clean")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("hello from the wheel", result.stdout)

    def test_bundled_daemon_wins_over_another_borrild_on_path(self) -> None:
        shadow = self.work / "shadow"
        shadow.mkdir(exist_ok=True)
        fake = shadow / "borrild"
        fake.write_text("#!/bin/sh\necho 'borrild 0.0.1' >&2\nexit 3\n")
        fake.chmod(0o755)
        result = self.run_agent(
            f"{shadow}:{self.venv / 'bin'}:/usr/bin:/bin", "shadowed"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("hello from the wheel", result.stdout)

    def global_install(self, name: str) -> Path:
        """A separate install like ~/.local/bin: a native `borril` and a `borrild`
        that leaves a mark and fails, standing in for another release."""
        home = self.work / name
        home.mkdir(exist_ok=True)
        true = shutil.which("true", path="/bin:/usr/bin")
        assert true is not None
        shutil.copyfile(true, home / "borril")
        (home / "borril").chmod(0o755)
        fake = home / "borrild"
        fake.write_text(f"#!/bin/sh\ntouch {home}/ran\nexit 3\n")
        fake.chmod(0o755)
        return home

    def test_older_global_cli_does_not_override_the_bundled_daemon(self) -> None:
        home = self.global_install("old-cli")
        result = self.run_agent(
            f"{self.venv / 'bin'}:/usr/bin:/bin",
            "old",
            BORRILD_BIN=str(home / "borrild"),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("hello from the wheel", result.stdout)
        self.assertFalse((home / "ran").exists())

    def test_newer_global_cli_hint_ranks_below_the_bundled_daemon(self) -> None:
        home = self.global_install("new-cli")
        daemon = str(home / "borrild")
        result = self.run_agent(
            f"{self.venv / 'bin'}:/usr/bin:/bin",
            "new",
            BORRILD_BIN=daemon,
            BORRIL_CLI_BORRILD=daemon,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("hello from the wheel", result.stdout)
        self.assertFalse((home / "ran").exists())

    def test_user_set_borrild_bin_wins_over_the_bundled_daemon(self) -> None:
        home = self.work / "user-daemon"
        home.mkdir(exist_ok=True)
        fake = home / "borrild"
        fake.write_text(f"#!/bin/sh\ntouch {home}/ran\nexit 3\n")
        fake.chmod(0o755)
        result = self.run_agent(
            f"{self.venv / 'bin'}:/usr/bin:/bin", "user", BORRILD_BIN=str(fake)
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue((home / "ran").exists())

    def test_cli_lands_in_the_environment(self) -> None:
        with zipfile.ZipFile(self.wheel) as whl:
            if not any(n.endswith(".data/scripts/borril") for n in whl.namelist()):
                self.skipTest("this wheel carries no CLI")
        cli = self.venv / "bin" / "borril"
        result = subprocess.run(
            [str(cli), "--version"], capture_output=True, text=True, timeout=30
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.startswith("borril "), result.stdout)
        upgrade = subprocess.run(
            [str(cli), "upgrade"], capture_output=True, text=True, timeout=30
        )
        self.assertEqual(upgrade.returncode, 1, upgrade.stderr)
        self.assertIn(
            "upgrade the package with `uv add --upgrade borril`", upgrade.stderr
        )
        receipt = self.venv / "uv-receipt.toml"
        receipt.touch()
        self.addCleanup(receipt.unlink)
        upgrade = subprocess.run(
            [str(cli), "upgrade"], capture_output=True, text=True, timeout=30
        )
        self.assertIn(
            "upgrade the package with `uv tool upgrade borril`", upgrade.stderr
        )


class DaemonLookupTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = Path(tempfile.mkdtemp(prefix="borril-lookup-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        self.bundled = tmp / "_bin" / "borrild"
        self.bundled.parent.mkdir()
        self.bundled.write_text("")
        self.on_path = tmp / "path"
        self.on_path.mkdir()
        (self.on_path / "borrild").write_text("#!/bin/sh\n")
        (self.on_path / "borrild").chmod(0o755)
        patcher = mock.patch.object(client_mod, "BUNDLED_BORRILD", self.bundled)
        patcher.start()
        self.addCleanup(patcher.stop)

    def find(self, **env: str) -> Path:
        with mock.patch.dict(
            os.environ, {"PATH": str(self.on_path), **env}, clear=True
        ):
            return client_mod._find_borrild_bin()

    def test_order_is_argument_env_bundled_then_path(self) -> None:
        self.assertEqual(client_mod._find_borrild_bin("/x/borrild"), Path("/x/borrild"))
        self.assertEqual(self.find(BORRILD_BIN="/y/borrild"), Path("/y/borrild"))
        self.assertEqual(self.find(), self.bundled)
        self.bundled.unlink()
        self.assertEqual(self.find(), self.on_path / "borrild")

    def test_the_cli_hint_ranks_below_the_bundled_daemon_and_above_path(self) -> None:
        hint = {"BORRILD_BIN": "/cli/borrild", "BORRIL_CLI_BORRILD": "/cli/borrild"}
        self.assertEqual(self.find(**hint), self.bundled)
        self.bundled.unlink()
        self.assertEqual(self.find(**hint), Path("/cli/borrild"))


@unittest.skipUnless(BORRILD_BIN.is_file(), "build borrild first")
class VersionMismatchTests(unittest.TestCase):
    """Drives the real daemon's protocol negotiation with an SDK of another range."""

    def connect_with(self, lo: str, hi: str, **env: str) -> str:
        async def go() -> str:
            client = BorrilClient.local(borrild_bin=BORRILD_BIN)
            with (
                mock.patch.object(client_mod, "MIN_PROTOCOL_VERSION", lo),
                mock.patch.object(client_mod, "PROTOCOL_VERSION", hi),
            ):
                with self.assertRaises(BorrilRpcError) as caught:
                    await client.connect()
            await client.close()
            return str(caught.exception.message)

        clean = {
            k: v
            for k, v in os.environ.items()
            if k not in ("BORRILD_BIN", "BORRIL_CLI_BORRILD")
        }
        with mock.patch.dict(os.environ, {**clean, **env}, clear=True):
            return asyncio.run(go())

    def test_daemon_from_the_global_cli_names_the_cli_not_the_variable(self) -> None:
        daemon = str(BORRILD_BIN)
        message = self.connect_with(
            "9.0", "9.0", BORRILD_BIN=daemon, BORRIL_CLI_BORRILD=daemon
        )
        self.assertIn("the borril command running this agent", message)
        self.assertIn("borril upgrade", message)
        self.assertNotIn("unset", message)

    def test_user_set_borrild_bin_too_old_names_the_variable(self) -> None:
        message = self.connect_with("9.0", "9.0", BORRILD_BIN=str(BORRILD_BIN))
        self.assertIn("BORRILD_BIN", message)

    def test_daemon_older_than_the_sdk_names_the_matching_install(self) -> None:
        message = self.connect_with("9.0", "9.0")
        self.assertIn("is too old for borril SDK", message)
        self.assertIn("install.sh | sh -s -- --release v", message)

    def test_daemon_newer_than_the_sdk_names_the_sdk_upgrade(self) -> None:
        message = self.connect_with("0.1", "0.1")
        self.assertIn("is newer than borril SDK", message)
        self.assertIn("--upgrade borril", message)

    def test_database_from_a_newer_build_names_the_upgrade(self) -> None:
        tmp = Path(tempfile.mkdtemp(prefix="borril-newer-db-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        db = tmp / "agent.db"
        with sqlite3.connect(db) as conn:
            conn.execute("create table t (x)")
            conn.execute("pragma user_version = 9999")

        async def go() -> str:
            client = BorrilClient.local(db, borrild_bin=BORRILD_BIN)
            with self.assertRaises(RuntimeError) as caught:
                await client.connect()
            return str(caught.exception)

        message = asyncio.run(go())
        self.assertIn("newer than this build", message)
        self.assertIn("upgrade borrild with", message)


if __name__ == "__main__":
    unittest.main()
