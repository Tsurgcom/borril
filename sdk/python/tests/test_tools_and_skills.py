from __future__ import annotations

import asyncio
import json
import signal
import tempfile
import threading
import unittest
import uuid
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Any, Literal, Optional, Union

from test_borril_uds_e2e import BORRILD_BIN, MockSseServer, spawn_borrild

from borril import (
    Agent,
    BorrilClient,
    Concurrency,
    ModelPolicy,
    ModelRef,
    Plugin,
    Port,
    ProviderSpec,
    Skill,
    Template,
    Tool,
    ToolArgumentError,
    ToolResult,
    Trust,
    tool,
)

if TYPE_CHECKING:
    from borril import ToolContext


@dataclass
class _Tree:
    name: str
    children: list[_Tree] = field(default_factory=list)


def text_reply(text: str) -> str:
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":20}}}\n\n'
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{json.dumps(text)}}}}}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def tool_use(call_id: str, name: str, args: dict) -> str:
    partial = json.dumps(json.dumps(args))
    return (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"usage":{"input_tokens":20}}}\n\n'
        "event: content_block_start\n"
        f'data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{call_id}","name":"{name}","input":{{}}}}}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{partial}}}}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def write_skill(root: Path, dirname: str, frontmatter: str, body: str) -> Path:
    skill_dir = root / dirname
    skill_dir.mkdir(parents=True)
    (skill_dir / "SKILL.md").write_text(
        f"---\n{frontmatter}\n---\n{body}", encoding="utf-8"
    )
    return skill_dir


