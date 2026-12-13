from __future__ import annotations

import dataclasses
import inspect
import re
import types
from enum import Enum
from typing import (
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

from .types import Concurrency, Trust


class ToolArgumentError(ValueError):
    pass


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


def _parse_docstring(doc: Optional[str]) -> tuple[str, dict[str, str]]:

    if not doc:
        return "", {}
    cleaned = inspect.cleandoc(doc)
    lines = cleaned.splitlines()
    param_docs: dict[str, str] = {}
    summary_lines: list[str] = []

    sphinx_re = re.compile(r"^\s*:param\s+(?:[^:]+\s+)?([A-Za-z_]\w*)\s*:\s*(.*)$")

    in_args_section = False
    in_numpy_params = False
    current_param: Optional[str] = None
    section_headers = {
        "args:",
        "arguments:",
        "parameters:",
        "params:",
        "returns:",
        "return:",
        "raises:",
        "yields:",
        "examples:",
        "example:",
        "notes:",
    }

    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        lower = stripped.lower()

        m_sphinx = sphinx_re.match(line)
        if m_sphinx:
            pname, pdesc = m_sphinx.group(1), m_sphinx.group(2).strip()
            param_docs[pname] = pdesc
            current_param = pname
            i += 1
            continue

        if (
            lower in ("parameters", "args", "arguments")
            and i + 1 < len(lines)
            and re.match(r"^\s*-{3,}\s*$", lines[i + 1])
        ):
            in_numpy_params = True
            in_args_section = False
            current_param = None
            i += 2
            continue

        if in_numpy_params:
            if (
                stripped
                and i + 1 < len(lines)
                and re.match(r"^\s*-{3,}\s*$", lines[i + 1])
            ):
                in_numpy_params = False
                current_param = None
                i += 2
                continue
            if not line.startswith((" ", "\t")) and stripped:
                pname = stripped.split(":", 1)[0].strip()
                if re.match(r"^[A-Za-z_]\w*$", pname):
                    current_param = pname
                    param_docs.setdefault(pname, "")
            elif current_param and stripped:
                prev = param_docs.get(current_param, "")
                param_docs[current_param] = f"{prev} {stripped}".strip()
            i += 1
            continue

        if lower in section_headers:
            in_args_section = lower in ("args:", "arguments:", "parameters:", "params:")
            current_param = None
            i += 1
            continue

        if in_args_section:
            m_google = re.match(
                r"^\s+([A-Za-z_]\w*)(?:\s*\([^)]*\))?\s*:\s*(.*)$", line
            )
            if m_google:
                pname, pdesc = m_google.group(1), m_google.group(2).strip()
                param_docs[pname] = pdesc
                current_param = pname
            elif current_param and stripped and line.startswith(("    ", "\t")):
                prev = param_docs.get(current_param, "")
                param_docs[current_param] = f"{prev} {stripped}".strip()
            elif not stripped:
                current_param = None
            i += 1
            continue

        if not stripped.startswith((":return", ":rtype", ":raises")):
            summary_lines.append(line)
        i += 1

    summary = "\n".join(summary_lines).strip()
    return summary, param_docs


def _unwrap_optional(ann: Any) -> tuple[Any, bool]:
    origin = get_origin(ann)
    if origin in (Union, getattr(types, "UnionType", Union)):
        args = get_args(ann)
        if type(None) in args:
            non_none = [a for a in args if a is not type(None)]
            if len(non_none) == 1:
                return non_none[0], True
    return ann, False


def python_type_to_json_schema(ann: Any) -> dict[str, Any]:

    if ann is inspect.Parameter.empty or ann is Any:
        return {}

    inner, _is_opt = _unwrap_optional(ann)
    ann = inner

    if ann is type(None):
        return {"type": "null"}

    origin = get_origin(ann)

    if origin is Literal:
        vals = list(get_args(ann))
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

    if origin in (Union, getattr(types, "UnionType", Union)):
        variants = [python_type_to_json_schema(a) for a in get_args(ann)]
        variants = [v for v in variants if v]
        return {"anyOf": variants} if variants else {}

    if origin in (list, tuple, set, frozenset):
        args = get_args(ann)
        if origin is tuple and args and not (len(args) == 2 and args[1] is Ellipsis):
            return {
                "type": "array",
                "prefixItems": [python_type_to_json_schema(a) for a in args],
            }
        item_schema = python_type_to_json_schema(args[0]) if args else {}
        return (
            {"type": "array", "items": item_schema}
            if item_schema
            else {"type": "array"}
        )

    if origin is dict or ann is dict:
        args = get_args(ann)
        if len(args) == 2:
            val_schema = python_type_to_json_schema(args[1])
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
        return _pydantic_schema(ann)

    if dataclasses.is_dataclass(ann) and isinstance(ann, type):
        try:
            hints = get_type_hints(ann)
        except Exception:
            hints = {}
        props: dict[str, Any] = {}
        req: list[str] = []
        for f in dataclasses.fields(ann):
            f_ann = hints.get(f.name, f.type)
            props[f.name] = python_type_to_json_schema(f_ann)
            has_default = (
                f.default is not dataclasses.MISSING
                or f.default_factory is not dataclasses.MISSING
            )
            if not has_default:
                req.append(f.name)
        schema = {"type": "object", "properties": props}
        if req:
            schema["required"] = req
        return schema

    return {}


def infer_tool_params_schema(fn: Callable[..., Any]) -> dict[str, Any]:

    sig = inspect.signature(fn)
    try:
        hints = get_type_hints(fn)
    except Exception:
        hints = {}

    _, param_docs = _parse_docstring(inspect.getdoc(fn))

    params = list(sig.parameters.values())
    if params and params[0].name in ("ctx", "context"):
        params = params[1:]

    properties: dict[str, Any] = {}
    required: list[str] = []
    for p in params:
        if p.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            continue
        ann = hints.get(p.name, p.annotation)
        prop_schema = python_type_to_json_schema(ann)
        if p.name in param_docs and param_docs[p.name]:
            prop_schema = dict(prop_schema)
            prop_schema["description"] = param_docs[p.name]
        if p.default is not inspect.Parameter.empty and p.default is not None:
            if isinstance(p.default, (str, int, float, bool)):
                prop_schema = dict(prop_schema)
                prop_schema.setdefault("default", p.default)
        properties[p.name] = prop_schema
        if p.default is inspect.Parameter.empty:
            required.append(p.name)

    schema: dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    return schema


def _validate_value(name: str, value: Any, ann: Any) -> Any:
    if ann is inspect.Parameter.empty or ann is Any:
        return value

    inner, is_opt = _unwrap_optional(ann)
    if value is None:
        if is_opt or ann is type(None):
            return None
        raise ToolArgumentError(f"argument '{name}' cannot be null")
    ann = inner

    origin = get_origin(ann)
    if origin is Literal:
        allowed = get_args(ann)
        if value not in allowed:
            raise ToolArgumentError(
                f"argument '{name}' must be one of {list(allowed)!r}, got {value!r}"
            )
        return value

    if origin in (Union, getattr(types, "UnionType", Union)):
        errors: list[str] = []
        for variant in get_args(ann):
            try:
                return _validate_value(name, value, variant)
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

    if origin in (list, tuple, set, frozenset):
        if not isinstance(value, list):
            raise ToolArgumentError(
                f"argument '{name}' must be a list, got {type(value).__name__}"
            )
        args = get_args(ann)
        elem_ann = args[0] if args else Any
        converted = [
            _validate_value(f"{name}[{idx}]", item, elem_ann)
            for idx, item in enumerate(value)
        ]
        if origin is tuple:
            return tuple(converted)
        if origin is set:
            return set(converted)
        if origin is frozenset:
            return frozenset(converted)
        return converted

    if origin is dict or ann is dict:
        if not isinstance(value, dict):
            raise ToolArgumentError(
                f"argument '{name}' must be an object, got {type(value).__name__}"
            )
        args = get_args(ann)
        if len(args) == 2:
            val_ann = args[1]
            return {
                k: _validate_value(f"{name}.{k}", v, val_ann) for k, v in value.items()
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
        try:
            hints = get_type_hints(ann)
        except Exception:
            hints = {}
        kwargs: dict[str, Any] = {}
        valid_fields = {f.name: f for f in dataclasses.fields(ann)}
        for k in value:
            if k not in valid_fields:
                raise ToolArgumentError(f"argument '{name}' has unexpected field '{k}'")
        for fname, f in valid_fields.items():
            if fname in value:
                kwargs[fname] = _validate_value(
                    f"{name}.{fname}", value[fname], hints.get(fname, f.type)
                )
            elif (
                f.default is dataclasses.MISSING
                and f.default_factory is dataclasses.MISSING
            ):
                raise ToolArgumentError(
                    f"argument '{name}' missing required field '{fname}'"
                )
        return ann(**kwargs)

    return value


class Tool:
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
        approval: bool = False,
    ) -> None:
        self.fn = fn
        self.name = name or fn.__name__
        summary, _ = _parse_docstring(inspect.getdoc(fn))
        self.description = (description or summary or self.name).strip()
        self.params_schema = (
            params_schema if params_schema is not None else infer_tool_params_schema(fn)
        )
        self.concurrency: Any = (
            concurrency.value if isinstance(concurrency, Concurrency) else concurrency
        )
        self.trust = trust
        self.deferred = deferred
        self.timeout_ms = timeout_ms
        self.approval = approval

        self.__name__ = self.name
        self.__doc__ = fn.__doc__
        self.__wrapped__ = fn
        self._borril_tool_name = self.name

        self._sig = inspect.signature(fn)
        try:
            self._hints = get_type_hints(fn)
        except Exception:
            self._hints = {}
        params = list(self._sig.parameters.values())
        self._takes_ctx = bool(params and params[0].name in ("ctx", "context"))
        self._user_params = params[1:] if self._takes_ctx else params
        self._accepts_var_kwargs = any(
            p.kind is inspect.Parameter.VAR_KEYWORD for p in self._user_params
        )

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return self.fn(*args, **kwargs)

    def validate_and_coerce(self, args: Any) -> dict[str, Any]:

        if args is None:
            args = {}
        if not isinstance(args, dict):
            raise ToolArgumentError(
                f"tool '{self.name}' expects a JSON object of arguments, got {type(args).__name__}"
            )

        named_params = {
            p.name: p
            for p in self._user_params
            if p.kind
            not in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD)
        }

        if not self._accepts_var_kwargs:
            unknown = [k for k in args if k not in named_params]
            if unknown:
                raise ToolArgumentError(
                    f"tool '{self.name}' received unexpected argument(s): {', '.join(sorted(unknown))}"
                )

        validated: dict[str, Any] = {}
        for pname, p in named_params.items():
            if pname in args:
                ann = self._hints.get(pname, p.annotation)
                validated[pname] = _validate_value(pname, args[pname], ann)
            elif p.default is inspect.Parameter.empty:
                raise ToolArgumentError(
                    f"tool '{self.name}' missing required argument '{pname}'"
                )

        if self._accepts_var_kwargs:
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
    approval: bool = False,
) -> Callable[[Callable[..., Any]], Tool]: ...


def tool(
    fn: Optional[Callable[..., Any]] = None,
    *,
    name: Optional[str] = None,
    description: Optional[str] = None,
    params_schema: Optional[dict[str, Any]] = None,
    concurrency: Concurrency | dict[str, str] = Concurrency.READ_ONLY_PARALLEL,
    trust: Trust = Trust.TRUSTED,
    deferred: bool = False,
    timeout_ms: int = 60_000,
    approval: bool = False,
) -> Any:

    def wrap(target: Callable[..., Any]) -> Tool:
        return Tool(
            target,
            name=name,
            description=description,
            params_schema=params_schema,
            concurrency=concurrency,
            trust=trust,
            deferred=deferred,
            timeout_ms=timeout_ms,
            approval=approval,
        )

    if fn is not None:
        return wrap(fn)
    return wrap
