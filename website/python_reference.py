"""Describe the public names of the Python SDK as JSON for the reference."""

import ast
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

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "sdk/python"))
sdk = importlib.import_module("borril")
EMPTY = inspect.Parameter.empty
UNCALLED = (sdk.Session, sdk.TurnStream, sdk.ToolContext, sdk.Unlimited)
SECTIONS = ("Args", "Attributes", "Returns", "Yields", "Raises", "Note", "Examples")
MODULES = {
    path.name: ast.parse(path.read_text()).body
    for path in sorted(Path(sdk.__file__).parent.glob("*.py"))
}
CLASSES = {
    node.name: node.body
    for body in MODULES.values()
    for node in body
    if isinstance(node, ast.ClassDef)
}
ALIASES = {
    node.targets[0].id: node.value
    for body in MODULES.values()
    for node in body
    if isinstance(node, ast.Assign)
    and isinstance(node.value, ast.Subscript)
    and isinstance(node.targets[0], ast.Name)
}


def members(obj):
    """Maps each public method or property of a class to whether it is a method."""
    if not inspect.isclass(obj):
        return {}
    return {
        name: inspect.isroutine(member)
        for name, member in vars(obj).items()
        if not name.startswith("_")
        and (inspect.isroutine(member) or isinstance(member, property))
    }


def public_names():
    for name in sdk.__all__:
        yield name
        for member in members(getattr(sdk, name)):
            yield f"{name}.{member}"


NAMES = set(public_names())


def prose(value):
    parts = re.split(r"(```[\s\S]*?```|``[^\n]+?``|`(?:[^`\n]|\n(?!\n))+`)", value)
    for i in range(0, len(parts), 2):
        parts[i] = (
            parts[i].replace("{", "&#123;").replace("}", "&#125;").replace("<", "&lt;")
        )
    return "".join(parts)


class ModernTypes(ast.NodeTransformer):
    """Rewrites `Optional[X]` as `X | None` and `Union[X, Y]` as `X | Y`."""

    def visit_Subscript(self, node):
        name = ast.unparse(node.value).removeprefix("typing.")
        if name == "Literal":
            return node
        self.generic_visit(node)
        if name not in ("Optional", "Union"):
            return node
        items = node.slice.elts if isinstance(node.slice, ast.Tuple) else [node.slice]
        if name == "Optional":
            items = [*items, ast.Constant(None)]
        result = items[0]
        for item in items[1:]:
            result = ast.BinOp(result, ast.BitOr(), item)
        return result

    def visit_Constant(self, node):
        if isinstance(node.value, str):
            return self.visit(ast.parse(node.value, mode="eval").body)
        return node


def annotation(value):
    if value is EMPTY:
        return ""
    if isinstance(value, typing.ForwardRef):
        value = value.__forward_arg__
    elif not isinstance(value, str):
        value = inspect.formatannotation(value)
    return ast.unparse(ModernTypes().visit(ast.parse(value, mode="eval")))


def aliases(sig):
    """Defines the type aliases in a signature that the package does not export."""
    code = " ".join(annotation(p.annotation) for p in sig.parameters.values())
    names = dict.fromkeys(re.findall(r"(?<![.\w])[A-Z]\w*", code))
    lines = [
        f"{name} = {annotation(ast.unparse(ALIASES[name]))}"
        for name in names
        if name in ALIASES and name not in NAMES
    ]
    return "```python\n" + "\n".join(lines) + "\n```" if lines else ""


def split_union(value):
    parts, depth = [""], 0
    for token in re.findall(r"'[^']*'| \| |[\s\S]", value):
        depth += (token in "[(") - (token in "])")
        if token == " | " and depth == 0:
            parts.append("")
        else:
            parts[-1] += token
    return parts


def type_link(value, current):
    """Links each part of a union to the first public name in it."""
    owner = current.partition(".")[0]
    links = []
    for part in split_union(value):
        words = re.findall(r"\b[A-Z]\w*", part)
        target = next((w for w in words if w in NAMES and w != owner), None)
        links.append((part, target))
    targets = {target for _, target in links if target}
    if not targets:
        return f"`{value}`"
    if len(targets) == 1:
        return f"[`{value}`](ref:{targets.pop()})"
    return " | ".join(
        f"[`{part}`](ref:{target})" if target else f"`{part}`" for part, target in links
    )


