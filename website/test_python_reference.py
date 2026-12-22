import unittest
from unittest.mock import patch

import python_reference as reference


def bodies():
    return {entry["key"]: entry["body"] for entry in reference.build()["entries"]}


class PythonReferenceTests(unittest.TestCase):
    def test_docstring_changes_reach_the_reference(self):
        method = reference.sdk.Session.run
        doc = """Run a test turn with {data} and a value < 10.

        Args:
            message: Input with a `str | dict` type
                on two lines.

        Returns:
            A reply.

        Raises:
            ValueError: Invalid input.
            BorrilTurnError: The turn failed.

        Examples:
            ```python
            await session.run({"text": "Hello"})
            ```
        """
        with patch.object(method, "__doc__", doc):
            body = bodies()["Session.run"]
        self.assertIn(
            "Run a test turn with &#123;data&#125; and a value &lt; 10.", body
        )
        self.assertIn(r"Input with a `str \| dict` type on two lines.", body)
        self.assertIn("**Returns** [`TurnReply`](ref:TurnReply): A reply.", body)
        self.assertIn("- `ValueError`: Invalid input.", body)
        self.assertIn(
            "- [`BorrilTurnError`](ref:BorrilTurnError): The turn failed.", body
        )
        self.assertIn('await session.run({"text": "Hello"})', body)
        self.assertIn("async def Session.run(", body)

    def test_new_names_are_described(self):
        def new_method(self):
            """Does something new."""

        with patch.object(reference.sdk.Session, "new_method", new_method, create=True):
            self.assertIn("Does something new.", bodies()["Session.new_method"])

    def test_missing_docstring_stops_the_build(self):
        with (
            patch.object(
                reference.sdk.Session, "new_method", lambda: None, create=True
            ),
            self.assertRaisesRegex(ValueError, "Session.new_method: no docstring"),
        ):
            reference.build()

    def test_removed_argument_stops_the_build(self):
        with (
            patch.object(
                reference.sdk.Session.run, "__doc__", "Run.\n\nArgs:\n    stale: Old."
            ),
            self.assertRaisesRegex(ValueError, "unknown parameter stale"),
        ):
            reference.build()

    def test_types_are_modern_and_linked(self):
        for written, shown in (
            ("Optional[str]", "`str | None`"),
            ("Union['Skill', None]", "[`Skill | None`](ref:Skill)"),
            (
                "list[Skill] | Plugin",
                "[`list[Skill]`](ref:Skill) | [`Plugin`](ref:Plugin)",
            ),
            ("Literal['a', 'b']", "`Literal['a', 'b']`"),
        ):
            with self.subTest(written):
                value = reference.annotation(written)
                self.assertEqual(reference.type_link(value, "Agent"), shown)

    def test_every_public_name_has_an_entry(self):
        entries = reference.build()["entries"]
        keys = [entry["key"] for entry in entries]
        self.assertEqual(sorted(keys), sorted(reference.NAMES))
        for entry in entries:
            with self.subTest(entry["key"]):
                self.assertNotIn("<factory>", entry["body"])
                self.assertIn(entry["key"].partition(".")[0], reference.sdk.__all__)
        self.assertIn("SkillSource = Skill | str", bodies()["Agent"])
