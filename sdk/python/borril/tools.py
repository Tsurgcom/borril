from __future__ import annotations

import asyncio
import dataclasses
import inspect
import itertools
import math
import re
import sys
import types
from enum import Enum
from typing import (
    Annotated,
    Any,
    Callable,
    Literal,
    Optional,
    Union,
    get_args,
    get_origin,
    get_type_hints,
    overload,
)

from .types import Concurrency, Permission, Recovery, Trust


class ToolArgumentError(ValueError):
    """Raised when the model calls a tool with arguments that do not match its
    signature. The message is sent back to the model as the tool's error."""


def _is_pydantic_model(ann: Any) -> bool:
    return isinstance(ann, type) and (
        (hasattr(ann, "model_json_schema") and callable(ann.model_json_schema))
        or (
            hasattr(ann, "schema")
            and callable(ann.schema)
            and hasattr(ann, "parse_obj")
        )
    )


def _pydantic_schema(ann: Any) -> dict[str, Any]:
    if hasattr(ann, "model_json_schema") and callable(ann.model_json_schema):
        return dict(ann.model_json_schema())
    return dict(ann.schema())


def _pydantic_validate(ann: Any, value: Any) -> Any:
    if isinstance(value, ann):
        return value
    if hasattr(ann, "model_validate") and callable(ann.model_validate):
        return ann.model_validate(value)
    return ann.parse_obj(value)


_ARG_SECTIONS = {"args", "arguments", "parameters", "params"}
_SECTION_RE = re.compile(
    r"^(Args|Arguments|Parameters|Params|Returns|Return|Yields|Raises|"
    r"Examples?|Notes?|Attributes|Warnings?|See Also|Todo):\s*$"
)
_ARG_RE = re.compile(r"^\*{0,2}([A-Za-z_]\w*)\s*(?:\([^)]*\))?\s*:\s*(.*)$")


def _parse_docstring(doc: Optional[str]) -> tuple[str, dict[str, str]]:
    if not doc:
        return "", {}
    description: list[str] = []
    params: dict[str, str] = {}
    section: Optional[str] = None
    current: Optional[str] = None
    arg_indent: Optional[int] = None
    for line in inspect.cleandoc(doc).splitlines():
        stripped = line.strip()
        header = _SECTION_RE.match(line)
        if header:
            section = header.group(1).lower()
            current = None
            arg_indent = None
            continue
        if section is None:
            description.append(line)
            continue
        if section not in _ARG_SECTIONS:
            continue
        if not stripped:
            current = None
            continue
        indent = len(line) - len(line.lstrip())
        match = _ARG_RE.match(stripped)
        if match and (arg_indent is None or indent <= arg_indent):
            arg_indent = indent
            current = match.group(1)
            params[current] = match.group(2).strip()
        elif current is not None:
            params[current] = f"{params[current]} {stripped}".strip()
    return "\n".join(description).strip(), params


def _strip_annotated(ann: Any) -> tuple[Any, Optional[str]]:
    description: Optional[str] = None
    while get_origin(ann) is Annotated:
        inner, *metadata = get_args(ann)
        if description is None:
            description = next((m for m in metadata if isinstance(m, str)), None)
        ann = inner
    return ann, description


def _annotation_description(ann: Any) -> Optional[str]:
    ann, description = _strip_annotated(ann)
    if description is None:
        inner, is_optional = _unwrap_optional(ann)
        if is_optional:
            _, description = _strip_annotated(inner)
    return description


def _type_hints(obj: Any) -> dict[str, Any]:
    try:
        return get_type_hints(obj, include_extras=True)
    except Exception:
        return {}


_DataclassHints = dict[type, dict[str, Any]]


def _is_borril_frame(frame: types.FrameType) -> bool:
    module = str(frame.f_globals.get("__name__", ""))
    return module == "borril" or module.startswith("borril.")


