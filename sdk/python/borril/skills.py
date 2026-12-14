from __future__ import annotations

import hashlib
import json
import os
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Union

SkillSource = Union["Skill", str, "os.PathLike[str]"]

_NAME_RE = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_MAX_SKILL_BYTES = 16 * 1024


@dataclass(frozen=True)
class Skill:
    """Instructions the agent can follow for one kind of task.

    An agent sees each skill's name and description. By default the full
    instructions are loaded only when the model asks for them with the
    built-in `load_skill` tool. A pinned skill's instructions are always in
    the prompt instead. Most skills are written as a directory holding a
    `SKILL.md` file in the Agent Skills format and passed to `Agent(skills=...)`
    by path.

    A skill is immutable once registered with a daemon: registering a
    different body or version under the same name fails until that daemon
    restarts.

    Args:
        name: Identifier the model uses to load the skill.
        description: What the skill does and when to use it. The model
            decides whether to load the skill from this text.
        instructions: Markdown body the model follows once the skill is
            loaded.
        version: Version recorded with the skill.

    Examples:
        ```python
        review = Skill(
            name="code-review",
            description="Review a diff for bugs. Use when asked for a review.",
            instructions="Read the whole diff before commenting. ...",
        )
        agent = Agent(model=..., skills=[review, "./skills"])
        ```
    """

    name: str
    description: str
    instructions: str
    version: str = "1.0.0"

    def __post_init__(self) -> None:
        for field_name in ("name", "description", "instructions"):
            if not str(getattr(self, field_name)).strip():
                raise ValueError(f"skill {field_name} must not be empty")

    @classmethod
    def from_path(cls, path: str | os.PathLike[str]) -> "Skill":
        """Reads one skill from a directory containing `SKILL.md`.

        `SKILL.md` starts with YAML frontmatter between `---` lines holding
        `name` and `description`, followed by the Markdown instructions.
        Other frontmatter keys are ignored. The name, description and size
        limits match Borril's Rust loader. The frontmatter parser handles
        plain, quoted and block scalars but is not a full YAML parser.

        Only `SKILL.md` is read. Files under `assets/` or `references/` are
        not sent to the daemon, so the instructions must not depend on them.

        Args:
            path: The skill directory, or its `SKILL.md` file.

        Returns:
            The parsed skill.

        Raises:
            ValueError: The file is missing required frontmatter, the name is
                not a lowercase hyphenated identifier of at most 64 characters
                matching its directory, the description is empty or longer
                than 1024 characters, the instructions are empty, or the file
                is larger than 16 KiB.
            OSError: The file cannot be read.
        """
        file = Path(path)
        if file.is_dir():
            file = file / "SKILL.md"
        data = file.read_bytes()
        if len(data) > _MAX_SKILL_BYTES:
            raise ValueError(f"{file}: file exceeds {_MAX_SKILL_BYTES} bytes")
        try:
            source = data.decode("utf-8")
        except UnicodeDecodeError as exc:
            raise ValueError(f"{file}: skill files must be UTF-8 text") from exc
        fields, body = _split_frontmatter(source, file)
        name = fields.get("name", "")
        if (
            len(name) > 64
            or not _NAME_RE.match(name)
            or name != Path(os.path.abspath(file)).parent.name
        ):
            raise ValueError(
                f"{file}: name must match its directory and be a lowercase "
                "hyphenated identifier of at most 64 characters"
            )
        raw_description = fields.get("description", "").strip()
        description = " ".join(raw_description.split())
        if not description or len(raw_description) > 1024:
            raise ValueError(f"{file}: description must contain 1-1024 characters")
        if not body:
            raise ValueError(f"{file}: skill instructions are empty")
        return cls(name=name, description=description, instructions=body)

    @classmethod
    def discover(cls, path: str | os.PathLike[str]) -> list["Skill"]:
        """Reads every skill at a path.

        Args:
            path: A skill directory containing `SKILL.md`, its `SKILL.md`
                file, or a directory whose subdirectories are skill
                directories.

        Returns:
            The skills, sorted by directory name.

        Raises:
            ValueError: No skill was found, or a skill is invalid.
            OSError: A file cannot be read.
        """
        root = Path(path)
        if root.is_file() or (root / "SKILL.md").is_file():
            return [cls.from_path(root)]
        if not root.is_dir():
            raise ValueError(f"{root}: not a skill directory")
        skills = [
            cls.from_path(child)
            for child in sorted(root.iterdir())
            if child.is_dir() and (child / "SKILL.md").is_file()
        ]
        if not skills:
            raise ValueError(f"{root}: no SKILL.md found in it or its subdirectories")
        return skills

    @property
    def sha256(self) -> str:
        """Hex SHA-256 of the instructions, checked by the daemon."""
        return hashlib.sha256(self.instructions.encode("utf-8")).hexdigest()

    def to_wire(self) -> dict[str, Any]:
        """Returns the `registry.register_skill` parameters for this skill."""
        return {
            "id": self.name,
            "version": self.version,
            "summary": self.description,
            "body_md": self.instructions,
            "sha256": self.sha256,
        }