class TestToolDescriptions(unittest.TestCase):
    def test_docstring_gives_description_and_google_args(self) -> None:
        @tool
        def search(query: str, limit: int = 5) -> list:
            """Search the knowledge base.

            Returns the best matching notes first.

            Args:
                query (str): Words to look for. Quoted phrases
                    match exactly.
                limit: Most results to return.

            Returns:
                Matching notes.
            """
            return []

        self.assertEqual(
            search.description,
            "Search the knowledge base.\n\nReturns the best matching notes first.",
        )
        props = search.params_schema["properties"]
        self.assertEqual(
            props["query"]["description"],
            "Words to look for. Quoted phrases match exactly.",
        )
        self.assertEqual(
            props["limit"],
            {"type": "integer", "description": "Most results to return.", "default": 5},
        )
        self.assertEqual(search.params_schema["required"], ["query"])

    def test_annotated_parameter_descriptions(self) -> None:
        @tool
        def book(
            room: Annotated[str, "Room name."],
            seats: Optional[Annotated[int, "Seats needed."]] = None,
            minutes: Annotated[Optional[int], "Meeting length."] = None,
            floor: Annotated[int, "From the annotation."] = 1,
        ) -> str:
            """Book a meeting room.

            Args:
                floor: From the docstring.
            """
            return room

        props = book.params_schema["properties"]
        self.assertEqual(props["room"], {"type": "string", "description": "Room name."})
        self.assertEqual(props["seats"]["type"], "integer")
        self.assertEqual(props["seats"]["description"], "Seats needed.")
        self.assertEqual(props["minutes"]["type"], "integer")
        self.assertEqual(props["minutes"]["description"], "Meeting length.")
        self.assertEqual(props["floor"]["description"], "From the annotation.")
        self.assertEqual(book.params_schema["required"], ["room"])

        self.assertEqual(
            book.validate_and_coerce({"room": "Oak", "seats": 4, "minutes": None}),
            {"room": "Oak", "seats": 4, "minutes": None},
        )
        with self.assertRaises(ToolArgumentError):
            book.validate_and_coerce({"room": "Oak", "seats": "four"})
        with self.assertRaises(ToolArgumentError):
            book.validate_and_coerce({"room": 7})

    def test_tool_options_bare_and_called(self) -> None:
        def fetch_page(url: str) -> str:
            """Fetch a web page."""
            return url

        bare = tool(fetch_page)
        self.assertIsInstance(bare, Tool)
        self.assertEqual(bare.name, "fetch_page")
        self.assertEqual(bare.concurrency, "read_only_parallel")
        self.assertFalse(bare.approval)

        configured = tool(
            name="fetch",
            description="Fetch a URL.",
            concurrency=Concurrency.EXCLUSIVE,
            trust=Trust.UNTRUSTED_EXTERNAL,
            approval=True,
            timeout_ms=5_000,
        )(bare)
        self.assertEqual(configured.name, "fetch")
        self.assertEqual(configured.description, "Fetch a URL.")
        self.assertEqual(configured.concurrency, "exclusive")
        self.assertIs(configured.trust, Trust.UNTRUSTED_EXTERNAL)
        self.assertTrue(configured.approval)
        self.assertEqual(configured.timeout_ms, 5_000)
        self.assertEqual(configured("https://x"), "https://x")

    def test_client_and_group_decorators_register_tools(self) -> None:
        client = BorrilClient("/nonexistent.sock")

        @client.tool
        def ping() -> str:
            """Reply with pong."""
            return "pong"

        @client.tool(approval=True)
        def wipe() -> str:
            """Erase everything."""
            return "gone"

        notes = client.tool_group("notes")

        @notes.tool
        def add(title: str) -> str:
            """Add a note."""
            return title

        @notes.tool(name="drop")
        def remove(title: str) -> str:
            """Remove a note."""
            return title

        self.assertIsInstance(ping, Tool)
        self.assertEqual(ping(), "pong")
        self.assertTrue(wipe.approval)
        self.assertEqual(add.name, "notes_add")
        self.assertEqual(remove.name, "notes_drop")
        self.assertEqual(notes.tool_names, ["notes_add", "notes_drop"])
        self.assertEqual(
            sorted(client._tools), ["notes_add", "notes_drop", "ping", "wipe"]
        )

    def test_rewrapping_a_tool_keeps_its_settings(self) -> None:
        @tool(approval=True, concurrency=Concurrency.EXCLUSIVE, timeout_ms=1_000)
        def purge(scope: str) -> str:
            """Purge cached data."""
            return scope

        client = BorrilClient("/nonexistent.sock")
        self.assertIs(client.tool(purge), purge)
        grouped = client.tool_group("cache").tool(purge)
        renamed = tool(name="purge_all")(purge)
        for wrapped in (grouped, renamed):
            self.assertTrue(wrapped.approval)
            self.assertEqual(wrapped.concurrency, "exclusive")
            self.assertEqual(wrapped.timeout_ms, 1_000)
            self.assertEqual(wrapped.description, "Purge cached data.")
        self.assertEqual(grouped.name, "cache_purge")
        self.assertEqual(renamed.name, "purge_all")

    def test_a_context_imported_only_for_type_checkers_keeps_the_other_types(
        self,
    ) -> None:
        @tool
        def refund(ctx: ToolContext, order_id: str, amount_eur: float) -> str:
            """Refund an order."""
            return f"{amount_eur:.2f}"

        self.assertEqual(
            refund.params_schema["properties"],
            {"order_id": {"type": "string"}, "amount_eur": {"type": "number"}},
        )
        with self.assertRaisesRegex(ToolArgumentError, "order_id"):
            refund.validate_and_coerce({"order_id": 5, "amount_eur": 12})

    def test_a_tool_made_in_a_factory_resolves_its_local_types(self) -> None:
        def make() -> Tool:
            class Size(Enum):
                SMALL = "small"
                LARGE = "large"

            @dataclass
            class Box:
                label: str
                size: Size

            @tool
            def pack(box: Box) -> str:
                """Pack a box."""
                return box.label

            return pack

        pack = make()
        box_schema = pack.params_schema["properties"]["box"]
        self.assertEqual(box_schema["properties"]["label"], {"type": "string"})
        self.assertEqual(box_schema["properties"]["size"]["enum"], ["small", "large"])
        packed = pack.validate_and_coerce({"box": {"label": "a", "size": "large"}})
        self.assertEqual(packed["box"].size.value, "large")
        with self.assertRaisesRegex(ToolArgumentError, "box.label"):
            pack.validate_and_coerce({"box": {"label": 1, "size": "large"}})

    def test_tuple_items_are_checked_by_position_and_count(self) -> None:
        @tool
        def place(point: tuple[int, str], path: tuple[int, ...]) -> str:
            """Place a labelled point."""
            return ""

        point_schema = place.params_schema["properties"]["point"]
        self.assertEqual(
            point_schema["prefixItems"], [{"type": "integer"}, {"type": "string"}]
        )
        self.assertEqual((point_schema["minItems"], point_schema["maxItems"]), (2, 2))
        self.assertEqual(
            place.validate_and_coerce({"point": [1, "a"], "path": [1, 2, 3]}),
            {"point": (1, "a"), "path": (1, 2, 3)},
        )
        with self.assertRaisesRegex(ToolArgumentError, "exactly 2 items, got 1"):
            place.validate_and_coerce({"point": [1], "path": []})
        with self.assertRaisesRegex(ToolArgumentError, "exactly 2 items, got 3"):
            place.validate_and_coerce({"point": [1, "a", "b"], "path": []})
        with self.assertRaisesRegex(ToolArgumentError, r"point\[1\]"):
            place.validate_and_coerce({"point": [1, 2], "path": []})
        with self.assertRaisesRegex(ToolArgumentError, r"path\[1\]"):
            place.validate_and_coerce({"point": [1, "a"], "path": [1, "x"]})

    def test_null_is_accepted_wherever_a_union_includes_none(self) -> None:
        @dataclass
        class Query:
            key: int | str | None

        @tool
        def find(
            y: Union[int, str, None], query: Query, tags: dict[str, int | str | None]
        ) -> str:
            """Find."""
            return ""

        self.assertIn({"type": "null"}, find.params_schema["properties"]["y"]["anyOf"])
        found = find.validate_and_coerce(
            {"y": None, "query": {"key": None}, "tags": {"a": None, "b": 1}}
        )
        self.assertIsNone(found["y"])
        self.assertIsNone(found["query"].key)
        self.assertEqual(found["tags"], {"a": None, "b": 1})
        with self.assertRaisesRegex(ToolArgumentError, "did not match"):
            find.validate_and_coerce({"y": 1.5, "query": {"key": 1}, "tags": {}})

    def test_a_literal_takes_its_exact_values_and_enum_members(self) -> None:
        class Color(Enum):
            RED = "red"
            BLUE = "blue"

        @tool
        def paint(color: Literal[Color.RED], coats: Literal[1, 2] = 1) -> str:
            """Paint."""
            return ""

        properties = json.loads(json.dumps(paint.params_schema))["properties"]
        self.assertEqual(properties["color"], {"enum": ["red"], "type": "string"})
        found = paint.validate_and_coerce({"color": "red", "coats": 2})
        self.assertIs(found["color"], Color.RED)
        self.assertEqual(found["coats"], 2)
        coats = paint.validate_and_coerce({"color": "red", "coats": 1.0})["coats"]
        self.assertIs(type(coats), int)
        for args, message in (
            ({"color": "blue"}, r"'color' must be one of \['red'\], got 'blue'"),
            ({"color": "red", "coats": True}, r"one of \[1, 2\], got True"),
            ({"color": "red", "coats": 1.5}, r"one of \[1, 2\], got 1.5"),
        ):
            with self.assertRaisesRegex(ToolArgumentError, message):
                paint.validate_and_coerce(args)

    def test_null_is_accepted_from_a_described_or_literal_variant(self) -> None:
        @tool
        def find(
            who: Union[Annotated[Optional[str], "A name."], int],
            mode: Literal["fast", None],
            extra: Union[Any, int],
            strict: Union[str, int] = 1,
        ) -> str:
            """Find."""
            return ""

        nulls = {"who": None, "mode": None, "extra": None}
        self.assertEqual(find.validate_and_coerce(nulls), nulls)
        self.assertEqual(find.params_schema["properties"]["extra"], {})
        with self.assertRaisesRegex(ToolArgumentError, "'strict' cannot be null"):
            find.validate_and_coerce({**nulls, "strict": None})

    def test_null_shows_only_where_a_value_is_required(self) -> None:
        Day = Annotated[Optional[str], "Due date."]

        @dataclass
        class Task:
            due: Day  # type: ignore[valid-type]
            later: Day = None  # type: ignore[valid-type]

        def plan(due, inner, later, pair, by_name, days, task, anything, unset=None):
            """Plan."""

        plan.__annotations__.update(
            due=Day,
            inner=Optional[Annotated[str, "Due date."]],
            later=Optional[Day],
            pair=tuple[Day, int],
            by_name=dict[str, Day],
            days=list[Day],
            task=Task,
            anything=Optional[Any],
            unset=Day,
        )
        shown = {
            "anyOf": [{"type": "string"}, {"type": "null"}],
            "description": "Due date.",
        }
        short = {"type": "string", "description": "Due date."}
        schema = tool(plan).params_schema
        self.assertEqual(
            schema["properties"],
            {
                "due": shown,
                "inner": shown,
                "later": shown,
                "pair": {
                    "type": "array",
                    "prefixItems": [shown, {"type": "integer"}],
                    "minItems": 2,
                    "maxItems": 2,
                },
                "by_name": {"type": "object", "additionalProperties": shown},
                "days": {"type": "array", "items": shown},
                "task": {
                    "type": "object",
                    "properties": {"due": shown, "later": short},
                    "required": ["due"],
                },
                "anything": {},
                "unset": short,
            },
        )
        self.assertNotIn("unset", schema["required"])

    def test_bare_containers_are_arrays(self) -> None:
        @tool
        def keep(a: list, b: tuple, c: set) -> str:
            """Keep."""
            return ""

        self.assertEqual(
            keep.params_schema["properties"],
            {name: {"type": "array"} for name in "abc"},
        )
        self.assertEqual(
            keep.validate_and_coerce({"a": [1], "b": [1, "x"], "c": [1, 1]}),
            {"a": [1], "b": (1, "x"), "c": {1}},
        )
        with self.assertRaisesRegex(ToolArgumentError, "'a' must be a list, got str"):
            keep.validate_and_coerce({"a": "x", "b": [], "c": []})
        with self.assertRaisesRegex(ToolArgumentError, "'c' is invalid: .*unhashable"):
            keep.validate_and_coerce({"a": [], "b": [], "c": [{}]})

    def test_dataclass_arguments_follow_the_constructor(self) -> None:
        @dataclass
        class Span:
            start: int
            end: int
            length: int = field(init=False)

            def __post_init__(self) -> None:
                if self.end < self.start:
                    raise ValueError("end is before start")
                self.length = self.end - self.start

        @tool
        def cut(span: Union[Span, str]) -> str:
            """Cut."""
            return ""

        span_schema = cut.params_schema["properties"]["span"]["anyOf"][0]
        self.assertEqual(list(span_schema["properties"]), ["start", "end"])
        cutting = cut.validate_and_coerce({"span": {"start": 1, "end": 3}})
        self.assertEqual(cutting["span"].length, 2)
        for span, problem in (
            ({"start": 3, "end": 1}, "'span' is invalid: end is before start"),
            ({"start": 1, "end": 3, "length": 9}, "unexpected field 'length'"),
        ):
            with self.assertRaisesRegex(ToolArgumentError, problem):
                cut.validate_and_coerce({"span": span})

    def test_a_dataclass_that_contains_itself_needs_a_params_schema(self) -> None:
        def grow(tree: _Tree) -> str:
            """Grow."""
            return ""

        with self.assertRaisesRegex(TypeError, "'tree'.*contains itself.*params_sch"):
            tool(grow)
        grown = tool(params_schema={"type": "object"})(grow).validate_and_coerce(
            {"tree": {"name": "a", "children": [{"name": "b"}]}}
        )
        self.assertEqual(grown["tree"], _Tree("a", [_Tree("b")]))

    def test_model_definitions_move_to_the_root_their_references_use(self) -> None:
        def model(city: dict) -> type:
            class Person:
                @classmethod
                def model_json_schema(cls) -> dict:
                    return {
                        "$defs": {"City": city},
                        "type": "object",
                        "properties": {"home": {"$ref": "#/$defs/City"}},
                    }

            return Person

        old, new = {"type": "string"}, {"type": "object"}
        first, second = model(old), model(new)

        def move(a, b, c, d) -> str:
            """Move."""
            return ""

        move.__annotations__.update(a=first, b=list[first], c=second, d=second)  # type: ignore[valid-type]
        schema = tool(move).params_schema

        def home(node: dict) -> dict:
            self.assertNotIn("$defs", node)
            ref = node["properties"]["home"]["$ref"]
            return schema["$defs"][ref.removeprefix("#/$defs/")]

        props = schema["properties"]
        self.assertEqual(home(props["a"]), old)
        self.assertEqual(home(props["b"]["items"]), old)
        self.assertEqual(home(props["c"]), new)
        self.assertEqual(home(props["d"]), new)
        self.assertEqual(len(schema["$defs"]), 2)

    def test_an_unresolvable_annotation_fails_when_the_tool_is_made(self) -> None:
        with self.assertRaisesRegex(TypeError, "'Missing' of parameter 'item'"):

            @tool
            def stock(item: Missing) -> str:  # noqa: F821
                """Stock an item."""
                return ""