def _local_names(fn: Callable[..., Any]) -> dict[str, Any]:
    names: dict[str, Any] = {}
    frame = inspect.currentframe()
    try:
        while frame is not None and _is_borril_frame(frame):
            frame = frame.f_back
        if frame is not None and frame.f_code.co_flags & inspect.CO_NEWLOCALS:
            names.update(frame.f_locals)
    finally:
        del frame
    target = inspect.unwrap(fn)
    code = getattr(target, "__code__", None)
    closure = getattr(target, "__closure__", None)
    if code is not None and closure:
        for var, cell in zip(code.co_freevars, closure):
            try:
                names[var] = cell.cell_contents
            except ValueError:
                continue
    return names


def _resolve_annotation(
    ann: Any, globalns: dict[str, Any], localns: dict[str, Any], what: str
) -> Any:
    if not isinstance(ann, str):
        return ann
    try:
        return eval(ann, globalns, localns)
    except Exception as exc:
        raise TypeError(
            f"cannot resolve the annotation {ann!r} of {what}: {exc}; "
            "define the type where the module can see it"
        ) from None


class _Signature:
    def __init__(self, fn: Callable[..., Any]) -> None:
        params = list(inspect.signature(fn).parameters.values())
        self.takes_ctx = bool(params and params[0].name in ("ctx", "context"))
        if self.takes_ctx:
            params = params[1:]
        self.accepts_var_kwargs = any(
            p.kind is inspect.Parameter.VAR_KEYWORD for p in params
        )
        self.params = [
            p
            for p in params
            if p.kind
            not in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD)
        ]
        localns = _local_names(fn)
        self.hints = _param_hints(fn, self.params, localns)
        self.dataclass_hints: _DataclassHints = {}
        for ann in self.hints.values():
            _collect_dataclass_hints(ann, localns, self.dataclass_hints)


def _param_hints(
    fn: Callable[..., Any], params: list[inspect.Parameter], localns: dict[str, Any]
) -> dict[str, Any]:
    try:
        hints = get_type_hints(fn, localns=localns, include_extras=True)
    except Exception:
        globalns = getattr(inspect.unwrap(fn), "__globals__", {})
        label = getattr(fn, "__qualname__", repr(fn))
        hints = {
            p.name: _resolve_annotation(
                p.annotation, globalns, localns, f"parameter '{p.name}' of {label}"
            )
            for p in params
        }
    return {p.name: hints.get(p.name, p.annotation) for p in params}


def _dataclass_field_hints(cls: type, localns: dict[str, Any]) -> dict[str, Any]:
    try:
        return get_type_hints(cls, localns=localns, include_extras=True)
    except Exception:
        module = sys.modules.get(cls.__module__)
        globalns = dict(vars(module)) if module is not None else {}
        return {
            f.name: _resolve_annotation(
                f.type, globalns, localns, f"field '{f.name}' of {cls.__qualname__}"
            )
            for f in dataclasses.fields(cls)
        }


def _collect_dataclass_hints(
    ann: Any, localns: dict[str, Any], out: _DataclassHints
) -> None:
    if isinstance(ann, type) and dataclasses.is_dataclass(ann):
        if ann in out:
            return
        out[ann] = {}
        hints = _dataclass_field_hints(ann, localns)
        out[ann] = hints
        for field_ann in hints.values():
            _collect_dataclass_hints(field_ann, localns, out)
        return
    for arg in get_args(ann):
        _collect_dataclass_hints(arg, localns, out)


def _field_hints(
    cls: type, dataclass_hints: Optional[_DataclassHints]
) -> dict[str, Any]:
    if dataclass_hints is not None and cls in dataclass_hints:
        return dataclass_hints[cls]
    return _type_hints(cls)


_UNION_TYPES = (Union, types.UnionType)
_ARRAY_TYPES = (list, tuple, set, frozenset)
_EXACT_TYPES = frozenset((str, int, float, bool))


def _unwrap_optional(ann: Any) -> tuple[Any, bool]:
    if get_origin(ann) in _UNION_TYPES:
        args = get_args(ann)
        if type(None) in args:
            non_none = [a for a in args if a is not type(None)]
            if len(non_none) == 1:
                return non_none[0], True
    return ann, False


