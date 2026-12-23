from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / ".github" / "scripts" / "github-release.sh"
REPO_PATH = "/repos/acme/borril"
TOKEN = "fake-release-token"


class FakeGitHub:
    def __init__(self) -> None:
        self.releases: dict[int, dict] = {}
        self.tags: set[str] = set()
        self.next_id = 1
        self.auth_headers: set[str | None] = set()
        self.first_create: dict | None = None
        self.lock = threading.Lock()
        self.passed: list[str] = []
        self.private: bool | None = True
        self.down = False

    def handler(self) -> type[BaseHTTPRequestHandler]:
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args: object) -> None:
                pass

            def reply(self, code: int, payload: object | None = None) -> None:
                body = json.dumps(payload).encode() if payload is not None else b""
                self.send_response(code)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def body(self) -> bytes:
                return self.rfile.read(int(self.headers.get("Content-Length", 0)))

            def route(self, method: str) -> None:
                with fake.lock:
                    fake.auth_headers.add(self.headers.get("Authorization"))
                    fake.dispatch(self, method)

            def do_GET(self) -> None:
                self.route("GET")

            def do_POST(self) -> None:
                self.route("POST")

            def do_PATCH(self) -> None:
                self.route("PATCH")

            def do_DELETE(self) -> None:
                self.route("DELETE")

        return Handler

    def dispatch(self, handler, method: str) -> None:
        path = handler.path
        if self.down:
            handler.reply(503, {})
            return
        if method == "GET" and path == REPO_PATH:
            handler.reply(200, {"private": self.private})
            return
        if path == REPO_PATH + (
            "/actions/workflows/ci.yml/runs"
            "?branch=master&event=push&status=success&per_page=1"
        ):
            runs = [{"head_sha": sha} for sha in self.passed[:1]]
            handler.reply(200, {"workflow_runs": runs})
            return
        if method == "GET" and path.startswith(REPO_PATH + "/git/ref/tags/"):
            found = path.rsplit("/", 1)[1] in self.tags
            handler.reply(200 if found else 404, {})
            return
        if method == "GET" and path.startswith(REPO_PATH + "/releases/tags/"):
            tag = path.rsplit("/", 1)[1]
            hits = [
                r
                for r in self.releases.values()
                if r["tag_name"] == tag and not r["draft"]
            ]
            handler.reply(200 if hits else 404, hits[0] if hits else {})
            return
        if method == "POST" and path == REPO_PATH + "/releases":
            data = json.loads(handler.body())
            self.first_create = self.first_create or dict(data)
            release_id = self.next_id
            self.next_id += 1
            data.update(id=release_id, assets=[], created_at="2020-01-01T00:00:00Z")
            self.releases[release_id] = data
            handler.reply(201, data)
            return
        match = re.match(REPO_PATH + r"/releases/(\d+)/assets\?name=(.*)", path)
        if method == "POST" and match:
            release = self.releases[int(match[1])]
            release["assets"].append(match[2])
            handler.body()
            handler.reply(201, {})
            return
        match = re.match(REPO_PATH + r"/releases/(\d+)$", path)
        if match and method == "PATCH":
            release = self.releases[int(match[1])]
            release.update(json.loads(handler.body()))
            release["published_at"] = "2026-12-%02dT00:00:00Z" % release["id"]
            self.tags.add(release["tag_name"])
            handler.reply(200, release)
            return
        if match and method == "DELETE":
            del self.releases[int(match[1])]
            handler.reply(204)
            return
        match = re.match(REPO_PATH + r"/releases\?per_page=100&page=(\d+)", path)
        if method == "GET" and match:
            page = int(match[1])
            ordered = sorted(self.releases.values(), key=lambda r: r["tag_name"])
            listed = [
                {k: v for k, v in r.items() if k != "assets"}
                for r in ordered[(page - 1) * 100 : page * 100]
            ]
            handler.reply(200, listed)
            return
        match = re.match(REPO_PATH + r"/git/refs/tags/(.*)", path)
        if method == "DELETE" and match:
            self.tags.discard(match[1])
            handler.reply(204)
            return
        handler.reply(404, {"path": path, "method": method})