def literal(value):
    if isinstance(value, enum.Enum):
        return f"{type(value).__name__}.{value.name}"
    if inspect.isbuiltin(value):
        return value.__name__
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    return "..." if type(value) is object else repr(value)


def signature(obj):
    if isinstance(obj, property) or typing.is_typeddict(obj):
        return None
    if inspect.isclass(obj) and (issubclass(obj, enum.Enum) or obj in UNCALLED):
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
                arg += " = " + literal(p.default)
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
        raise ValueError("no docstring")
    if inspect.isclass(obj) and "__init__" in vars(obj) and obj.__init__.__doc__:
        init = inspect.cleandoc(obj.__init__.__doc__)
        if "\n\n" in init:
            doc += "\n\n" + init.split("\n\n", 1)[1]
    parts = re.split(rf"(?m)^({'|'.join(SECTIONS)}):[ \t]*\n", doc)
    intro, blocks = [parts[0].strip()], []
    for section, text in zip(parts[1::2], parts[2::2]):
        body, *rest = re.split(r"\n(?=\S)", text, maxsplit=1)
        intro += rest
        blocks.append((section, textwrap.dedent(body).strip()))
    blocks.sort(key=lambda pair: SECTIONS.index(pair[0]))
    return "\n\n".join(text.strip() for text in intro), blocks


def described(body):
    for item in re.split(r"\n(?=\*{0,2}\w+:)", body):
        key, sep, description = item.partition(":")
        if not sep or not re.fullmatch(r"\*{0,2}\w+", key):
            raise ValueError(f"expected a named entry in {item!r}")
        yield key, prose(" ".join(description.split()))


def field_type(obj, name):
    member = inspect.getattr_static(obj, name, None)
    if isinstance(member, property):
        return inspect.signature(member.fget).return_annotation
    for cls in getattr(obj, "__mro__", ()):
        found = inspect.get_annotations(cls).get(name)
        if found is not None:
            return found
    return assigned_type(obj, name)


def parameter_types(function):
    arguments = [*function.args.args, *function.args.kwonlyargs]
    return {
        a.arg: ast.unparse(a.annotation).strip("'") for a in arguments if a.annotation
    }


def value_type(value, parameters):
    """Works out the type of a value `__init__` stores, or `EMPTY` if unsure."""
    if isinstance(value, ast.JoinedStr):
        return "str"
    if isinstance(value, ast.Constant) and value.value is not None:
        return type(value.value).__name__
    if isinstance(value, ast.Name):
        return parameters.get(value.id, EMPTY)
    if isinstance(value, ast.Call) and isinstance(value.func, ast.Name):
        return value.func.id if value.func.id[0].isupper() else EMPTY
    if isinstance(value, ast.Attribute) and isinstance(value.value, ast.Name):
        owner = getattr(sdk, parameters.get(value.value.id, ""), None)
        return field_type(owner, value.attr) if inspect.isclass(owner) else EMPTY
    if isinstance(value, ast.BoolOp) and isinstance(value.op, ast.Or):
        first = value_type(value.values[0], parameters)
        return EMPTY if first is EMPTY else re.sub(r"^Optional\[(.*)\]$", r"\1", first)
    return EMPTY


def assigned_type(obj, name):
    """Finds the type of an attribute that only `__init__` assigns."""
    body = CLASSES.get(getattr(obj, "__name__", None), [])
    for function in body:
        if getattr(function, "name", None) != "__init__":
            continue
        parameters = parameter_types(function)
        for node in ast.walk(function):
            targets = getattr(node, "targets", [getattr(node, "target", None)])
            if not any(ast.unparse(t) == f"self.{name}" for t in targets if t):
                continue
            if isinstance(node, ast.AnnAssign):
                return ast.unparse(node.annotation)
            if isinstance(node, ast.Assign):
                return value_type(node.value, parameters)
    return EMPTY