def _accepts_none(ann: Any) -> bool:
    ann, _ = _strip_annotated(ann)
    if ann is Any or ann is type(None):
        return True
    if get_origin(ann) is Literal:
        return None in get_args(ann)
    return get_origin(ann) in _UNION_TYPES and any(map(_accepts_none, get_args(ann)))


def _literal_value(member: Any) -> Any:
    return member.value if isinstance(member, Enum) else member


def _is_fixed_tuple(ann: Any) -> bool:
    args = get_args(ann)
    return (
        get_origin(ann) is tuple
        and bool(args)
        and not (len(args) == 2 and args[1] is Ellipsis)
    )


def python_type_to_json_schema(ann: Any) -> dict[str, Any]:
    """Converts a Python type annotation into a JSON Schema fragment.

    Supports `str`, `int`, `float`, `bool`, `Literal`, `Enum`, `Optional`,
    unions, lists, tuples, sets, `dict[str, T]`, dataclasses, Pydantic models
    and `Annotated[T, "description"]`. Unknown types map to an empty schema,
    which accepts any value.

    Args:
        ann: The annotation to convert.

    Returns:
        A JSON Schema dictionary.
    """
    definitions: dict[str, Any] = {}
    return {**_schema(ann, None, definitions), **definitions}


def _rename_refs(node: Any, names: dict[str, str]) -> Any:
    if isinstance(node, dict):
        return {k: _rename_refs(v, names) for k, v in node.items()}
    if isinstance(node, list):
        return [_rename_refs(v, names) for v in node]
    return names.get(node, node) if isinstance(node, str) else node


def _lift_definitions(
    schema: dict[str, Any], definitions: dict[str, Any]
) -> dict[str, Any]:
    """Moves a model's `$defs` into `definitions`, for the root its `$ref`s point at."""
    for key in ("$defs", "definitions"):
        if key not in schema:
            continue
        own = schema[key]
        body = {k: v for k, v in schema.items() if k != key}
        shared = definitions.setdefault(key, {})
        for n in itertools.count(1):
            suffix = "" if n == 1 else f"_{n}"
            names = {f"#/{key}/{name}": f"#/{key}/{name}{suffix}" for name in own}
            moved = {f"{name}{suffix}": _rename_refs(own[name], names) for name in own}
            if all(shared.get(name, node) == node for name, node in moved.items()):
                break
        shared.update(moved)
        schema = _rename_refs(body, names)
    return schema