class TestToolInvocation(unittest.IsolatedAsyncioTestCase):
    async def test_sync_and_async_tools_with_and_without_context(self) -> None:
        loop_thread = threading.get_ident()
        seen: dict[str, object] = {}

        @tool
        def sync_tool(ctx, word: str) -> str:
            """Echo a word from a worker thread."""
            seen["sync_thread"] = threading.get_ident()
            seen["ctx"] = ctx
            return word.upper()

        @tool
        async def async_tool(word: str) -> str:
            """Echo a word on the event loop."""
            seen["async_thread"] = threading.get_ident()
            return word * 2

        self.assertNotIn("ctx", sync_tool.params_schema["properties"])
        self.assertEqual(await sync_tool.invoke("CTX", {"word": "hi"}), "HI")
        self.assertEqual(await async_tool.invoke("CTX", {"word": "hi"}), "hihi")
        self.assertEqual(seen["ctx"], "CTX")
        self.assertNotEqual(seen["sync_thread"], loop_thread)
        self.assertEqual(seen["async_thread"], loop_thread)

    async def test_a_large_integer_arrives_exactly(self) -> None:
        @tool
        def find(row: int) -> str:
            """Find a row."""
            return str(row)

        args = find.validate_and_coerce(json.loads('{"row": 9007199254740993}'))
        self.assertEqual(await find.invoke(None, args), "9007199254740993")

    async def test_a_sync_tool_that_raises_stop_iteration_fails_at_once(self) -> None:
        @tool
        def first(items: list[str]) -> str:
            """Return the first item."""
            return next(iter(items))

        with self.assertRaisesRegex(RuntimeError, "'first' raised StopIteration"):
            await asyncio.wait_for(first.invoke(None, {"items": []}), 5)


