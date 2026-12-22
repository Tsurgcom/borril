from __future__ import annotations

import json
import runpy
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from datetime import timedelta
from pathlib import Path
from typing import Any

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer
from test_tools_and_skills import text_reply, tool_use, write_skill

from borril import (
    Agent,
    BorrilClient,
    BorrilRpcError,
    Concurrency,
    Plugin,
    ProviderSpec,
    Skill,
    Tool,
    ToolArgumentError,
    WasmPlugin,
    command,
    tool,
)
from borril.plugins import resolve_plugins

WASM_FIXTURE = (
    Path(__file__).resolve().parents[3]
    / "crates"
    / "borril-plugins"
    / "tests"
    / "fixtures"
    / "unit_convert.wasm"
)


def tool_results(body: dict) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for message in body.get("messages", []):
        content = message.get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if block.get("type") == "tool_result":
                out[block["tool_use_id"]] = block.get("content")
    return out


def tool_uses(calls: list[tuple[str, str, dict]]) -> str:
    events = [
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":20}}}\n\n'
    ]
    for index, (call_id, name, args) in enumerate(calls):
        partial = json.dumps(json.dumps(args))
        events.append(
            "event: content_block_start\n"
            f'data: {{"type":"content_block_start","index":{index},"content_block":{{"type":"tool_use","id":"{call_id}","name":"{name}","input":{{}}}}}}\n\n'
            "event: content_block_delta\n"
            f'data: {{"type":"content_block_delta","index":{index},"delta":{{"type":"input_json_delta","partial_json":{partial}}}}}\n\n'
            "event: content_block_stop\n"
            f'data: {{"type":"content_block_stop","index":{index}}}\n\n'
        )
    events.append(
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )
    return "".join(events)


def mock_provider(server: MockSseServer) -> ProviderSpec:
    return ProviderSpec(
        id="anthropic_mock",
        kind="anthropic",
        base_url=server.base_url,
        api_key="sk-mock",
    )


def bwrap_works() -> bool:
    if shutil.which("bwrap") is None:
        return False
    probe = subprocess.run(
        ["bwrap", "--unshare-all", "--ro-bind", "/", "/", "true"],
        capture_output=True,
    )
    return probe.returncode == 0


@tool
def add_note(text: str) -> str:
    """Save a note.

    Args:
        text: The note.
    """
    return f"saved: {text}"