def _schema(
    ann: Any,
    dataclass_hints: Optional[_DataclassHints],
    definitions: dict[str, Any],
    show_null: bool = True,
) -> dict[str, Any]:
    if ann is inspect.Parameter.empty or ann is Any:
        return {}

    if get_origin(ann) is Annotated:
        inner, description = _strip_annotated(ann)
        inner_schema = _schema(inner, dataclass_hints, definitions, show_null)
        return (
            {**inner_schema, "description": description}
            if description
            else inner_schema
        )

    inner, is_optional = _unwrap_optional(ann)
    if is_optional:
        inner_schema = _schema(inner, dataclass_hints, definitions, show_null)
        value = {k: v for k, v in inner_schema.items() if k != "description"}
        if not show_null or not value or _accepts_none(inner):
            return inner_schema
        nullable: dict[str, Any] = {"anyOf": [value, {"type": "null"}]}
        if "description" in inner_schema:
            nullable["description"] = inner_schema["description"]
        return nullable

    if ann is type(None):
        return {"type": "null"}

    origin = get_origin(ann)

    if origin is Literal:
        vals = [_literal_value(member) for member in get_args(ann)]
        schema: dict[str, Any] = {"enum": vals}
        if vals:
            if all(isinstance(v, bool) for v in vals):
                schema["type"] = "boolean"
            elif all(isinstance(v, int) and not isinstance(v, bool) for v in vals):
                schema["type"] = "integer"
            elif all(
                isinstance(v, (int, float)) and not isinstance(v, bool) for v in vals
            ):
                schema["type"] = "number"
            elif all(isinstance(v, str) for v in vals):
                schema["type"] = "string"
        return schema

    if origin in _UNION_TYPES:
        variants = [_schema(a, dataclass_hints, definitions) for a in get_args(ann)]
        return {"anyOf": variants} if all(variants) else {}

    if origin in _ARRAY_TYPES or ann in _ARRAY_TYPES:
        args = get_args(ann)
        if _is_fixed_tuple(ann):
            return {
                "type": "array",
                "prefixItems": [_schema(a, dataclass_hints, definitions) for a in args],
                "minItems": len(args),
                "maxItems": len(args),
            }
        item_schema = _schema(args[0], dataclass_hints, definitions) if args else {}
        return (
            {"type": "array", "items": item_schema}
            if item_schema
            else {"type": "array"}
        )

    if origin is dict or ann is dict:
        args = get_args(ann)
        if len(args) == 2:
            val_schema = _schema(args[1], dataclass_hints, definitions)
            if val_schema:
                return {"type": "object", "additionalProperties": val_schema}
        return {"type": "object"}

    if ann is str:
        return {"type": "string"}
    if ann is int:
        return {"type": "integer"}
    if ann is float:
        return {"type": "number"}
    if ann is bool:
        return {"type": "boolean"}

    if isinstance(ann, type) and issubclass(ann, Enum):
        vals = [member.value for member in ann]
        out: dict[str, Any] = {"enum": vals}
        if vals and all(isinstance(v, str) for v in vals):
            out["type"] = "string"
        elif vals and all(isinstance(v, int) and not isinstance(v, bool) for v in vals):
            out["type"] = "integer"
        return out

    if _is_pydantic_model(ann):
        return _lift_definitions(_pydantic_schema(ann), definitions)

    if dataclasses.is_dataclass(ann) and isinstance(ann, type):
        hints = _field_hints(ann, dataclass_hints)
        props: dict[str, Any] = {}
        req: list[str] = []
        for f in dataclasses.fields(ann):
            if not f.init:
                continue
            f_ann = hints.get(f.name, f.type)
            has_default = (
                f.default is not dataclasses.MISSING
                or f.default_factory is not dataclasses.MISSING
            )
            props[f.name] = _schema(
                f_ann, dataclass_hints, definitions, show_null=not has_default
            )
            if not has_default:
                req.append(f.name)
        schema = {"type": "object", "properties": props}
        if req:
            schema["required"] = req
        return schema

    return {}


def infer_tool_params_schema(fn: Callable[..., Any]) -> dict[str, Any]:
    """Builds the JSON Schema of a function's parameters.

    Each parameter becomes a property typed from its annotation. Its
    description comes from `Annotated[T, "description"]` if present, otherwise
    from the docstring's Google-style `Args:` section. Parameters without a
    default are required. `Optional[T]` shows `null` as a choice only where a
    value is required: a parameter or field with a default shows `T` alone. A
    first parameter named `ctx` or `context` receives the `ToolContext` and is
    left out, as are `*args` and `**kwargs`.

    Args:
        fn: The function to describe.

    Returns:
        A JSON Schema object describing the function's keyword arguments.

    Raises:
        TypeError: The annotation of a parameter the model sees, or of a
            field of a dataclass it takes, names a type that cannot be found,
            or a dataclass it takes contains itself.
    """
    _, param_docs = _parse_docstring(inspect.getdoc(fn))
    return _infer_schema(_Signature(fn), param_docs)


def _infer_schema(signature: _Signature, param_docs: dict[str, str]) -> dict[str, Any]:
    definitions: dict[str, Any] = {}
    properties: dict[str, Any] = {}
    required: list[str] = []
    for p in signature.params:
        ann = signature.hints[p.name]
        is_required = p.default is inspect.Parameter.empty
        try:
            prop_schema = dict(
                _schema(
                    ann, signature.dataclass_hints, definitions, show_null=is_required
                )
            )
        except RecursionError:
            raise TypeError(
                f"parameter '{p.name}' takes a dataclass that contains itself; "
                "describe the arguments with params_schema"
            ) from None
        description = _annotation_description(ann) or param_docs.get(p.name)
        if description:
            prop_schema["description"] = description
        if isinstance(p.default, (str, int, bool)) or (
            isinstance(p.default, float) and math.isfinite(p.default)
        ):
            prop_schema.setdefault("default", p.default)
        properties[p.name] = prop_schema
        if is_required:
            required.append(p.name)

    schema: dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    schema.update(definitions)
    return schema