@unittest.skipUnless(
    shutil.which("bash") and shutil.which("curl") and shutil.which("jq"),
    "needs bash, curl and jq",
)
class GithubReleaseScriptTest(unittest.TestCase):
    def setUp(self) -> None:
        self.fake = FakeGitHub()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self.fake.handler())
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.assets = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.assets)
        for name in ("borril.tar.gz", "SHA256SUMS"):
            (self.assets / name).write_text(name)

    def run_script(self, *args: str) -> subprocess.CompletedProcess[str]:
        url = f"http://127.0.0.1:{self.server.server_port}"
        env = dict(
            os.environ,
            GH_TOKEN=TOKEN,
            GITHUB_REPOSITORY="acme/borril",
            GITHUB_API_URL=url,
            GITHUB_UPLOADS_URL=url,
        )
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def test_a_release_is_immutable(self) -> None:
        result = self.run_script("absent", "v0.2")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        result = self.run_script(
            "publish", "v0.2", "a" * 40, "Borril 0.2.0", "release", str(self.assets)
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        (release,) = self.fake.releases.values()
        self.assertFalse(release["draft"])
        self.assertFalse(release["prerelease"])
        self.assertEqual(release["target_commitish"], "a" * 40)
        self.assertEqual(release["make_latest"], "true")
        self.assertNotIn("make_latest", self.fake.first_create or {})
        self.assertEqual(sorted(release["assets"]), ["SHA256SUMS", "borril.tar.gz"])

        result = self.run_script("absent", "v0.2")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("immutable", result.stdout + result.stderr)
        result = self.run_script(
            "publish", "v0.2", "b" * 40, "again", "release", str(self.assets)
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.fake.releases), 1)

        self.fake.tags.add("v0.3")
        result = self.run_script("absent", "v0.3")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tag", result.stdout + result.stderr)
        self.assertEqual(self.fake.auth_headers, {f"Bearer {TOKEN}"})

    def test_prune_keeps_the_newest_prereleases_and_every_release(self) -> None:
        self.run_script(
            "publish", "v0.2", "f" * 40, "Borril 0.2.0", "release", str(self.assets)
        )
        tags = ["v0.2.%07x" % (0xA000000 + i) for i in range(6)]
        tags += ["v0.2.1-nightly.%07x" % (0xB000000 + i) for i in range(7)]
        for tag in ["v0.3.0-rc.1", *tags]:
            result = self.run_script(
                "publish", tag, "c" * 40, tag, "prerelease", str(self.assets)
            )
            self.assertEqual(result.returncode, 0, result.stderr)

        result = self.run_script(
            "publish", tags[-1], "c" * 40, "again", "prerelease", str(self.assets)
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("already published", result.stdout + result.stderr)

        result = self.run_script("prune")
        self.assertEqual(result.returncode, 0, result.stderr)
        left = sorted(r["tag_name"] for r in self.fake.releases.values())
        self.assertEqual(left, sorted(["v0.2", "v0.3.0-rc.1", *tags[3:]]))
        self.assertEqual(self.fake.tags, set(left))

    def test_a_nightly_takes_the_newest_commit_that_passed_ci(self) -> None:
        self.assertNotEqual(self.run_script("passed").returncode, 0)
        self.fake.passed = ["a" * 40, "b" * 40]
        self.assertEqual(self.run_script("passed").stdout.strip(), "a" * 40)

    def test_a_nightly_knows_what_is_published(self) -> None:
        tag = "v0.2.1-nightly.aaaaaaa"
        self.assertEqual(self.run_script("published", tag).stdout.strip(), "false")
        self.run_script("publish", tag, "a" * 40, tag, "prerelease", str(self.assets))
        self.assertEqual(self.run_script("published", tag).stdout.strip(), "true")
        self.fake.down = True
        self.assertNotEqual(self.run_script("published", tag).returncode, 0)

    def test_only_a_repository_known_to_be_public_counts_as_public(self) -> None:
        for private, shown in ((False, "public"), (True, "private"), (None, "private")):
            self.fake.private = private
            self.assertEqual(self.run_script("visibility").stdout.strip(), shown)

    def test_prerelease_tag_names_the_next_patch_and_the_short_sha(self) -> None:
        for version, tag in (("0.4.0", "v0.4.1"), ("0.4.9", "v0.4.10")):
            result = self.run_script("prerelease-tag", version, "1234567" + "0" * 33)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), f"{tag}-nightly.1234567")

        for version, sha in (("0.4.0", "not-a-sha"), ("0.4", "d6e33da" + "0" * 33)):
            result = self.run_script("prerelease-tag", version, sha)
            self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