class TestTemplateTools(unittest.IsolatedAsyncioTestCase):
    @staticmethod
    def look(version: str) -> Tool:
        def look() -> str:
            """Look."""
            return version

        return tool(look)

    @staticmethod
    def template(*tools: Any) -> Template:
        return Template(
            id="a",
            persona="p",
            model_policy=ModelPolicy(primary=ModelRef(provider="sp", model="m")),
            allowed_tools=list(tools),
            ports=[Port(id="chat")],
        )

    async def test_a_templates_tools_replace_others_of_the_same_name(self) -> None:
        client = BorrilClient()
        sent: list[str] = []

        async def fake_rpc(method: str, params: dict[str, Any], **_kwargs: Any) -> Any:
            sent.append(method)
            return {"ok": True}

        client._rpc = fake_rpc  # type: ignore[method-assign]
        for version in ("v1", "v2"):
            await client.upsert_template(
                id="a", model="sp/m", instructions="", tools=[self.look(version)]
            )
            self.assertEqual(client._tools["look"].fn(), version)

        def look() -> str:
            """Look."""
            return "v3"

        held = tool(look, permission="ask")
        for item in (held, look, held):
            await client.upsert_template(
                id="a", model="sp/m", instructions="", tools=[item]
            )
            self.assertIs(client._tools["look"], held)
        self.assertEqual(sent.count("registry.register_tool"), 3)
        await client.register_template(self.template(self.look("v4")))
        self.assertEqual(client._tools["look"].fn(), "v4")
        self.assertEqual(sent.count("registry.register_tool"), 4)

    async def test_a_template_may_not_replace_an_agents_tool(self) -> None:
        provider = ProviderSpec.scripted("sp", [[("look", {})], "ok"])
        mine = self.look("mine")
        async with Agent(
            model="sp/m", tools=[mine], provider=provider, borrild_bin=BORRILD_BIN
        ) as agent:
            client = agent.client
            await client.upsert_template(id="a", model="sp/m", tools=[mine])
            for given in (self.look("other"), self.look("other").fn):
                with self.assertRaisesRegex(ValueError, "different tool named 'look'"):
                    await client.upsert_template(id="b", model="sp/m", tools=[given])
            with self.assertRaisesRegex(ValueError, "different tool named 'look'"):
                await client.register_template(self.template(self.look("other")))
            results = [
                event.content
                async for event in agent.stream("look")
                if isinstance(event, ToolResult)
            ]
        self.assertEqual(results, ["mine"])

    async def test_a_queued_template_brings_its_own_tools(self) -> None:
        client = BorrilClient.local(borrild_bin=BORRILD_BIN)
        client.add_provider(ProviderSpec.scripted("sp", [[("look", {})], "ok"]))
        client.add_template(self.template(self.look("seen")))
        async with client:
            events = [
                event async for event in client.dispatch_stream("a:u", "chat", "hi")
            ]
        results = [e.data["result"] for e in events if e.type == "tool.finished"]
        self.assertEqual(results, ["seen"])


