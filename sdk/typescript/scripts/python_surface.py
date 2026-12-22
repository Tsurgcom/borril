"""Prints the public surface of the `borril` Python package as JSON, without importing it.

The surface is what a developer can reach: the names in `__all__`, and for each class its
constructor, public methods, properties, fields, attributes, enum members and public
bases.

Usage:
    python3 -I python_surface.py PACKAGE_DIR
"""

from __future__ import annotations

import argparse
import ast
import json
import sys
from pathlib import Path
from typing import Any, Optional, Union

Function = Union[ast.FunctionDef, ast.AsyncFunctionDef]


class Package:
    """The parsed modules of a package, and the names each one defines or imports."""

    def __init__(self, root: Path) -> None:
        self.modules = {
            path.stem: ast.parse(path.read_text(encoding="utf-8"), str(path))
            for path in sorted(root.glob("*.py"))
        }

    def find(self, module: str, name: str) -> tuple[str, Optional[ast.stmt]]:
        """Returns the module that defines a name and its definition."""
        for node in self.modules[module].body:
            if isinstance(node, ast.ImportFrom) and node.level == 1 and node.module:
                for alias in node.names:
                    if (alias.asname or alias.name) == name:
                        return self.find(node.module, alias.name)
            elif isinstance(
                node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)
            ):
                if node.name == name:
                    return module, node
            elif isinstance(node, ast.Assign):
                if any(isinstance(t, ast.Name) and t.id == name for t in node.targets):
                    return module, node
            elif isinstance(node, ast.AnnAssign):
                if isinstance(node.target, ast.Name) and node.target.id == name:
                    return module, node
        return module, None


def exported_names(tree: ast.Module) -> list[str]:
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(t, ast.Name) and t.id == "__all__" for t in node.targets
        ):
            return sorted(ast.literal_eval(node.value))
    raise SystemExit("python_surface: the package has no __all__")


def text(node: Optional[ast.expr]) -> str:
    if node is None:
        return ""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return ast.unparse(node)


def literal(node: Optional[ast.expr]) -> Any:
    if node is None:
        return None
    try:
        value = ast.literal_eval(node)
    except ValueError:
        return None
    return value if isinstance(value, (str, int, float, bool)) else None


def decorators(node: Function | ast.ClassDef) -> list[str]:
    return [text(d.func if isinstance(d, ast.Call) else d) for d in node.decorator_list]


def parameters(node: Function, bound: bool) -> list[dict[str, Any]]:
    args = node.args
    positional = [*args.posonlyargs, *args.args]
    optional_from = len(positional) - len(args.defaults)
    out = [
        {
            "name": arg.arg,
            "annotation": text(arg.annotation),
            "required": index < optional_from,
            "keyword": False,
        }
        for index, arg in enumerate(positional)
    ]
    if bound:
        out = out[1:]
    out.extend(
        {
            "name": arg.arg,
            "annotation": text(arg.annotation),
            "required": default is None,
            "keyword": True,
        }
        for arg, default in zip(args.kwonlyargs, args.kw_defaults)
    )
    return [p for p in out if not p["name"].startswith("_")]


def function(node: Function, bound: bool) -> dict[str, Any]:
    is_async = isinstance(node, ast.AsyncFunctionDef)
    yields = "Generator[" in text(node.returns)
    return {
        "parameters": parameters(
            node, bound and "staticmethod" not in decorators(node)
        ),
        "static": bool({"classmethod", "staticmethod"} & set(decorators(node))),
        "async": is_async and not yields,
        "generator": is_async and yields,
    }


def init_attributes(node: Function) -> set[str]:
    found: set[str] = set()
    for inner in ast.walk(node):
        targets: list[ast.expr] = []
        if isinstance(inner, ast.Assign):
            targets = inner.targets
        elif isinstance(inner, ast.AnnAssign):
            targets = [inner.target]
        for target in targets:
            if (
                isinstance(target, ast.Attribute)
                and isinstance(target.value, ast.Name)
                and target.value.id == "self"
                and not target.attr.startswith("_")
            ):
                found.add(target.attr)
    return found


def is_kind(node: ast.ClassDef, name: str) -> bool:
    return any(text(base).split(".")[-1] == name for base in node.bases)


def class_surface(package: Package, module: str, node: ast.ClassDef) -> dict[str, Any]:
    """Describes a class, with what it inherits from classes of the package."""
    enum = is_kind(node, "Enum")
    record = is_kind(node, "TypedDict")
    dataclass = any(d.split(".")[-1] == "dataclass" for d in decorators(node))
    out: dict[str, Any] = {
        "kind": "enum" if enum else "record" if record else "class",
        "module": module,
        "bases": [],
        "constructor": None,
        "fields": [],
        "attributes": [],
        "members": {},
        "methods": {},
    }
    for base in node.bases:
        where, parent = package.find(module, text(base))
        if isinstance(parent, ast.ClassDef):
            inherited = class_surface(package, where, parent)
            out["bases"].append(parent.name)
            out["constructor"] = inherited["constructor"]
            for key in ("fields", "attributes"):
                out[key] = [*out[key], *inherited[key]]
            out["methods"].update(inherited["methods"])
    attributes: set[str] = set(out["attributes"])
    for item in node.body:
        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
            marks = decorators(item)
            if item.name == "__init__":
                out["constructor"] = parameters(item, True)
                attributes |= init_attributes(item)
            elif item.name.startswith("_"):
                continue
            elif any(m == "property" or m.endswith("cached_property") for m in marks):
                attributes.add(item.name)
            elif not any(m.endswith((".setter", ".deleter")) for m in marks):
                out["methods"][item.name] = function(item, True)
        elif isinstance(item, ast.AnnAssign) and isinstance(item.target, ast.Name):
            name = item.target.id
            if name.startswith("_") or "ClassVar" in text(item.annotation):
                continue
            if dataclass or record:
                out["fields"].append(
                    {
                        "name": name,
                        "annotation": text(item.annotation),
                        "required": item.value is None,
                        "keyword": True,
                    }
                )
            else:
                attributes.add(name)
        elif isinstance(item, ast.Assign):
            for target in item.targets:
                if isinstance(target, ast.Name) and not target.id.startswith("_"):
                    if enum:
                        out["members"][target.id] = literal(item.value)
                    else:
                        attributes.add(target.id)
    if dataclass:
        out["constructor"] = list(out["fields"])
    fields = {f["name"] for f in out["fields"]}
    out["attributes"] = sorted(attributes - fields - set(out["methods"]))
    return out


def describe(package: Package, module: str, name: str) -> dict[str, Any]:
    where, node = package.find(module, name)
    if isinstance(node, ast.ClassDef):
        return class_surface(package, where, node)
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
        return {"kind": "function", "module": where, **function(node, False)}
    if isinstance(node, (ast.Assign, ast.AnnAssign)):
        kind = "constant" if name.upper() == name else "alias"
        return {"kind": kind, "module": where, "value": literal(node.value)}
    raise SystemExit(f"python_surface: cannot find the definition of {name}")


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("package", type=Path)
    args = parser.parse_args(argv)
    package = Package(args.package)
    names = {
        name: describe(package, "__init__", name)
        for name in exported_names(package.modules["__init__"])
    }
    json.dump(names, sys.stdout, indent=2, sort_keys=True)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
