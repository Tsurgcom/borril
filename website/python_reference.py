"""Expand Python API headings before Fumadocs compiles the reference."""

import dataclasses
import enum
import importlib
import inspect
import json
import re
import sys
import textwrap
import typing
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PAGES = ROOT / "content/docs/reference/python"
sys.path.insert(0, str(ROOT.parent / "sdk/python"))
sdk = importlib.import_module("borril")
EMPTY = inspect.Parameter.empty


def prose(value):
    parts = re.split(r"(```[\s\S]*?```|``[^`\n]*``|`[^`\n]+`)", value)
    for i in range(0, len(parts), 2):
        parts[i] = (
            parts[i].replace("{", "&#123;").replace("}", "&#125;").replace("<", "&lt;")
        )
    return "".join(parts)


def annotation(value):
    if value is EMPTY:
        return ""
    if isinstance(value, typing.ForwardRef):
        return value.__forward_arg__
    return (
        value.strip("'") if isinstance(value, str) else inspect.formatannotation(value)
    )


def default(value):
    if isinstance(value, enum.Enum):
        return f"{type(value).__name__}.{value.name}"
    if inspect.isbuiltin(value):
        return value.__name__
    return repr(value)


def signature(obj):
    if isinstance(obj, property) or typing.is_typeddict(obj):
        return None
    if inspect.isclass(obj) and (
        issubclass(obj, enum.Enum)
        or obj in (sdk.Session, sdk.TurnStream, sdk.ToolContext, sdk.Unlimited)
    ):
        return None
    try:
        return inspect.signature(obj)
    except ValueError:
        return None


def declaration(name, obj, sig):
    args = []
    keyword = False
    for p in sig.parameters.values():
        if p.name == "self":
            continue
        if p.kind == p.KEYWORD_ONLY and not keyword:
            args.append("*")
            keyword = True
        if p.kind == p.VAR_POSITIONAL:
            keyword = True
        arg = str(p.replace(annotation=EMPTY, default=EMPTY))
        if p.annotation is not EMPTY:
            arg += ": " + annotation(p.annotation)
        if p.default is not EMPTY:
            field = getattr(obj, "__dataclass_fields__", {}).get(p.name)
            if field and field.default_factory is not dataclasses.MISSING:
                arg += f" = {field.default_factory.__name__}()"
            else:
                arg += " = " + default(p.default)
        args.append(arg)
    prefix = (
        "async def "
        if inspect.iscoroutinefunction(obj) or inspect.isasyncgenfunction(obj)
        else ""
    )
    result = annotation(sig.return_annotation)
    suffix = " -> " + result if result and not inspect.isclass(obj) else ""
    body = ", ".join(args)
    if len(prefix + name + body + suffix) > 85:
        body = "\n    " + ",\n    ".join(args) + ",\n"
    return f"```python\n{prefix}{name}({body}){suffix}\n```"


def sections(obj):
    doc = inspect.cleandoc(obj.__doc__ or "")
    if not doc:
        raise ValueError(f"Missing docstring for {obj}")
    if inspect.isclass(obj) and "__init__" in vars(obj) and obj.__init__.__doc__:
        init = inspect.cleandoc(obj.__init__.__doc__)
        if "\n\n" in init:
            doc += "\n\n" + init.split("\n\n", 1)[1]
    parts = re.split(
        r"(?m)^(Args|Attributes|Returns|Raises|Yields|Examples|Note):[ \t]*\n", doc
    )
    return parts[0].strip(), [
        (k, textwrap.dedent(v).strip()) for k, v in zip(parts[1::2], parts[2::2])
    ]


def entries(body):
    for item in re.split(r"\n(?=\*{0,2}\w+:)", body):
        key, sep, description = item.partition(":")
        if not sep or not re.fullmatch(r"\*{0,2}\w+", key):
            raise ValueError(f"Expected a named entry in {item!r}")
        yield key, prose(" ".join(description.split()))