class TestPluginDefinitions(unittest.TestCase):
    def test_wasm_paths_become_wasm_plugins(self) -> None:
        resolved = resolve_plugins(["sandbox", "plugins/convert.wasm", "x.wasm"])
        self.assertEqual(resolved[0], "sandbox")
        self.assertIsInstance(resolved[1], WasmPlugin)
        self.assertTrue(Path(resolved[1].path).is_absolute())
        self.assertTrue(resolved[2].path.endswith("/x.wasm"))
        with self.assertRaises(ValueError):
            resolve_plugins(["a.wasm", "./a.wasm"])

    def test_wasm_plugin_limits_are_checked_and_sent(self) -> None:
        plugin = WasmPlugin(
            "x.wasm",
            fuel=10,
            memory_mb=2,
            timeout=timedelta(milliseconds=1500),
            max_output_bytes=100,
            max_concurrency=3,
        )
        self.assertEqual(
            plugin.to_wire(),
            {
                "path": plugin.path,
                "limits": {
                    "fuel": 10,
                    "memory_bytes": 2 * 1024 * 1024,
                    "timeout_ms": 1500,
                    "max_output_bytes": 100,
                    "max_concurrent_calls": 3,
                },
            },
        )
        self.assertEqual(WasmPlugin("x.wasm").to_wire(), {"path": plugin.path})
        self.assertEqual(
            WasmPlugin("x.wasm", timeout=0.0001).to_wire()["limits"],
            {"timeout_ms": 1},
        )
        for bad in (
            {"fuel": 0},
            {"fuel": -1},
            {"fuel": 1.5},
            {"fuel": True},
            {"memory_mb": 0},
            {"max_output_bytes": 0},
            {"max_concurrency": 0},
            {"timeout": 0},
            {"timeout": -2.0},
            {"timeout": float("inf")},
            {"timeout": timedelta(0)},
            {"timeout": "5"},
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                WasmPlugin("x.wasm", **bad)  # type: ignore[arg-type]

    def test_plugin_validates_its_name_and_wraps_tools(self) -> None:
        with self.assertRaises(ValueError):
            Plugin("Not Valid")

        def lookup(word: str) -> str:
            """Look a word up."""
            return word

        plugin = Plugin(
            "glossary",
            tools=[lookup],
            skills=[
                Skill(name="terms", description="Terms.", instructions="Use terms.")
            ],
            instructions="  Check the glossary.  ",
            description="Team words.",
        )
        self.assertEqual(
            plugin.to_wire(),
            {
                "name": "glossary",
                "description": "Team words.",
                "tools": ["lookup"],
                "skills": ["terms"],
                "pinned_skills": [],
                "instructions": "Check the glossary.",
            },
        )

    def test_skill_from_path_reads_text_resources(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = write_skill(
                Path(tmp), "pdf-forms", "name: pdf-forms\ndescription: Forms.", "Body."
            )
            (skill_dir / "references").mkdir()
            (skill_dir / "references" / "fields.md").write_text("FIELDS")
            (skill_dir / "references" / "image.png").write_bytes(b"\x89PNG")
            (skill_dir / "references" / ".hidden.md").write_text("hidden")
            (skill_dir / "assets" / "deep").mkdir(parents=True)
            (skill_dir / "assets" / "deep" / "data.json").write_text("{}")
            skill = Skill.from_path(skill_dir)
            self.assertEqual(
                skill.resources,
                {"assets/deep/data.json": "{}", "references/fields.md": "FIELDS"},
            )
            self.assertEqual(skill.to_wire()["resources"], skill.resources)
            self.assertEqual(hash(skill), hash(Skill.from_path(skill_dir)))

            (skill_dir / "references" / "link.md").symlink_to(
                skill_dir / "references" / "fields.md"
            )
            with self.assertRaises(ValueError):
                Skill.from_path(skill_dir)

        plain = Skill(name="plain", description="d", instructions="i")
        self.assertNotIn("resources", plain.to_wire())

    def test_from_path_loads_tools_instructions_and_skills(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "notes"
            root.mkdir()
            (root / "plugin.py").write_text(
                textwrap.dedent(
                    '''
                    """Note taking for agents.

                    More detail that is not part of the description.
                    """

                    from borril import tool


                    @tool
                    def add_note(text: str) -> str:
                        """Save a note."""
                        return text


                    def helper() -> None:
                        pass
                    '''
                )
            )
            (root / "INSTRUCTIONS.md").write_text("Write things down.\n")
            write_skill(
                root / "skills",
                "note-style",
                "name: note-style\ndescription: Note style.",
                "Keep notes short.",
            )
            plugin = Plugin.from_path(root)
            self.assertEqual(plugin.name, "notes")
            self.assertEqual(plugin.description, "Note taking for agents.")
            self.assertEqual([t.name for t in plugin.tools], ["add_note"])
            self.assertEqual(plugin.instructions, "Write things down.")
            self.assertEqual([s.name for s in plugin.skills], ["note-style"])

            resolved = resolve_plugins(["sandbox", str(root)])
            self.assertEqual(resolved[0], "sandbox")
            self.assertIsInstance(resolved[1], Plugin)
            with self.assertRaises(ValueError):
                resolve_plugins([str(root), plugin])
            with self.assertRaises(ValueError):
                resolve_plugins(["sandbox", "sandbox"])

            client = BorrilClient.local(borrild_bin=BORRILD_BIN)
            client.add_plugin(Plugin.from_path(root))
            client.add_plugin(Plugin.from_path(root))
            edited = Plugin("notes", instructions="Something else.")
            client.add_plugin(edited)
            self.assertIs(client._plugins["notes"], edited)

            explicit = Path(tmp) / "explicit"
            explicit.mkdir()
            (explicit / "plugin.py").write_text(
                "from borril import Plugin\nplugin = Plugin('custom-name')\n"
            )
            (explicit / "INSTRUCTIONS.md").write_text("ignored")
            loaded = Plugin.from_path(explicit)
            self.assertEqual(loaded.name, "custom-name")
            self.assertEqual(loaded.instructions, "")

    def test_dataclass_arguments_keep_their_types_however_the_file_is_loaded(
        self,
    ) -> None:
        source = textwrap.dedent(
            '''
            """Typed notes."""

            from __future__ import annotations

            from dataclasses import dataclass
            from enum import Enum

            from borril import tool


            class Priority(Enum):
                LOW = "low"
                HIGH = "high"


            @dataclass
            class Note:
                text: str
                priority: Priority


            @tool
            def add_note(note: Note) -> str:
                """Add a note."""
                return note.text
            '''
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "typed_notes"
            root.mkdir()
            (root / "plugin.py").write_text(source)
            self.addCleanup(sys.modules.pop, "borril_plugin_typed_notes", None)
            (from_plugin,) = Plugin.from_path(root).tools
            agent_file = Path(tmp) / "notes_agent.py"
            agent_file.write_text(source)
            from_runpy = runpy.run_path(str(agent_file), run_name="__borril_repl__")[
                "add_note"
            ]
            for loaded in (from_plugin, from_runpy):
                note = loaded.validate_and_coerce(
                    {"note": {"text": "x", "priority": "high"}}
                )["note"]
                self.assertEqual(note.priority.name, "HIGH")
                with self.assertRaisesRegex(ToolArgumentError, "note.text"):
                    loaded.validate_and_coerce(
                        {"note": {"text": 1, "priority": "high"}}
                    )


class TestPluginsOverStdio(unittest.IsolatedAsyncioTestCase):
    async def test_builtin_sandbox_writes_and_runs_a_file(self) -> None:
        if not bwrap_works():
            self.skipTest("bwrap cannot create namespaces here")
        mock_llm = MockSseServer(
            [
                tool_use(
                    "toolu_w",
                    "write_file",
                    {"path": "hello.sh", "content": "echo hello from $(pwd)\n"},
                ),
                tool_use("toolu_b", "bash", {"command": "bash hello.sh"}),
                text_reply("Ran it."),
            ]
        )
        await mock_llm.start()
        try:
            async with Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                instructions="Code carefully.",
                plugins=["sandbox"],
                provider=mock_provider(mock_llm),
                borrild_bin=BORRILD_BIN,
            ) as agent:
                reply = await agent.run("Write and run a script.")
                self.assertEqual(reply.text, "Ran it.")

                first = mock_llm.seen_bodies[0]
                names = [t["name"] for t in first["tools"]]
                for expected in ("bash", "read_file", "write_file", "edit_file"):
                    self.assertIn(expected, names)
                self.assertIn('<plugin name="sandbox">', first["system"][0]["text"])

                results = tool_results(mock_llm.seen_bodies[-1])
                written = json.dumps(results["toolu_w"])
                self.assertIn("bytes_written", written)
                ran = json.dumps(results["toolu_b"])
                self.assertIn("hello from /workspace", ran)
                self.assertIn("exit_code", ran)

                listed = await agent.client.registry_list(include=["plugins"])
                sandbox = next(p for p in listed["plugins"] if p["name"] == "sandbox")
                self.assertEqual(sandbox["source"], "builtin")
        finally:
            await mock_llm.stop()

    async def test_python_plugin_is_registered_once_for_many_agents(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_uses(
                    [
                        ("toolu_n", "add_note", {"text": "milk"}),
                        ("toolu_s", "load_skill", {"skill_id": "note-style"}),
                    ]
                ),
                text_reply("Noted."),
                text_reply("Second agent."),
            ]
        )
        await mock_llm.start()
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = write_skill(
                Path(tmp),
                "note-style",
                "name: note-style\ndescription: How to write notes.",
                "NOTE-BODY: keep notes short.",
            )
            (skill_dir / "references").mkdir()
            (skill_dir / "references" / "format.md").write_text("FORMAT-CONTENT")
            notes = Plugin(
                "notes",
                tools=[add_note],
                skills=[skill_dir],
                instructions="NOTES-INSTRUCTIONS: write things down.",
                description="Note taking.",
            )
            client = BorrilClient.local(borrild_bin=BORRILD_BIN)
            await client.connect()
            sent: list[str] = []
            original_rpc = client._rpc

            async def counting_rpc(
                method: str, params: Any, *args: Any, **kw: Any
            ) -> Any:
                sent.append(method)
                return await original_rpc(method, params, *args, **kw)

            client._rpc = counting_rpc  # type: ignore[method-assign]
            try:
                first = Agent(
                    name="a370",
                    model="anthropic_mock/claude-sonnet-4-5",
                    plugins=[notes],
                    provider=mock_provider(mock_llm),
                    client=client,
                )
                second = Agent(
                    name="a376",
                    model="anthropic_mock/claude-sonnet-4-5",
                    plugins=[notes],
                    client=client,
                )
                await first.start()
                await second.start()
                self.assertEqual(sent.count("registry.register_plugin"), 1)

                reply = await first.run("Remember milk.")
                self.assertEqual(reply.text, "Noted.")
                body = mock_llm.seen_bodies[0]
                self.assertIn("add_note", [t["name"] for t in body["tools"]])
                self.assertIn("NOTES-INSTRUCTIONS", json.dumps(body["system"]))
                self.assertNotIn("NOTE-BODY", json.dumps(body["system"]))

                results = tool_results(mock_llm.seen_bodies[1])
                self.assertIn("saved: milk", json.dumps(results["toolu_n"]))
                loaded = json.dumps(results["toolu_s"])
                self.assertIn("NOTE-BODY", loaded)
                self.assertIn("references/format.md", loaded)
                self.assertNotIn("FORMAT-CONTENT", loaded)

                reply = await second.run("Hi.")
                self.assertEqual(reply.text, "Second agent.")
                self.assertIn(
                    "NOTES-INSTRUCTIONS", json.dumps(mock_llm.seen_bodies[-1]["system"])
                )

                listed = await client.registry_list(include=["plugins", "skills"])
                plugin = next(p for p in listed["plugins"] if p["name"] == "notes")
                self.assertEqual(plugin["source"], "host")
                self.assertEqual(plugin["tools"], ["add_note"])
                skill = next(s for s in listed["skills"] if s["id"] == "note-style")
                self.assertEqual(skill["resources"], ["references/format.md"])
            finally:
                await client.close()
                await mock_llm.stop()

    async def test_two_different_tools_or_skills_of_one_name_fail_at_start(
        self,
    ) -> None:
        def lookup(reply: str) -> Tool:
            def run() -> str:
                """Look something up."""
                return reply

            return tool(run, name="lookup")

        def style(instructions: str) -> Skill:
            return Skill("style", "Style.", instructions)

        def notes(**options: Any) -> Plugin:
            return Plugin("notes", **options)

        def go() -> str:
            """Go."""
            return "x"

        cases: list[tuple[dict[str, Any], str]] = [
            (
                {"tools": [lookup("a"), lookup("b")]},
                "^two different tools are named 'lookup', both from the agent's tools; "
                "give one tool",
            ),
            (
                {"tools": [lookup("a")], "plugins": [notes(tools=[lookup("b")])]},
                "^two different tools are named 'lookup', from the agent's tools and "
                "from plugin 'notes'",
            ),
            (
                {
                    "plugins": [
                        notes(tools=[lookup("a")]),
                        Plugin("orders", tools=[lookup("b")]),
                    ]
                },
                "from plugin 'notes' and from plugin 'orders'",
            ),
            (
                {
                    "commands": [command(name="go")(go)],
                    "tools": [tool(name="command__go")(lookup("a"))],
                },
                "'command__go', from the agent's tools and from command '/go'",
            ),
            (
                {
                    "skills": [style("A.")],
                    "plugins": [notes(pinned_skills=[style("B.")])],
                },
                "^two different skills are named 'style', from the agent's skills and "
                "from plugin 'notes'",
            ),
        ]
        for options, message in cases:
            with self.subTest(message):
                agent = Agent(
                    model="anthropic/claude-sonnet-4-5",
                    borrild_bin=BORRILD_BIN,
                    **options,
                )
                with self.assertRaisesRegex(ValueError, message):
                    await agent.start()

    async def test_listing_the_same_tool_or_skill_twice_is_fine(self) -> None:
        def ping() -> str:
            """Ping."""
            return "pong"

        def style() -> Skill:
            return Skill("style", "Style.", "A.")

        async with Agent(
            model="anthropic/claude-sonnet-4-5",
            tools=[add_note, add_note, ping, ping],
            skills=[style()],
            plugins=[Plugin("notes", tools=[add_note], skills=[style()])],
            provider=ProviderSpec.scripted(
                "anthropic", [[("add_note", {"text": "milk"})], "Done."]
            ),
            borrild_bin=BORRILD_BIN,
        ) as agent:
            self.assertEqual((await agent.run("Note.")).text, "Done.")

    async def test_agents_sharing_a_client_can_use_the_same_plugin_directory(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_1", "add_note", {"text": "milk"}),
                text_reply("One."),
                tool_use("toolu_2", "add_note", {"text": "eggs"}),
                text_reply("Two."),
            ]
        )
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()

        def write(root: Path, prefix: str) -> Path:
            root.mkdir(parents=True, exist_ok=True)
            (root / "plugin.py").write_text(
                "from borril import tool\n\n\n@tool\ndef add_note(text: str) -> str:\n"
                f'    """Save a note."""\n    return "{prefix}: " + text\n',
                encoding="utf-8",
            )
            return root

        def agent(name: str, **options: Any) -> Agent:
            return Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                name=name,
                client=client,
                **options,
            )

        with tempfile.TemporaryDirectory() as tmp:
            try:
                root = write(Path(tmp) / "notes", "saved")
                loaded = Plugin.from_path(root)
                first = await agent(
                    "a1", plugins=[root], provider=mock_provider(mock_llm)
                ).start()
                second = await agent("a2", plugins=[loaded]).start()
                await agent("a3", plugins=[loaded]).start()
                await first.start()
                self.assertEqual((await first.run("Milk.")).text, "One.")
                write(root, "kept")
                await second.start()
                self.assertEqual((await second.run("Eggs.")).text, "Two.")
                for index, saved in ((1, "saved: milk"), (3, "kept: eggs")):
                    results = tool_results(mock_llm.seen_bodies[index])
                    self.assertIn(saved, json.dumps(results))

                other = write(Path(tmp) / "other", "saved")
                for options in ({"plugins": [other]}, {"tools": [add_note]}):
                    with self.assertRaisesRegex(
                        ValueError, "'add_note', from another agent"
                    ):
                        await agent("a4", **options).start()
            finally:
                await client.close()
                await mock_llm.stop()

    async def test_an_edited_plugin_on_a_shared_client_is_a_new_version(
        self,
    ) -> None:
        mock_llm = MockSseServer([text_reply("First."), text_reply("Third.")])
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()
        sent: list[str] = []
        original_rpc = client._rpc

        async def counting_rpc(method: str, params: Any, *args: Any, **kw: Any) -> Any:
            sent.append(method)
            return await original_rpc(method, params, *args, **kw)

        client._rpc = counting_rpc  # type: ignore[method-assign]

        def notes(instructions: str, note_tool: Any = add_note) -> Plugin:
            return Plugin("notes", tools=[note_tool], instructions=instructions)

        try:
            first = await Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                name="first",
                plugins=[notes("NOTES-v1")],
                provider=mock_provider(mock_llm),
                client=client,
            ).start()
            await Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                name="second",
                plugins=[notes("NOTES-v2")],
                client=client,
            ).start()
            third = await Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                name="third",
                plugins=[notes("NOTES-v2")],
                client=client,
            ).start()
            self.assertEqual(sent.count("registry.register_plugin"), 2)

            exclusive = tool(add_note.fn, concurrency=Concurrency.EXCLUSIVE)
            await Agent(
                model="anthropic_mock/claude-sonnet-4-5",
                name="fourth",
                plugins=[notes("NOTES-v2", exclusive)],
                client=client,
            ).start()
            self.assertEqual(sent.count("registry.register_plugin"), 3)

            reply = await first.run("Hi.")
            self.assertEqual(reply.text, "First.")
            self.assertIn("NOTES-v1", json.dumps(mock_llm.seen_bodies[0]["system"]))
            reply = await third.run("Hi.")
            self.assertEqual(reply.text, "Third.")
            system = json.dumps(mock_llm.seen_bodies[1]["system"])
            self.assertIn("NOTES-v2", system)
            self.assertNotIn("NOTES-v1", system)
        finally:
            await client.close()
            await mock_llm.stop()

    async def test_start_reads_skill_and_plugin_paths_again(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_1", "add_note", {"text": "milk"}),
                text_reply("One."),
                tool_use("toolu_2", "add_note", {"text": "eggs"}),
                text_reply("Two."),
            ]
        )
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def write(version: str) -> None:
                files = {
                    "pinned/house-style/SKILL.md": "---\nname: house-style\n"
                    f"description: Style.\n---\nPINNED-{version}",
                    "skills/guide/SKILL.md": "---\nname: guide\n"
                    f"description: Guide {version}.\n---\nGUIDE-{version}",
                    "notes/INSTRUCTIONS.md": f"NOTES-{version}",
                    "notes/plugin.py": textwrap.dedent(
                        f'''
                        from borril import tool


                        @tool
                        def add_note(text: str) -> str:
                            """Save a note.

                            Args:
                                text: The note.
                            """
                            return "saved-{version}: " + text
                        '''
                    ),
                }
                for path, text in files.items():
                    (root / path).parent.mkdir(parents=True, exist_ok=True)
                    (root / path).write_text(text, encoding="utf-8")

            try:
                write("v0")
                agent = Agent(
                    model="anthropic_mock/claude-sonnet-4-5",
                    name="noter",
                    skills=[root / "skills"],
                    pinned_skills=[Skill.from_path(root / "pinned" / "house-style")],
                    plugins=[Plugin.from_path(root / "notes")],
                    provider=mock_provider(mock_llm),
                    client=client,
                )
                write("v1")
                await agent.start()
                reply = await agent.session("u1").run("Remember milk.")
                self.assertEqual(reply.text, "One.")
                first = json.dumps(mock_llm.seen_bodies[0])
                for marker in ("PINNED-v1", "NOTES-v1", "Guide v1."):
                    self.assertIn(marker, first)
                self.assertNotIn("v0", first)
                results = tool_results(mock_llm.seen_bodies[1])
                self.assertIn("saved-v1: milk", json.dumps(results["toolu_1"]))

                await agent.close()
                write("v2")
                write_skill(
                    root / "skills",
                    "extra",
                    "name: extra\ndescription: Added later.",
                    "EXTRA",
                )
                await agent.start()
                reply = await agent.session("u2").run("Remember eggs.")
                self.assertEqual(reply.text, "Two.")
                second = json.dumps(mock_llm.seen_bodies[2])
                for marker in ("PINNED-v2", "NOTES-v2", "Guide v2.", "Added later."):
                    self.assertIn(marker, second)
                self.assertNotIn("v1", second)
                results = tool_results(mock_llm.seen_bodies[3])
                self.assertIn("saved-v2: eggs", json.dumps(results["toolu_2"]))
            finally:
                await client.close()
                await mock_llm.stop()

    async def test_wasm_plugin_from_a_path_is_shared_and_called(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_c", "convert", {"value": 10, "from": "kg", "to": "lb"}),
                text_reply("About 22 lb."),
                text_reply("Second agent."),
            ]
        )
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()
        sent: list[str] = []
        original_rpc = client._rpc

        async def counting_rpc(method: str, params: Any, *args: Any, **kw: Any) -> Any:
            sent.append(method)
            return await original_rpc(method, params, *args, **kw)

        client._rpc = counting_rpc  # type: ignore[method-assign]
        try:
            first = Agent(
                name="a582",
                model="anthropic_mock/claude-sonnet-4-5",
                plugins=[str(WASM_FIXTURE)],
                provider=mock_provider(mock_llm),
                client=client,
            )
            second = Agent(
                name="a588",
                model="anthropic_mock/claude-sonnet-4-5",
                plugins=[WasmPlugin(WASM_FIXTURE)],
                client=client,
            )
            await first.start()
            await second.start()
            self.assertEqual(sent.count("registry.load_wasm_plugin"), 2)
            self.assertEqual(first.plugins[0].name, "unit-convert")
            self.assertEqual(second.plugins[0].name, "unit-convert")

            reply = await first.run("How many pounds is 10 kg?")
            self.assertEqual(reply.text, "About 22 lb.")
            body = mock_llm.seen_bodies[0]
            self.assertIn("convert", [t["name"] for t in body["tools"]])
            self.assertIn("Use the convert tool", json.dumps(body["system"]))
            converted = json.dumps(tool_results(mock_llm.seen_bodies[1])["toolu_c"])
            self.assertIn("22.046226218", converted)

            reply = await second.run("Hi.")
            self.assertEqual(reply.text, "Second agent.")

            listed = await client.registry_list(include=["plugins"])
            plugin = next(p for p in listed["plugins"] if p["name"] == "unit-convert")
            self.assertEqual(plugin["source"], "wasm")
            self.assertEqual(plugin["tools"], ["convert", "list_units"])

            with tempfile.TemporaryDirectory() as tmp:
                bogus = Path(tmp) / "bogus.wasm"
                bogus.write_bytes(b"not wasm")
                with self.assertRaises(BorrilRpcError):
                    await client.load_wasm_plugin(bogus)
        finally:
            await client.close()
            await mock_llm.stop()

    async def test_wasm_plugin_limits_reach_the_daemon(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_l", "list_units", {}),
                text_reply("Too many units."),
                tool_use("toolu_m", "list_units", {}),
                text_reply("Plenty of units."),
            ]
        )
        await mock_llm.start()
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        await client.connect()
        sent: list[str] = []
        original_rpc = client._rpc

        async def counting_rpc(method: str, params: Any, *args: Any, **kw: Any) -> Any:
            sent.append(method)
            return await original_rpc(method, params, *args, **kw)

        client._rpc = counting_rpc  # type: ignore[method-assign]
        try:
            limited = WasmPlugin(
                WASM_FIXTURE,
                fuel=500_000_000,
                memory_mb=32,
                timeout=timedelta(seconds=5),
                max_output_bytes=100,
                max_concurrency=2,
            )
            agent = Agent(
                name="a653",
                model="anthropic_mock/claude-sonnet-4-5",
                plugins=[limited],
                provider=mock_provider(mock_llm),
                client=client,
            )
            await agent.start()
            self.assertEqual(limited.name, "unit-convert")
            reply = await agent.run("Which units do you know?")
            self.assertEqual(reply.text, "Too many units.")
            listed = json.dumps(tool_results(mock_llm.seen_bodies[1])["toolu_l"])
            self.assertIn("more than the 100 byte limit", listed)

            same = WasmPlugin(
                WASM_FIXTURE,
                fuel=500_000_000,
                memory_mb=32,
                timeout=5,
                max_output_bytes=100,
                max_concurrency=2,
            )
            await client.load_wasm_plugin(same)
            self.assertEqual(same.name, "unit-convert")

            relaxed = await client.load_wasm_plugin(WasmPlugin(WASM_FIXTURE))
            self.assertEqual(relaxed.name, "unit-convert")
            self.assertEqual(sent.count("registry.load_wasm_plugin"), 3)
            later = Agent(
                name="a680",
                model="anthropic_mock/claude-sonnet-4-5",
                plugins=[WasmPlugin(WASM_FIXTURE)],
                client=client,
            )
            await later.start()
            reply = await later.run("Which units now?")
            self.assertEqual(reply.text, "Plenty of units.")
            units = json.dumps(tool_results(mock_llm.seen_bodies[3])["toolu_m"])
            self.assertIn("km", units)
            self.assertNotIn("byte limit", units)
            with self.assertRaises(BorrilRpcError) as absurd:
                await client.load_wasm_plugin(WasmPlugin(WASM_FIXTURE, fuel=10**15))
            self.assertIn("fuel must be between", str(absurd.exception))
        finally:
            await client.close()
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
