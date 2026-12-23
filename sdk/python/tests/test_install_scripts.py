from __future__ import annotations

import fcntl
import hashlib
import io
import json
import os
import select
import shutil
import sqlite3
import subprocess
import tarfile
import tempfile
import termios
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
INSTALL = ROOT / "scripts" / "install.sh"
UNINSTALL = ROOT / "scripts" / "uninstall.sh"
REPO = "acme/borril"
TOKEN = "ghp_fake_secret_token_0123456789"
TOOLS = [
    "sh",
    "curl",
    "tar",
    "gzip",
    "awk",
    "sed",
    "grep",
    "mktemp",
    "rm",
    "cp",
    "mv",
    "chmod",
    "mkdir",
    "cat",
    "head",
    "tr",
    "sha256sum",
    "env",
    "true",
]


def fake_binary(name: str, version: str) -> bytes:
    return f'#!/bin/sh\necho "{name} {version}"\n'.encode()


def archive(tag: str, platform: str, files: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    top = f"borril-{tag}-{platform}"
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for name, data in {**files, "LICENSE": b"license\n"}.items():
            path = f"{top}/{name}" if name == "LICENSE" else f"{top}/bin/{name}"
            info = tarfile.TarInfo(path)
            info.size = len(data)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class FakeGitHub:
    def __init__(self) -> None:
        self.releases: list[dict] = []
        self.blobs: dict[int, bytes] = {}
        self.requests: list[tuple[str, str | None]] = []
        self._next_id = 100

    def add_release(
        self,
        tag: str,
        prerelease: bool,
        version: str = "0.2.0",
        extra: dict[str, bytes] | None = None,
        corrupt: bool = False,
        wheel: bytes | None = None,
    ) -> None:
        assets = {}
        for platform in ("linux-amd64", "linux-arm64", "darwin-amd64", "darwin-arm64"):
            files = {
                "borril": fake_binary("borril", f"{version} {tag}"),
                "borrild": fake_binary("borrild", version),
            }
            files.update(extra or {})
            assets[f"borril-{tag}-{platform}.tar.gz"] = archive(tag, platform, files)
        if wheel is not None:
            assets[f"borril-{version}-py3-none-any.whl"] = wheel
        sums = "".join(
            f"{hashlib.sha256(b'x' if corrupt else data).hexdigest()}  {name}\n"
            for name, data in assets.items()
        )
        assets["SHA256SUMS"] = sums.encode()
        assets["install.sh"] = INSTALL.read_bytes()
        entries = []
        for name, data in assets.items():
            self._next_id += 1
            self.blobs[self._next_id] = data
            entries.append(
                {
                    "url": f"https://example.invalid/assets/{self._next_id}",
                    "id": self._next_id,
                    "name": name,
                    "uploader": {
                        "login": "bot",
                        "id": 1,
                        "url": "https://example.invalid/u",
                    },
                    "size": len(data),
                }
            )
        self.releases.insert(
            0,
            {
                "id": len(self.releases) + 1,
                "tag_name": tag,
                "name": f"Borril {tag}",
                "draft": False,
                "prerelease": prerelease,
                "created_at": "2026-01-01T00:00:00Z",
                "published_at": f"2026-12-{len(self.releases) + 1:02d}T00:00:00Z",
                "author": {"login": "bot", "id": 1},
                "assets": entries,
            },
        )

    def serve(self) -> ThreadingHTTPServer:
        github = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                pass

            def send(
                self, code: int, body: bytes, kind: str = "application/json"
            ) -> None:
                self.send_response(code)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                auth = self.headers.get("Authorization")
                github.requests.append((self.path, auth))
                path = self.path
                official = path.startswith("/repos/Tsurgcom/borril/")
                base = f"/repos/{'Tsurgcom/borril' if official else REPO}/releases"
                if path.startswith("/blob/"):
                    self.send(
                        200, github.blobs[int(path[6:])], "application/octet-stream"
                    )
                elif path == f"{base}?per_page=100":
                    listed = sorted(github.releases, key=lambda r: r["tag_name"])
                    self.send(200, json.dumps(listed, indent=2).encode())
                elif path == f"{base}/latest":
                    stable = [r for r in github.releases if not r["prerelease"]]
                    if stable:
                        self.send(200, json.dumps(stable[0]).encode())
                    else:
                        self.send(404, b'{"message":"Not Found"}')
                elif path.startswith(f"{base}/tags/"):
                    tag = path[len(f"{base}/tags/") :]
                    match = [r for r in github.releases if r["tag_name"] == tag]
                    if match:
                        self.send(200, json.dumps(match[0]).encode())
                    else:
                        self.send(404, b'{"message":"Not Found"}')
                elif path.startswith(f"{base}/assets/"):
                    if self.headers.get("Accept") != "application/octet-stream":
                        self.send(415, b"{}")
                        return
                    self.send_response(302)
                    self.send_header("Location", f"/blob/{path.rsplit('/', 1)[1]}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                else:
                    self.send(404, b'{"message":"Not Found"}')

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server


@unittest.skipUnless(
    all(shutil.which(t) for t in TOOLS),
    "install script tests need curl and coreutils",
)
class InstallScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="borril-install-test-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = self.tmp / "home"
        self.home.mkdir()
        self.bin = self.tmp / "toolbin"
        self.bin.mkdir()
        for name in TOOLS:
            found = shutil.which(name)
            if found is None and name == "sha256sum":
                name, found = "shasum", shutil.which("shasum")
            assert found is not None, f"{name} is not installed"
            (self.bin / name).symlink_to(found)
        self.fake_uname("Linux", "x86_64")
        self.github = FakeGitHub()
        self.github.add_release("v0.1", prerelease=False, version="0.1.0")
        self.github.add_release("v0.2.aaaaaaa", prerelease=True)
        self.github.add_release("v0.2", prerelease=False)
        self.github.add_release("v0.2.1-nightly.bbbbbbb", prerelease=True)
        self.server = self.github.serve()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.prefix = self.home / ".local" / "bin"
        self.data = self.home / ".local" / "share" / "borril"
        self.config = self.home / ".config" / "borril"

    def fake_uname(self, system: str, machine: str) -> None:
        script = self.bin / "uname"
        if script.exists() or script.is_symlink():
            script.unlink()
        script.write_text(
            f'#!/bin/sh\ncase "$1" in -s) echo {system} ;; -m) echo {machine} ;; esac\n'
        )
        script.chmod(0o755)

    def env(self, **extra: str) -> dict[str, str]:
        env = {
            "HOME": str(self.home),
            "PATH": str(self.bin),
            "TMPDIR": str(self.tmp),
            "BORRIL_REPO": REPO,
            "BORRIL_GITHUB_API": f"http://127.0.0.1:{self.server.server_port}",
        }
        env.update(extra)
        return env

    def run_script(
        self, script: Path, *args: str, **env: str
    ) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["sh", str(script), *args],
            env=self.env(**env),
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            start_new_session=True,
            timeout=60,
        )

    def install(self, *args: str, **env: str) -> subprocess.CompletedProcess:
        return self.run_script(INSTALL, *args, **env)

    def uninstall(self, *args: str, **env: str) -> subprocess.CompletedProcess:
        return self.run_script(UNINSTALL, *args, **env)

    def installed_version(self) -> str:
        out = subprocess.run(
            [str(self.prefix / "borril"), "--version"], capture_output=True, text=True
        )
        return out.stdout.strip()

    def test_public_install_takes_the_newest_stable_release(self) -> None:
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed_version(), "borril 0.2.0 v0.2")
        self.assertTrue(os.access(self.prefix / "borrild", os.X_OK))
        self.assertEqual((self.prefix / "borril").stat().st_mode & 0o777, 0o755)
        self.assertIn("borril 0.2.0 v0.2", result.stderr)
        self.assertIn("is not on PATH", result.stderr)
        self.assertIn("borril and borrild are now installed", result.stderr)
        self.assertIn("https://borril.com/docs/quickstart", result.stderr)
        record = (self.data / "install-manifest").read_text().splitlines()
        self.assertIn("tag v0.2", record)
        files = sorted(line[5:] for line in record if line.startswith("file "))
        self.assertEqual(
            files, [str(self.prefix / "borril"), str(self.prefix / "borrild")]
        )
        self.assertTrue(all(auth is None for _, auth in self.github.requests))
        self.assertEqual(list(self.prefix.glob(".*")), [])

    def test_an_update_links_the_release_notes(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("are now on v0.2", result.stderr)
        self.assertIn(f"https://github.com/{REPO}/releases/tag/v0.2", result.stderr)
        self.assertNotIn("Next steps", result.stderr)

    def test_completions_are_installed_and_removed_again(self) -> None:
        command = (
            b"#!/bin/sh\n"
            b'if [ "$1" = completions ]; then echo "complete $2 borril"; exit; fi\n'
            b'echo "borril 0.3.0 v0.3"\n'
        )
        self.github.add_release("v0.3", prerelease=False, extra={"borril": command})
        for shell, path in [
            ("bash", ".local/share/bash-completion/completions/borril"),
            ("fish", ".config/fish/completions/borril.fish"),
        ]:
            script = self.home / path
            result = self.install(SHELL=f"/usr/bin/{shell}")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(script.read_text(), f"complete {shell} borril\n")
            result = self.uninstall()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(script.exists())
            self.assertIn("until you close them", result.stderr)

    def test_installs_every_binary_in_the_archive(self) -> None:
        self.github.add_release(
            "v0.3", prerelease=False, extra={"borril-extra": b"#!/bin/sh\n"}
        )
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.prefix / "borril-extra").exists())
        self.assertIn(
            f"file {self.prefix / 'borril-extra'}",
            (self.data / "install-manifest").read_text(),
        )

    def test_no_stable_release_points_at_the_main_channel(self) -> None:
        self.github.releases = [r for r in self.github.releases if r["prerelease"]]
        result = self.install(GITHUB_TOKEN=TOKEN, GH_TOKEN=TOKEN)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--channel nightly", result.stderr)
        self.assertEqual(len(self.github.requests), 1)
        self.assertIsNone(self.github.requests[0][1])

    def test_checksum_mismatch_installs_nothing(self) -> None:
        self.github.add_release("v0.3", prerelease=False, corrupt=True)
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertFalse((self.prefix / "borril").exists())
        self.assertFalse((self.data / "install-manifest").exists())

    def test_main_channel_takes_the_newest_prerelease(self) -> None:
        result = self.install("--channel", "nightly")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.installed_version(), "borril 0.2.0 v0.2.1-nightly.bbbbbbb"
        )
        result = self.install(BORRIL_CHANNEL="nightly")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.installed_version(), "borril 0.2.0 v0.2.1-nightly.bbbbbbb"
        )

    def test_main_channel_takes_a_newer_nightly_of_the_old_tag_format(self) -> None:
        self.github.add_release("v0.2.ccccccc", prerelease=True)
        result = self.install("--channel", "nightly")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed_version(), "borril 0.2.0 v0.2.ccccccc")

    def test_upgrade_channels_and_project_sdk(self) -> None:
        from test_native_cli import CLI_BIN

        if CLI_BIN is None:
            self.skipTest("build the native CLI first")
        self.github.releases[0]["target_commitish"] = "b" * 40
        (self.home / "pyproject.toml").touch()
        uv = self.bin / "uv"
        uv.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$HOME/args"\n')
        uv.chmod(0o755)
        for channel, tag in [("stable", "v0.2"), ("nightly", "v0.2.1-nightly.bbbbbbb")]:
            result = subprocess.run(
                [
                    CLI_BIN,
                    "upgrade",
                    "--prefix",
                    self.prefix,
                    "--channel",
                    channel,
                    "--project",
                    self.home,
                ],
                env=self.env(),
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("0 upgraded, 0 unchanged, 0 errors", result.stdout)
            self.assertEqual(self.installed_version(), f"borril 0.2.0 {tag}")
            ref = tag if channel == "stable" else "b" * 40
            self.assertIn(
                f"/archive/{ref}.tar.gz#subdirectory=sdk/python",
                (self.home / "args").read_text(),
            )

    def test_agent_upgrade_counts_changes_and_keeps_going_after_errors(self) -> None:
        from test_native_cli import CLI_BIN

        if CLI_BIN is None:
            self.skipTest("build the native CLI first")
        home = self.tmp / "agent home"
        root = home / "projects"
        old = root / "first" / "agent.borril.db"
        bad = root / "second" / old.name
        link = root / "third" / old.name
        for path in (old, bad, link):
            path.parent.mkdir(parents=True)
        fixture = ROOT / "crates/borril-runtime/tests/fixtures/schema/v20.sqlite.sql"
        conn = sqlite3.connect(old)
        try:
            conn.executescript(fixture.read_text())
        finally:
            conn.close()
        bad.write_bytes(b"broken database" * 50)
        outside = home / "chat.db"
        shutil.copy(old, outside)
        link.symlink_to(outside)

        def upgrade():
            return subprocess.run(
                [CLI_BIN, "upgrade", "--databases-only"],
                env=self.env(BORRIL_HOME=str(home)),
                capture_output=True,
                text=True,
                timeout=30,
            )

        result = upgrade()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("1 upgraded, 0 unchanged, 2 errors", result.stdout)
        self.assertIn(str(bad), result.stderr)
        self.assertIn(str(link), result.stderr)
        self.assertTrue(Path(f"{old}.schema20.bak").exists())
        self.assertFalse(Path(f"{outside}.schema20.bak").exists())
        bad.unlink()
        link.unlink()
        shutil.copy(outside, bad)
        with Path(f"{bad}.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = upgrade()
            self.assertEqual(result.returncode, 1)
            self.assertIn("0 upgraded, 1 unchanged, 1 errors", result.stdout)
            self.assertIn("already held", result.stderr)
            self.assertFalse(Path(f"{bad}.schema20.bak").exists())
        result = upgrade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 upgraded, 1 unchanged, 0 errors", result.stdout)
        result = upgrade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0 upgraded, 2 unchanged, 0 errors", result.stdout)

    def test_pinned_version(self) -> None:
        for version in ("1.1.1", "1.2.0"):
            tag = f"v{version}"
            self.github.add_release(tag, prerelease=False, version=version)
            result = self.install("--release", tag)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.installed_version(), f"borril {version} {tag}")
        result = self.install("--release", "v0.2.aaaaaaa")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed_version(), "borril 0.2.0 v0.2.aaaaaaa")
        result = self.install("--release", "0.2.1-nightly.bbbbbbb")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.installed_version(), "borril 0.2.0 v0.2.1-nightly.bbbbbbb"
        )
        result = self.install(BORRIL_RELEASE="v0.1", BORRIL_CHANNEL="nightly")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed_version(), "borril 0.1.0 v0.1")
        result = self.install("--release", "v9.9")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("release v9.9", result.stderr)
        for bad in ("v0.2.aaaa", "v0.2.1-nightly.bbbb", "v0.2.1-beta.bbbbbbb"):
            result = self.install("--release", bad)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("--release must look like", result.stderr)

    def test_uv_project_pins_the_matching_release_wheel(self) -> None:
        self.github.add_release("v1.2.0", False, "1.2.0", wheel=b"wheel")
        project = self.tmp / "my app"
        project.mkdir()
        (project / "pyproject.toml").touch()
        uv = self.bin / "uv"
        uv.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$HOME/uv-args"\n')
        uv.chmod(0o755)
        result = self.install("--project", str(project), GH_TOKEN=TOKEN)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed_version(), "borril 1.2.0 v1.2.0")
        self.assertEqual(
            (self.home / "uv-args").read_text().splitlines(),
            [
                "add",
                "--project",
                str(project),
                f"borril @ https://github.com/{REPO}/releases/download/v1.2.0/"
                "borril-1.2.0-py3-none-any.whl",
            ],
        )
        self.assertTrue(all(auth is None for _, auth in self.github.requests))

    def test_uv_project_prefers_pypi_for_official_stable_releases(self) -> None:
        self.github.add_release("v1.2.0", False, "1.2.0", wheel=b"wheel")
        project = self.tmp / "app"
        project.mkdir()
        (project / "pyproject.toml").touch()
        uv = self.bin / "uv"
        uv.write_text(
            '#!/bin/sh\nprintf "%s\\n" "$@" >> "$HOME/uv-args"\n'
            'case "$*" in *borril==*) [ -z "${NO_PYPI:-}" ] ;; esac\n'
        )
        uv.chmod(0o755)
        wheel_url = (
            "borril @ https://github.com/Tsurgcom/borril/releases/download/v1.2.0/"
            "borril-1.2.0-py3-none-any.whl"
        )
        for no_pypi, expected in [
            ("", ["borril==1.2.0"]),
            ("1", ["borril==1.2.0", wheel_url]),
        ]:
            args_file = self.home / "uv-args"
            args_file.unlink(missing_ok=True)
            result = self.install(
                "--project",
                str(project),
                BORRIL_REPO="Tsurgcom/borril",
                NO_PYPI=no_pypi,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            lines = args_file.read_text().splitlines()
            self.assertEqual(
                [line for line in lines if line.startswith("borril")], expected
            )

    def test_corrupt_sdk_preserves_installed_binaries(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        self.github.add_release("v1.2.0", False, "1.2.0", wheel=b"wheel")
        asset = next(
            a for a in self.github.releases[0]["assets"] if a["name"].endswith(".whl")
        )
        self.github.blobs[asset["id"]] = b"corrupt"
        result = self.install("--python", "/unused/python")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            "checksum mismatch for borril-1.2.0-py3-none-any.whl", result.stderr
        )
        self.assertEqual(self.installed_version(), "borril 0.2.0 v0.2")

    def test_the_sdk_needs_uv(self) -> None:
        self.github.add_release("v1.2.0", False, "1.2.0", wheel=b"wheel")
        python = self.bin / "python"
        python.write_text("#!/bin/sh\nexit 0\n")
        python.chmod(0o755)
        for target in (["--python", str(python)], ["--project", str(self.tmp)]):
            result = self.install(*target)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("uv is required to install the Python SDK", result.stderr)
            self.assertFalse((self.prefix / "borril").exists())

    def test_custom_prefix_and_arm64(self) -> None:
        self.fake_uname("Linux", "aarch64")
        prefix = self.tmp / "opt bin"
        result = self.install("--prefix", str(prefix))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((prefix / "borril").exists())
        self.assertIn("linux-arm64", result.stderr)

    def test_macos_installs_the_darwin_archive(self) -> None:
        for machine, platform in (
            ("arm64", "darwin-arm64"),
            ("x86_64", "darwin-amd64"),
        ):
            self.fake_uname("Darwin", machine)
            result = self.install()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(platform, result.stderr)
            self.assertEqual(self.installed_version(), "borril 0.2.0 v0.2")

    def test_unsupported_platforms_fail_clearly(self) -> None:
        self.fake_uname("FreeBSD", "amd64")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Linux and macOS builds only", result.stderr)
        self.fake_uname("Linux", "riscv64")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no Borril build for riscv64", result.stderr)

    def test_uninstall_removes_only_recorded_files_and_keeps_data(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        (self.prefix / "other-tool").write_text("keep")
        (self.data / "chat.db").write_text("db")
        result = self.uninstall()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sorted(p.name for p in self.prefix.iterdir()), ["other-tool"])
        self.assertTrue((self.data / "chat.db").exists())
        self.assertFalse((self.data / "install-manifest").exists())
        self.assertIn("kept data in", result.stderr)

    def test_uninstall_without_a_record_checks_the_binaries(self) -> None:
        self.prefix.mkdir(parents=True)
        (self.prefix / "borril").write_bytes(fake_binary("borril", "0.2.0"))
        (self.prefix / "borrild").write_text("#!/bin/sh\necho something else\n")
        for name in ("borril", "borrild"):
            (self.prefix / name).chmod(0o755)
        result = self.uninstall()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.prefix / "borril").exists())
        self.assertTrue((self.prefix / "borrild").exists())
        self.assertIn("not Borril's", result.stderr)

    def make_data(self) -> Path:
        borril_home = self.tmp / "borril-home"
        for path in (borril_home, self.data, self.config):
            path.mkdir(parents=True, exist_ok=True)
            (path / "file").write_text("x")
        return borril_home

    def test_purge_yes_deletes_data_dirs(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        borril_home = self.make_data()
        agent_db = self.tmp / "project" / "agent.borril.db"
        agent_db.parent.mkdir()
        agent_db.write_text("db")
        result = self.uninstall("--purge", "--yes", BORRIL_HOME=str(borril_home))
        self.assertEqual(result.returncode, 0, result.stderr)
        for path in (borril_home, self.data, self.config):
            self.assertFalse(path.exists(), path)
        self.assertTrue(agent_db.exists())
        self.assertIn("Left in place", result.stderr)

    def test_purge_lists_agent_databases_under_borril_home(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        borril_home = self.make_data()
        agent_db = borril_home / "coach.borril.db"
        agent_db.write_text("db")
        result = self.uninstall("--purge", "--yes", BORRIL_HOME=str(borril_home))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(agent_db.exists())
        self.assertIn(f"with the agent database {agent_db.resolve()}", result.stderr)
        self.assertIn("outside these directories", result.stderr)

    def test_purge_without_a_terminal_refuses(self) -> None:
        self.make_data()
        result = self.uninstall("--purge")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--yes", result.stderr)
        self.assertTrue(self.data.exists() and self.config.exists())

    def purge_on_terminal(self, answer: bytes) -> str:
        master, slave = os.openpty()

        def take_terminal() -> None:
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        proc = subprocess.Popen(
            ["sh", str(UNINSTALL), "--purge"],
            env=self.env(),
            stdin=slave,
            stdout=slave,
            stderr=slave,
            preexec_fn=take_terminal,
        )
        os.close(slave)
        output = b""
        deadline = time.monotonic() + 30
        answered = False
        while time.monotonic() < deadline:
            ready, _, _ = select.select([master], [], [], 0.1)
            if ready:
                try:
                    chunk = os.read(master, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                output += chunk
                if not answered and b"[y/N]" in output:
                    os.write(master, answer)
                    answered = True
            elif proc.poll() is not None:
                break
        proc.wait(timeout=10)
        os.close(master)
        self.assertTrue(answered, output)
        return output.decode(errors="replace")

    def test_purge_asks_and_lists_what_it_deletes(self) -> None:
        self.make_data()
        output = self.purge_on_terminal(b"n\n")
        self.assertIn(str(self.data), output)
        self.assertIn(str(self.config), output)
        self.assertIn("Nothing was deleted", output)
        self.assertTrue(self.data.exists() and self.config.exists())
        self.purge_on_terminal(b"y\n")
        self.assertFalse(self.data.exists() or self.config.exists())

    def fake_keychain(self, status: int = 0) -> Path:
        log = self.tmp / "keychain.log"
        tool = self.bin / "secret-tool"
        tool.write_text(f'#!/bin/sh\necho "$@" >>{log}\nexit {status}\n')
        tool.chmod(0o755)
        (self.data / "credentials.toml").write_text(
            '[providers.codex]\nkeychain = true\n\n[providers.plain]\nkey = "k"\n\n'
            '[providers."my.proxy"]\nkeychain = true\n'
        )
        return log

    def test_purge_deletes_the_keys_in_the_system_keychain(self) -> None:
        self.make_data()
        log = self.fake_keychain()
        result = self.uninstall("--purge", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            log.read_text().splitlines(),
            [
                "clear service borril username codex",
                "clear service borril username my.proxy",
            ],
        )
        self.assertIn("deleted the codex key", result.stderr)
        self.assertFalse(self.data.exists())

    def test_purge_names_a_key_it_could_not_delete(self) -> None:
        self.make_data()
        self.fake_keychain(status=1)
        result = self.uninstall("--purge", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("could not delete the codex key", result.stderr)

    def test_declining_a_purge_keeps_the_commands_and_keys(self) -> None:
        self.assertEqual(self.install().returncode, 0)
        self.make_data()
        log = self.fake_keychain()
        output = self.purge_on_terminal(b"n\n")
        self.assertIn("the codex key in the system keychain", output)
        self.assertTrue((self.prefix / "borril").exists())
        self.assertFalse(log.exists())

    def test_help_prints_usage(self) -> None:
        for script in (INSTALL, UNINSTALL):
            result = self.run_script(script, "--help")
            self.assertEqual(result.returncode, 0)
            self.assertTrue(result.stdout.startswith("Usage:"), result.stdout)


if __name__ == "__main__":
    unittest.main()