def _validate_value(
    name: str,
    value: Any,
    ann: Any,
    dataclass_hints: Optional[_DataclassHints] = None,
) -> Any:
    if type(value) is ann and ann in _EXACT_TYPES:
        return value

    if ann is inspect.Parameter.empty or ann is Any:
        return value

    if get_origin(ann) is Annotated:
        return _validate_value(name, value, _strip_annotated(ann)[0], dataclass_hints)

    inner, _ = _unwrap_optional(ann)
    if value is None:
        if _accepts_none(ann):
            return None
        raise ToolArgumentError(f"argument '{name}' cannot be null")
    if ann is type(None):
        raise ToolArgumentError(
            f"argument '{name}' must be null, got {type(value).__name__}"
        )
    if inner is not ann:
        return _validate_value(name, value, inner, dataclass_hints)

    origin = get_origin(ann)
    if origin is Literal:
        for member in get_args(ann):
            allowed = _literal_value(member)
            same_kind = isinstance(allowed, bool) == isinstance(value, bool)
            if member is value or (same_kind and allowed == value):
                return member
        choices = [_literal_value(member) for member in get_args(ann)]
        raise ToolArgumentError(
            f"argument '{name}' must be one of {choices!r}, got {value!r}"
        )

    if origin in _UNION_TYPES:
        errors: list[str] = []
        for variant in get_args(ann):
            try:
                return _validate_value(name, value, variant, dataclass_hints)
            except ToolArgumentError as exc:
                errors.append(str(exc))
        raise ToolArgumentError(
            f"argument '{name}' did not match any allowed type: {'; '.join(errors)}"
        )

    if ann is bool:
        if not isinstance(value, bool):
            raise ToolArgumentError(
                f"argument '{name}' must be a boolean, got {type(value).__name__}"
            )
        return value

    if ann is int:
        if isinstance(value, bool) or not isinstance(value, int):
            raise ToolArgumentError(
                f"argument '{name}' must be an integer, got {type(value).__name__}"
            )
        return value

    if ann is float:
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise ToolArgumentError(
                f"argument '{name}' must be a number, got {type(value).__name__}"
            )
        return float(value)

    if ann is str:
        if not isinstance(value, str):
            raise ToolArgumentError(
                f"argument '{name}' must be a string, got {type(value).__name__}"
            )
        return value

    if origin in _ARRAY_TYPES or ann in _ARRAY_TYPES:
        if not isinstance(value, list):
            raise ToolArgumentError(
                f"argument '{name}' must be a list, got {type(value).__name__}"
            )
        args = get_args(ann)
        if _is_fixed_tuple(ann):
            if len(value) != len(args):
                raise ToolArgumentError(
                    f"argument '{name}' must have exactly {len(args)} items, "
                    f"got {len(value)}"
                )
            elem_anns = list(args)
        else:
            elem_anns = [args[0] if args else Any] * len(value)
        converted = [
            _validate_value(f"{name}[{idx}]", item, elem_ann, dataclass_hints)
            for idx, (item, elem_ann) in enumerate(zip(value, elem_anns))
        ]
        try:
            return (origin or ann)(converted)
        except TypeError as exc:
            raise ToolArgumentError(f"argument '{name}' is invalid: {exc}") from exc

    if origin is dict or ann is dict:
        if not isinstance(value, dict):
            raise ToolArgumentError(
                f"argument '{name}' must be an object, got {type(value).__name__}"
            )
        args = get_args(ann)
        if len(args) == 2:
            val_ann = args[1]
            return {
                k: _validate_value(f"{name}.{k}", v, val_ann, dataclass_hints)
                for k, v in value.items()
            }
        return value

    if isinstance(ann, type) and issubclass(ann, Enum):
        try:
            return ann(value)
        except ValueError as exc:
            raise ToolArgumentError(
                f"argument '{name}' invalid enum value {value!r}"
            ) from exc

    if _is_pydantic_model(ann):
        try:
            return _pydantic_validate(ann, value)
        except Exception as exc:
            raise ToolArgumentError(
                f"argument '{name}' validation failed: {exc}"
            ) from exc

    if dataclasses.is_dataclass(ann) and isinstance(ann, type):
        if isinstance(value, ann):
            return value
        if not isinstance(value, dict):
            raise ToolArgumentError(
                f"argument '{name}' must be an object for {ann.__name__}"
            )
        hints = _field_hints(ann, dataclass_hints)
        kwargs: dict[str, Any] = {}
        valid_fields = {f.name: f for f in dataclasses.fields(ann) if f.init}
        for k in value:
            if k not in valid_fields:
                raise ToolArgumentError(f"argument '{name}' has unexpected field '{k}'")
        for fname, f in valid_fields.items():
            if fname in value:
                kwargs[fname] = _validate_value(
                    f"{name}.{fname}",
                    value[fname],
                    hints.get(fname, f.type),
                    dataclass_hints,
                )
            elif (
                f.default is dataclasses.MISSING
                and f.default_factory is dataclasses.MISSING
            ):
                raise ToolArgumentError(
                    f"argument '{name}' missing required field '{fname}'"
                )
        try:
            return ann(**kwargs)
        except (TypeError, ValueError) as exc:
            raise ToolArgumentError(f"argument '{name}' is invalid: {exc}") from exc

    return value