def table(obj, sig, section, body, parameters):
    members = inspect.isclass(obj) and issubclass(obj, enum.Enum)
    label = "Parameter" if section == "Args" else "Field"
    rows = [
        "| Member | Value | Description |"
        if members
        else f"| {label} | Type | Description |",
        "| --- | --- | --- |",
    ]
    hints = getattr(obj, "__annotations__", {})
    for key, description in entries(body):
        field = key.lstrip("*")
        if section == "Attributes" and field in parameters:
            continue
        if section == "Args" and sig and field not in sig.parameters:
            raise ValueError(f"Unknown parameter {key}")
        if members:
            value = repr(obj[field].value)
        elif sig and field in sig.parameters:
            value = annotation(sig.parameters[field].annotation)
        else:
            value = annotation(hints.get(field, EMPTY))
        cells = [f"`{key}`", f"`{value}`" if value else "—", description]
        rows.append("| " + " | ".join(c.replace("|", r"\|") for c in cells) + " |")
    return "\n".join(rows) if len(rows) > 2 else ""


def render(name):
    root, _, member = name.partition(".")
    obj = getattr(sdk, root)
    if member:
        obj = getattr(obj, member)
    if name == "AgentEvent":
        return "The event types yielded by `TurnStream`.\n\n" + ", ".join(
            f"`{t.__name__}`" for t in typing.get_args(obj)
        )
    if isinstance(obj, frozenset):
        return ", ".join(f"`{item}`" for item in sorted(obj))
    if obj is sdk.UNLIMITED:
        return "The singleton value of [`Unlimited`](#unlimited-1)."
    if isinstance(obj, str):
        return f"```python\n{name} = {obj!r}\n```"
    summary, blocks = sections(obj)
    sig = signature(obj)
    output = [prose(summary)]
    parameters = {
        key for label, body in blocks if label == "Args" for key, _ in entries(body)
    }
    if sig:
        output.append(declaration(name, obj, sig))
    for label, body in sorted(blocks, key=lambda pair: pair[0] == "Examples"):
        if label in ("Args", "Attributes"):
            output.append(table(obj, sig, label, body, parameters))
        elif label == "Raises":
            output.append(
                "**Raises**\n\n" + "\n".join(f"- `{k}` — {v}" for k, v in entries(body))
            )
        elif label == "Examples":
            output.append(prose(body))
        else:
            output.append(f"**{label}** {prose(body)}")
    return "\n\n".join(filter(None, output))


def expand_page(path, names, seen):
    owner = None

    def expand(match):
        nonlocal owner
        key = match[1].removesuffix("()")
        if path.stem == "client" and match[0].startswith("####"):
            key = f"{owner}.{key}"
        elif key in sdk.__all__:
            names.append(key)
            owner = key
        elif "." not in key:
            key = f"{owner}.{key}"
        if key in seen:
            raise ValueError(f"Duplicate API heading {key} in {path.name}")
        seen.add(key)
        try:
            return match[0] + "\n\n" + render(key)
        except Exception as exc:
            raise ValueError(f"{path.name}: {key}: {exc}") from exc

    text = path.read_text()
    if path.stem == "events":
        text = text.replace("<EventFields />", prose(inspect.getdoc(sdk.events)))
    return re.sub(r"(?m)^#+ `([\w.]+(?:\(\))?)`$", expand, text)


def build():
    pages = {}
    seen = set()
    rows = []
    for path in sorted(PAGES.glob("*.mdx")):
        if path.stem == "index":
            continue
        names = []
        pages[path.name] = expand_page(path, names, seen)
        title = re.search(r"(?m)^title: (.+)", pages[path.name])[1]
        rows.append(
            f"| [{title}](/docs/reference/python/{path.stem}) | "
            + ", ".join(f"`{n}`" for n in names)
            + " |"
        )
    expected = set(sdk.__all__)
    for name in sdk.__all__:
        cls = getattr(sdk, name)
        if inspect.isclass(cls):
            for key, member in vars(cls).items():
                if not key.startswith("_") and (
                    inspect.isroutine(member) or isinstance(member, property)
                ):
                    expected.add(f"{name}.{key}")
    if expected - seen:
        raise ValueError(f"Check Python API headings: {sorted(expected - seen)}")
    pages["index.mdx"] = (
        (PAGES / "index.mdx").read_text().replace("<PythonExports />", "\n".join(rows))
    )
    return pages


if __name__ == "__main__":
    print(json.dumps(build()))
