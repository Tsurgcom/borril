import unittest
from unittest.mock import patch

import python_reference as reference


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

        Examples:
            ```python
            await session.run({"text": "Hello"})
            ```
        """
        with patch.object(method, "__doc__", doc):
            page = reference.build()["agent.mdx"]
        self.assertIn(
            "Run a test turn with &#123;data&#125; and a value &lt; 10.", page
        )
        self.assertIn(r"Input with a `str \| dict` type on two lines.", page)
        self.assertIn("**Returns** A reply.", page)
        self.assertIn("`ValueError` — Invalid input.", page)
        self.assertIn('await session.run({"text": "Hello"})', page)
        self.assertIn("async def Session.run(", page)

    def test_missing_method_stops_the_build(self):
        with (
            patch.object(
                reference.sdk.Session, "new_method", lambda: None, create=True
            ),
            self.assertRaisesRegex(ValueError, "Session.new_method"),
        ):
            reference.build()

    def test_removed_argument_stops_the_build(self):
        with (
            patch.object(
                reference.sdk.Session.run, "__doc__", "Run.\n\nArgs:\n    stale: Old."
            ),
            self.assertRaisesRegex(ValueError, "Unknown parameter stale"),
        ):
            reference.build()

    def test_every_page_has_resolved_content(self):
        pages = reference.build()
        for name, page in pages.items():
            with self.subTest(name=name):
                self.assertNotIn("<factory>", page)
                self.assertNotIn("<PythonExports />", page)
                self.assertNotIn("<EventFields />", page)
        self.assertIn("BorrilClient.tool(", pages["client.mdx"])
        self.assertIn("ToolGroup.tool(", pages["tools.mdx"])
        for name in reference.sdk.__all__:
            self.assertIn(f"`{name}`", pages["index.mdx"].split("## Import map")[1])