def resolve_skills(
    available: Iterable[SkillSource], pinned: Iterable[SkillSource] = ()
) -> tuple[list[Skill], list[Skill]]:
    pinned_skills = _dedupe(_expand(pinned), {})
    seen = {skill.name: skill for skill in pinned_skills}
    available_skills = _dedupe(_expand(available), seen)
    return available_skills, pinned_skills


def _expand(sources: Iterable[SkillSource]) -> list[Skill]:
    if isinstance(sources, (str, os.PathLike, Skill)):
        sources = [sources]
    out: list[Skill] = []
    for source in sources:
        if isinstance(source, Skill):
            out.append(source)
        elif isinstance(source, (str, os.PathLike)):
            out.extend(Skill.discover(source))
        else:
            raise TypeError(f"expected a Skill or a path, got {source!r}")
    return out


def _dedupe(skills: list[Skill], seen: dict[str, Skill]) -> list[Skill]:
    out: list[Skill] = []
    for skill in skills:
        existing = seen.get(skill.name)
        if existing is None:
            seen[skill.name] = skill
            out.append(skill)
        elif existing != skill:
            raise ValueError(f"two different skills are named '{skill.name}'")
    return out


def _split_frontmatter(source: str, file: Path) -> tuple[dict[str, str], str]:
    lines = source.removeprefix("﻿").splitlines(keepends=True)
    if not lines or lines[0].rstrip("\r\n") != "---":
        raise ValueError(f"{file}: expected YAML frontmatter starting with ---")
    for end, line in enumerate(lines[1:], start=1):
        if line.rstrip("\r\n") == "---":
            break
    else:
        raise ValueError(f"{file}: missing closing frontmatter delimiter")
    return _parse_frontmatter(lines[1:end], file), "".join(lines[end + 1 :]).strip()


def _parse_frontmatter(lines: list[str], file: Path) -> dict[str, str]:
    entries: list[tuple[str, list[str]]] = []
    for raw in lines:
        line = raw.rstrip("\r\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if line[0] in " \t":
            if entries:
                entries[-1][1].append(line.strip())
            continue
        key, sep, value = line.partition(":")
        if not sep:
            raise ValueError(f"{file}: invalid frontmatter line {line!r}")
        value = value.strip()
        entries.append((key.strip(), [value] if value else []))
    fields = {key: _scalar(parts) for key, parts in entries}
    for key, parts in entries:
        plain = parts and parts[0][:1] not in ("'", '"', "|", ">")
        if key in ("name", "description") and plain and ": " in fields[key]:
            raise ValueError(f"{file}: quote the {key} value, it contains ': '")
    return fields


def _scalar(parts: list[str]) -> str:
    if parts and re.fullmatch(r"[|>][+-]?", parts[0]):
        return " ".join(parts[1:])
    text = " ".join(parts)
    double = re.fullmatch(r'("(?:[^"\\]|\\.)*")\s*(?:#.*)?', text)
    if double:
        try:
            return str(json.loads(double.group(1)))
        except ValueError:
            return double.group(1)[1:-1]
    single = re.fullmatch(r"'((?:[^']|'')*)'\s*(?:#.*)?", text)
    if single:
        return single.group(1).replace("''", "'")
    return re.split(r"\s+#", text, maxsplit=1)[0]