_PERMISSION_ALIASES = {
    "never": Permission.ALLOW,
    "on_request": Permission.ASK_IF_MUTATING,
    "always": Permission.ASK,
}


def _permission_of(
    permission: Permission | str | None, approval: Optional[bool]
) -> Permission:
    if permission is None:
        if approval is None:
            return Permission.ASK_IF_MUTATING
        return Permission.ASK if approval else Permission.ALLOW
    if isinstance(permission, Permission):
        return permission
    if permission in _PERMISSION_ALIASES:
        return _PERMISSION_ALIASES[permission]
    try:
        return Permission(permission)
    except ValueError:
        choices = ", ".join(p.value for p in Permission)
        raise ValueError(
            f"unknown permission {permission!r}; use one of {choices}"
        ) from None


class Tool:
    """A Python function the model can call.

    Usually created with the `@tool` decorator. The tool's description is the
    function's docstring up to its first section, and each parameter is
    described by `Annotated[T, "description"]` or by the docstring's
    Google-style `Args:` section. Sync functions run in a worker thread and
    async functions run on the event loop. A first parameter named `ctx` or
    `context` receives a `ToolContext` and is hidden from the model.

    Args:
        fn: The function to expose.
        name: Tool name shown to the model. Defaults to the function name.
        description: Overrides the description taken from the docstring.
        params_schema: Overrides the JSON Schema inferred from the signature.
        concurrency: `Concurrency.READ_ONLY_PARALLEL` (the default) lets the
            call run alongside other read-only calls. `Concurrency.EXCLUSIVE`
            runs it alone, and `Concurrency.resource_keyed(key)` serialises it
            with calls that share the key.
        trust: `Trust.UNTRUSTED_EXTERNAL` marks results that carry outside
            content, such as web pages, so the model treats them as data.
        deferred: Hides the tool until the model finds it through tool search.
        timeout_ms: How long a call may run before it fails.
        permission: When a call needs approval, as a `Permission` or its
            value. Defaults to `Permission.ASK_IF_MUTATING`, so a call of an
            exclusive or resource-keyed tool is reviewed as the session's
            mode says. `Permission.ALLOW` runs every call without review.
        approval: Older spelling of `permission`: `True` means
            `Permission.ASK` and `False` means `Permission.ALLOW`. Ignored
            when `permission` is given.
        recovery: What a restart does with a call it interrupted before the
            result was stored, as a `Recovery` or its value. Defaults to
            `Recovery.MANUAL`, which ends the turn with `RecoveryRequired`.

    Attributes:
        name: Tool name shown to the model.
        description: Tool description shown to the model.
        params_schema: JSON Schema of the tool's arguments.
        permission: When a call needs approval.
        recovery: What a restart does with an interrupted call.
        fn: The wrapped function.

    Raises:
        ValueError: `permission` or `recovery` is not a known value.
        TypeError: The annotation of a parameter the model sees, or of a
            field of a dataclass it takes, names a type that cannot be found,
            or a dataclass it takes contains itself and `params_schema` is
            not given.
    """

    def __init__(
        self,
        fn: Callable[..., Any],
        *,
        name: Optional[str] = None,
        description: Optional[str] = None,
        params_schema: Optional[dict[str, Any]] = None,
        concurrency: Concurrency | dict[str, str] = Concurrency.READ_ONLY_PARALLEL,
        trust: Trust = Trust.TRUSTED,
        deferred: bool = False,
        timeout_ms: int = 60_000,
        permission: Permission | str | None = None,
        approval: Optional[bool] = None,
        recovery: Recovery | str = Recovery.MANUAL,
    ) -> None:
        self.fn = fn
        self.name = name or fn.__name__
        summary, param_docs = _parse_docstring(inspect.getdoc(fn))
        self.description = (description or summary or self.name).strip()
        self._signature = _Signature(fn)
        self._is_async = inspect.iscoroutinefunction(fn)
        self.params_schema = (
            params_schema
            if params_schema is not None
            else _infer_schema(self._signature, param_docs)
        )
        self.concurrency: Any = (
            concurrency.value if isinstance(concurrency, Concurrency) else concurrency
        )
        self.trust = trust
        self.deferred = deferred
        self.timeout_ms = timeout_ms
        self.permission = _permission_of(permission, approval)
        try:
            self.recovery = Recovery(recovery)
        except ValueError:
            choices = ", ".join(r.value for r in Recovery)
            raise ValueError(
                f"unknown recovery {recovery!r}; use one of {choices}"
            ) from None

        self.__name__ = self.name
        self.__doc__ = fn.__doc__
        self.__wrapped__ = fn

    @property
    def approval(self) -> bool:
        """Whether calls can need approval, for code written before `permission`."""
        if self.permission is Permission.ASK_IF_MUTATING:
            return self.concurrency != Concurrency.READ_ONLY_PARALLEL.value
        return self.permission is Permission.ASK

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        """Calls the wrapped function directly with the given arguments.

        Args:
            *args: Positional arguments passed to the wrapped function.
            **kwargs: Keyword arguments passed to the wrapped function.

        Returns:
            The wrapped function's return value.
        """
        return self.fn(*args, **kwargs)

    async def invoke(self, ctx: Any, args: dict[str, Any]) -> Any:
        """Calls the function with validated arguments.

        Args:
            ctx: The `ToolContext` passed when the function takes one.
            args: Arguments already checked by `validate_and_coerce`.

        Returns:
            The function's return value.

        Raises:
            RuntimeError: The function raised `StopIteration`, which cannot
                leave a worker thread or a coroutine.
            Exception: Any other error the function raised.
        """
        call_args = (ctx,) if self._signature.takes_ctx else ()
        if self._is_async:
            return await self.fn(*call_args, **args)
        result = await asyncio.to_thread(self._call_in_thread, call_args, args)
        return await result if inspect.isawaitable(result) else result

    def _call_in_thread(self, call_args: tuple[Any, ...], args: dict[str, Any]) -> Any:
        try:
            return self.fn(*call_args, **args)
        except StopIteration as exc:
            raise RuntimeError(f"tool '{self.name}' raised StopIteration") from exc

    def validate_and_coerce(self, args: Any) -> dict[str, Any]:
        """Checks the model's arguments against the signature and converts them.

        Args:
            args: The decoded JSON arguments from the model.

        Returns:
            Keyword arguments ready to pass to the function, with enums,
            dataclasses, Pydantic models, tuples and sets constructed.

        Raises:
            ToolArgumentError: An argument is missing, unexpected or has the
                wrong type.
        """
        if args is None:
            args = {}
        if not isinstance(args, dict):
            raise ToolArgumentError(
                f"tool '{self.name}' expects a JSON object of arguments, got {type(args).__name__}"
            )

        signature = self._signature
        if not signature.accepts_var_kwargs:
            unknown = [k for k in args if k not in signature.hints]
            if unknown:
                raise ToolArgumentError(
                    f"tool '{self.name}' received unexpected argument(s): {', '.join(sorted(unknown))}"
                )

        validated: dict[str, Any] = {}
        for p in signature.params:
            if p.name in args:
                validated[p.name] = _validate_value(
                    p.name,
                    args[p.name],
                    signature.hints[p.name],
                    signature.dataclass_hints,
                )
            elif p.default is inspect.Parameter.empty:
                raise ToolArgumentError(
                    f"tool '{self.name}' missing required argument '{p.name}'"
                )

        if signature.accepts_var_kwargs:
            for k, v in args.items():
                if k not in validated:
                    validated[k] = v

        return validated