def table(name, obj, sig, section, body, parameters):
    is_enum = inspect.isclass(obj) and issubclass(obj, enum.Enum)
    label = "Parameter" if section == "Args" else "Field"
    rows = [
        "| Member | Value | Description |"
        if is_enum
        else f"| {label} | Type | Description |",
        "| --- | --- | --- |",
    ]
    for key, description in described(body):
        field = key.lstrip("*")
        if section == "Attributes" and field in parameters:
            continue
        in_signature = sig and field in sig.parameters
        if section == "Args" and sig and not in_signature:
            raise ValueError(f"unknown parameter {key}")
        if is_enum:
            cell = f"`{literal(obj[field].value)}`"
        else:
            value = annotation(
                sig.parameters[field].annotation
                if in_signature
                else field_type(obj, field)
            )
            if not value:
                raise ValueError(f"the type of {field} is unknown; annotate it")
            cell = type_link(value, name)
        cells = [f"`{key}`", cell, description]
        rows.append("| " + " | ".join(c.replace("|", r"\|") for c in cells) + " |")
    return "\n".join(rows) if len(rows) > 2 else ""


def attributes(cls):
    for label, body in sections(cls)[1]:
        if label == "Attributes":
            yield from (key for key, _ in described(body))
    for name, is_method in members(cls).items():
        yield f"{name}()" if is_method else name


def inheritance(obj):
    if not inspect.isclass(obj) or issubclass(obj, enum.Enum):
        return ""
    base = obj.__base__
    if base.__name__ not in NAMES and not issubclass(base, BaseException):
        return ""
    own = {*attributes(obj), *vars(obj)}
    inherited = [
        f"`{name}`"
        for cls in obj.__mro__[1:]
        if cls.__name__ in NAMES
        for name in attributes(cls)
        if name.removesuffix("()") not in own
    ]
    extra = ", with its " + ", ".join(inherited) if inherited else ""
    return f"Extends {type_link(base.__name__, obj.__name__)}{extra}."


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
        return "The singleton value of `Unlimited`."
    if isinstance(obj, str):
        return f"```python\n{name} = {literal(obj)}\n```"
    summary, blocks = sections(obj)
    sig = signature(obj)
    output = [prose(summary), inheritance(obj)]
    parameters = {
        key for label, body in blocks if label == "Args" for key, _ in described(body)
    }
    if sig:
        output.append(declaration(name, obj, sig))
    for label, body in blocks:
        if label in ("Args", "Attributes"):
            output.append(table(name, obj, sig, label, body, parameters))
        elif label == "Raises":
            errors = (f"- {type_link(k, name)}: {v}" for k, v in described(body))
            output.append("**Raises**\n\n" + "\n".join(errors))
        elif label in ("Note", "Examples"):
            output.append(("**Note** " if label == "Note" else "") + prose(body))
        else:
            result = annotation(sig.return_annotation) if sig else ""
            if label == "Yields":
                result = re.sub(r"^\w+\[(.*), None\]$", r"\1", result)
            link = type_link(result, name) if result else ""
            start = f"{link}: " if "](ref:" in link else ""
            output.append(f"**{label}** {start}{prose(body)}")
    if sig:
        output.append(aliases(sig))
    return "\n\n".join(filter(None, output))


def definitions():
    """Finds the module and line that define each public name, in source order."""
    found = {}
    for module, body in MODULES.items():
        for node in body:
            targets = getattr(node, "targets", [getattr(node, "target", node)])
            for target in targets:
                name = getattr(target, "id", getattr(target, "name", None))
                if name in sdk.__all__:
                    found.setdefault(name, (module, node.lineno))
    return found


def kind_of(obj):
    if inspect.isclass(obj):
        return "enum" if issubclass(obj, enum.Enum) else "class"
    return "function" if inspect.isroutine(obj) else "constant"


def entry(key, group, kind, is_callable, source=None):
    try:
        body = render(key)
    except Exception as exc:
        raise ValueError(f"{key}: {exc}") from exc
    return {
        "key": key,
        "group": group,
        "kind": kind,
        "callable": is_callable,
        "body": body,
        "source": source,
    }


def build():
    found = definitions()
    if missing := set(sdk.__all__) - set(found):
        raise ValueError(f"No definition of {sorted(missing)}")
    entries = []
    for name, (module, line) in found.items():
        obj = getattr(sdk, name)
        kind = kind_of(obj)
        is_error = kind == "class" and issubclass(obj, BaseException)
        group = "errors" if is_error else module
        source = f"sdk/python/borril/{module}#L{line}"
        entries.append(entry(name, group, kind, kind == "function", source))
        for member, is_method in members(obj).items():
            entries.append(entry(f"{name}.{member}", name, "member", is_method))
    return {
        "entries": entries,
        "fragments": {"EventFields": prose(inspect.getdoc(sdk.events))},
    }


if __name__ == "__main__":
    print(json.dumps(build()))