class TestSkillFiles(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_from_path_parses_frontmatter(self) -> None:
        skill_dir = write_skill(
            self.root,
            "pdf-forms",
            "# comment\n"
            'name: "pdf-forms"\n'
            "description: >\n"
            "  Fill in PDF forms: text fields and\n"
            "  checkboxes. Use when given a form.\n"
            "license: Apache-2.0\n"
            "metadata:\n"
            "  name: not-the-name\n"
            "  description: nested",
            "\n# PDF forms\n\nRead every field before writing.\n",
        )
        skill = Skill.from_path(skill_dir)
        self.assertEqual(skill.name, "pdf-forms")
        self.assertEqual(
            skill.description,
            "Fill in PDF forms: text fields and checkboxes. Use when given a form.",
        )
        self.assertEqual(
            skill.instructions, "# PDF forms\n\nRead every field before writing."
        )
        self.assertEqual(Skill.from_path(skill_dir / "SKILL.md"), skill)

        plain = write_skill(
            self.root,
            "notes",
            "name: notes\ndescription: 'Keep tidy notes, it''s easy' # trailing",
            "Write short notes.",
        )
        self.assertEqual(
            Skill.from_path(plain).description, "Keep tidy notes, it's easy"
        )

    def test_discover_single_and_collection(self) -> None:
        write_skill(self.root, "beta", "name: beta\ndescription: Second.", "B.")
        write_skill(self.root, "alpha", "name: alpha\ndescription: First.", "A.")
        (self.root / "not-a-skill").mkdir()

        self.assertEqual([s.name for s in Skill.discover(self.root)], ["alpha", "beta"])
        self.assertEqual([s.name for s in Skill.discover(self.root / "beta")], ["beta"])
        self.assertEqual(
            [s.name for s in Skill.discover(self.root / "beta" / "SKILL.md")], ["beta"]
        )
        with self.assertRaisesRegex(ValueError, "no SKILL.md"):
            Skill.discover(self.root / "not-a-skill")

    def test_invalid_skill_files_are_rejected(self) -> None:
        cases = {
            "wrong-dir": ("name: other\ndescription: D.", "Body."),
            "Upper": ("name: Upper\ndescription: D.", "Body."),
            "no-desc": ("name: no-desc", "Body."),
            "empty-body": ("name: empty-body\ndescription: D.", "\n"),
            "colon": ("name: colon\ndescription: Use when: asked.", "Body."),
        }
        for dirname, (frontmatter, body) in cases.items():
            with self.subTest(dirname):
                skill_dir = write_skill(self.root, dirname, frontmatter, body)
                with self.assertRaises(ValueError):
                    Skill.from_path(skill_dir)

        bare = self.root / "bare"
        bare.mkdir()
        (bare / "SKILL.md").write_text("name: bare\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "frontmatter"):
            Skill.from_path(bare)

    def test_agent_resolves_skills_and_pins(self) -> None:
        write_skill(self.root, "alpha", "name: alpha\ndescription: First.", "A.")
        write_skill(self.root, "beta", "name: beta\ndescription: Second.", "B.")
        inline = Skill(name="inline", description="Inline.", instructions="I.")

        agent = Agent(
            name="a326",
            model="anthropic/claude-sonnet-5-5",
            skills=[self.root, inline],
            pinned_skills=[self.root / "beta"],
            client=BorrilClient("/nonexistent.sock"),
        )
        self.assertEqual([s.name for s in agent.skills], ["alpha", "inline"])
        self.assertEqual([s.name for s in agent.pinned_skills], ["beta"])

        clash = Skill(name="alpha", description="Other.", instructions="X.")
        clashing = f"'alpha', from {self.root / 'alpha'} and from a Skill built in code"
        with self.assertRaisesRegex(ValueError, clashing):
            Agent(
                name="a337",
                model="anthropic/claude-sonnet-5-5",
                skills=[self.root, clash],
                client=BorrilClient("/nonexistent.sock"),
            )
        with self.assertRaises(ValueError):
            Skill(name="x", description="", instructions="I.")


class TestAgentSkillsOverStdio(unittest.IsolatedAsyncioTestCase):
    async def test_available_and_pinned_skills_reach_the_model(self) -> None:
        mock_llm = MockSseServer(
            [
                tool_use("toolu_s1", "load_skill", {"skill_id": "pdf-forms"}),
                text_reply("Filled."),
                text_reply("Switched."),
            ]
        )
        await mock_llm.start()
        with tempfile.TemporaryDirectory() as tmp:
            write_skill(
                Path(tmp),
                "pdf-forms",
                "name: pdf-forms\ndescription: Fill in PDF forms.",
                "LAZY-BODY: read every field first.",
            )
            pinned = Skill(
                name="house-style",
                description="House writing style.",
                instructions="PINNED-BODY: answer in one sentence.",
            )
            try:
                async with Agent(
                    model="anthropic_mock/claude-sonnet-4-5",
                    instructions="Be concise.",
                    skills=[tmp],
                    pinned_skills=[pinned],
                    switchable_models=["anthropic_mock/claude-haiku-4-5"],
                    provider=ProviderSpec(
                        id="anthropic_mock",
                        kind="anthropic",
                        base_url=mock_llm.base_url,
                        api_key="sk-mock",
                    ),
                    borrild_bin=BORRILD_BIN,
                ) as agent:
                    session = agent.session("user-1")
                    reply = await session.run("Fill this form.")
                    self.assertEqual(reply.text, "Filled.")

                    first = json.dumps(mock_llm.seen_bodies[0])
                    self.assertIn("pdf-forms", first)
                    self.assertIn("Fill in PDF forms.", first)
                    self.assertNotIn("LAZY-BODY", first)
                    self.assertIn("PINNED-BODY", first)
                    tool_names = [t["name"] for t in mock_llm.seen_bodies[0]["tools"]]
                    self.assertIn("load_skill", tool_names)
                    self.assertIn("LAZY-BODY", json.dumps(mock_llm.seen_bodies[1]))

                    listed = await agent.client.registry_list(include=["skills"])
                    self.assertEqual(
                        sorted(s["id"] for s in listed["skills"]),
                        ["house-style", "pdf-forms"],
                    )

                    await session.switch_model("anthropic_mock/claude-haiku-4-5")
                    reply = await session.run("Again.")
                    self.assertEqual(reply.text, "Switched.")
                    last = json.dumps(mock_llm.seen_bodies[-1])
                    self.assertIn("PINNED-BODY", last)
                    self.assertIn("Fill in PDF forms.", last)
                    self.assertEqual(
                        mock_llm.seen_bodies[-1]["model"], "claude-haiku-4-5"
                    )
            finally:
                await mock_llm.stop()


class TestEditedSkillsAgainstOneSocketDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_a_restarted_agent_registers_edited_skills_as_new_versions(
        self,
    ) -> None:
        mock_llm = MockSseServer(
            [
                text_reply("One."),
                tool_use("toolu_v2", "load_skill", {"skill_id": "guide"}),
                text_reply("Two."),
                text_reply("Three."),
            ]
        )
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_skillver_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)

                def write(version: str) -> None:
                    for path, text in {
                        "skills/guide/SKILL.md": "---\nname: guide\n"
                        f"description: Guides.\n---\nLAZY-{version}",
                        "pinned/house-style/SKILL.md": "---\nname: house-style\n"
                        f"description: Style.\n---\nPINNED-{version}",
                        "notes/INSTRUCTIONS.md": f"NOTES-{version}",
                        "notes/skills/note-tips/SKILL.md": "---\nname: note-tips\n"
                        f"description: Note tips.\n---\nTIPS-{version}",
                    }.items():
                        (root / path).parent.mkdir(parents=True, exist_ok=True)
                        (root / path).write_text(text, encoding="utf-8")

                def agent() -> Agent:
                    return Agent(
                        model="anthropic_mock/claude-sonnet-4-5",
                        name="versioned-writer",
                        skills=[root / "skills"],
                        pinned_skills=[root / "pinned"],
                        plugins=[root / "notes"],
                        idle_evict_ms=600_000,
                        socket=sock,
                        provider=ProviderSpec(
                            id="anthropic_mock",
                            kind="anthropic",
                            base_url=mock_llm.base_url,
                            api_key="sk-mock",
                        ),
                    )

                write("v1")
                async with agent() as first:
                    self.assertIsInstance(first.plugins[0], Plugin)
                    reply = await first.session("u1").run("Hi")
                    self.assertEqual(reply.text, "One.")
                old = json.dumps(mock_llm.seen_bodies[0])
                for marker in ("PINNED-v1", "NOTES-v1"):
                    self.assertIn(marker, old)

                write("v2")
                async with agent() as second:
                    reply = await second.session("u2").run("Hi")
                    self.assertEqual(reply.text, "Two.")
                    new = json.dumps(mock_llm.seen_bodies[1])
                    for marker in ("PINNED-v2", "NOTES-v2", "Note tips."):
                        self.assertIn(marker, new)
                    self.assertNotIn("PINNED-v1", new)
                    self.assertNotIn("NOTES-v1", new)
                    self.assertIn("LAZY-v2", json.dumps(mock_llm.seen_bodies[2]))

                    listed = await second.client.registry_list(include=["skills"])
                    pinned = next(
                        s for s in listed["skills"] if s["id"] == "house-style"
                    )
                    self.assertEqual(
                        pinned["sha256"],
                        Skill.from_path(root / "pinned" / "house-style").sha256,
                    )

                    reply = await second.session("u1").run("Again")
                    self.assertEqual(reply.text, "Three.")
                    loaded = json.dumps(mock_llm.seen_bodies[3])
                    self.assertIn("PINNED-v1", loaded)
                    self.assertNotIn("PINNED-v2", loaded)
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()


class TestReconnectRereadsSkillAndPluginPaths(unittest.IsolatedAsyncioTestCase):
    async def test_a_reconnect_registers_files_edited_since_start(self) -> None:
        mock_llm = MockSseServer([text_reply("One."), text_reply("Two.")])
        await mock_llm.start()
        sock = Path(tempfile.gettempdir()) / f"borril_reread_{uuid.uuid4().hex}.sock"
        proc = await spawn_borrild(sock)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)

                def write(version: str) -> None:
                    for path, text in {
                        "pinned/house-style/SKILL.md": "---\nname: house-style\n"
                        f"description: Style.\n---\nPINNED-{version}",
                        "notes/INSTRUCTIONS.md": f"NOTES-{version}",
                    }.items():
                        (root / path).parent.mkdir(parents=True, exist_ok=True)
                        (root / path).write_text(text, encoding="utf-8")

                write("v1")
                inline = Skill(
                    name="inline", description="Inline.", instructions="INLINE-v1"
                )
                agent = Agent(
                    model="anthropic_mock/claude-sonnet-4-5",
                    name="rereader",
                    pinned_skills=[
                        Skill.from_path(root / "pinned" / "house-style"),
                        inline,
                    ],
                    plugins=[root / "notes"],
                    idle_evict_ms=600_000,
                    socket=sock,
                    provider=ProviderSpec(
                        id="anthropic_mock",
                        kind="anthropic",
                        base_url=mock_llm.base_url,
                        api_key="sk-mock",
                    ),
                )
                async with agent:
                    reply = await agent.session("u1").run("Hi")
                    self.assertEqual(reply.text, "One.")
                    for marker in ("PINNED-v1", "NOTES-v1", "INLINE-v1"):
                        self.assertIn(marker, json.dumps(mock_llm.seen_bodies[0]))

                    client = agent.client

                    async def follow() -> None:
                        async for _ in client.subscribe_stream("rereader:u1"):
                            pass

                    follower = asyncio.create_task(follow())
                    try:
                        while not client._subscribers.get("rereader:u1"):
                            await asyncio.sleep(0.01)
                        write("v2")
                        old_conn = client.conn_id
                        assert client._writer is not None
                        client._writer.transport.abort()

                        async def reconnected() -> None:
                            while client.conn_id == old_conn:
                                await asyncio.sleep(0.02)

                        await asyncio.wait_for(reconnected(), timeout=10)

                        reply = await agent.session("u2").run("Hi")
                        self.assertEqual(reply.text, "Two.")
                        new = json.dumps(mock_llm.seen_bodies[1])
                        for marker in ("PINNED-v2", "NOTES-v2", "INLINE-v1"):
                            self.assertIn(marker, new)
                        self.assertNotIn("PINNED-v1", new)
                        self.assertNotIn("NOTES-v1", new)
                    finally:
                        follower.cancel()
        finally:
            proc.send_signal(signal.SIGTERM)
            await asyncio.wait_for(proc.wait(), timeout=5.0)
            await mock_llm.stop()


if __name__ == "__main__":
    unittest.main()