@overload
def tool(fn: Callable[..., Any]) -> Tool: ...


@overload
def tool(
    *,
    name: Optional[str] = None,
    description: Optional[str] = None,
    params_schema: Optional[dict[str, Any]] = None,
    concurrency: Concurrency | dict[str, str] = Concurrency.READ_ONLY_PARALLEL,
    trust: Trust = Trust.TRUSTED,
    deferred: bool = False,
    timeout_ms: int = 60_000,
    permission: Permission | str | None = None,
    approval: Optional[bool] = None,
    recovery: Recovery | str = Recovery.MANUAL,
) -> Callable[[Callable[..., Any]], Tool]: ...


def tool(fn: Optional[Callable[..., Any]] = None, **options: Any) -> Any:
    """Turns a function into a `Tool` the model can call.

    Use it bare or with options. The docstring is the model-facing
    description, and its `Args:` section, or `Annotated[T, "description"]`,
    describes each parameter. Both sync and async functions work.

    Args:
        fn: The function, when used as a bare `@tool`. Passing an existing
            `Tool` keeps its settings and applies only the given options.
        **options: Keyword options of `Tool`: `name`, `description`,
            `params_schema`, `concurrency`, `trust`, `deferred`, `timeout_ms`,
            `permission`, `approval` and `recovery`.

    Returns:
        The `Tool`, or a decorator that makes one when called with options.

    Examples:
        ```python
        @tool
        def get_weather(city: str, unit: Literal["c", "f"] = "c") -> dict:
            '''Gets the current weather for a city.

            Args:
                city: City name, such as "Paris".
                unit: Temperature scale.
            '''

        @tool(permission=Permission.ASK, concurrency=Concurrency.EXCLUSIVE)
        async def delete_note(title: Annotated[str, "Exact note title."]) -> str:
            '''Deletes a note.'''

        @tool(recovery=Recovery.RERUN)
        def order_status(order_id: str) -> str:
            '''Looks up where an order is.'''
        ```
    """

    def wrap(target: Callable[..., Any]) -> Tool:
        if not isinstance(target, Tool):
            return Tool(target, **options)
        if not options:
            return target
        settings = {
            "name": target.name,
            "description": target.description,
            "params_schema": target.params_schema,
            "concurrency": target.concurrency,
            "trust": target.trust,
            "deferred": target.deferred,
            "timeout_ms": target.timeout_ms,
            "permission": target.permission,
            "recovery": target.recovery,
        }
        if "approval" in options and "permission" not in options:
            settings.pop("permission")
        return Tool(target.fn, **{**settings, **options})

    return wrap(fn) if fn is not None else wrap
