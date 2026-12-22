from __future__ import annotations

import hashlib
import json
import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Iterable, Mapping, Optional, Union

SkillSource = Union["Skill", str, "os.PathLike[str]"]

_NAME_RE = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_MAX_SKILL_BYTES = 16 * 1024
_MAX_RESOURCE_BYTES = 64 * 1024
_MAX_RESOURCE_FILES = 64
_MAX_RESOURCE_DEPTH = 4
_MAX_RESOURCES_TOTAL = 8 * 1024 * 1024
_RESOURCE_DIRS = ("assets", "references")
_RESOURCE_SUFFIXES = {
    ".md",
    ".txt",
    ".json",
    ".yaml",
    ".yml",
    ".toml",
    ".csv",
    ".tsv",
    ".xml",
}


@dataclass(frozen=True)
class Skill:
    """Instructions the agent can follow for one kind of task.

    An agent sees each skill's name and description. By default the full
    instructions are loaded only when the model asks for them with the
    built-in `load_skill` tool. A pinned skill's instructions are always in
    the prompt instead. Most skills are written as a directory holding a
    `SKILL.md` file in the Agent Skills format and passed to `Agent(skills=...)`
    by path.

    A skill can carry text resources, such as reference documents. They are
    not put in the prompt: when the model loads the skill it sees their
    paths, and it reads one with the built-in `read_skill_resource` tool.

    Registering a changed skill under the same name, for example after
    editing its `SKILL.md`, adds a new version on the daemon instead of
    changing the old one. Agents started afterwards use the new version.
    A session already loaded in the daemon keeps the versions it loaded
    with until it hibernates. Instructions the model already loaded with
    `load_skill` stay in the conversation as they were. A pinned skill is
    part of the prompt prefix, so a session first sees its new version
    when it loads again after hibernating. Earlier messages are never
    rewritten, but that one request can't reuse the cached prefix.

    Args:
        name: Identifier the model uses to load the skill.
        description: What the skill does and when to use it. The model
            decides whether to load the skill from this text.
        instructions: Markdown body the model follows once the skill is
            loaded.
        version: Version recorded with the skill.
        resources: Text files the model can read on demand, keyed by
            skill-relative path such as `references/api.md`. At most 64
            files of 64 KiB each.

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
    resources: Mapping[str, str] = field(default_factory=dict, hash=False)
    _path: Optional[str] = field(
        default=None, init=False, repr=False, compare=False, hash=False
    )

    def __post_init__(self) -> None:
        """Validates the fields and sorts the resources by path."""
        for field_name in ("name", "description", "instructions"):
            if not str(getattr(self, field_name)).strip():
                raise ValueError(f"skill {field_name} must not be empty")
        resources = dict(sorted(dict(self.resources).items()))
        if len(resources) > _MAX_RESOURCE_FILES:
            raise ValueError(
                f"skill {self.name} has more than {_MAX_RESOURCE_FILES} resources"
            )
        for rel, text in resources.items():
            if not isinstance(rel, str) or not isinstance(text, str):
                raise TypeError("skill resources map str paths to str contents")
            if len(text.encode("utf-8")) > _MAX_RESOURCE_BYTES:
                raise ValueError(
                    f"skill resource {rel} exceeds {_MAX_RESOURCE_BYTES} bytes"
                )
        object.__setattr__(self, "resources", resources)

    @classmethod
    def from_path(cls, path: str | os.PathLike[str]) -> "Skill":
        """Reads one skill from a directory containing `SKILL.md`.

        `SKILL.md` starts with YAML frontmatter between `---` lines holding
        `name` and `description`, followed by the Markdown instructions.
        Other frontmatter keys are ignored. The name, description and size
        limits match Borril's Rust loader. The frontmatter parser handles
        plain, quoted and block scalars but is not a full YAML parser.

        The skill remembers its directory. An `Agent` reads it from there
        again when it starts, and a client when it reconnects to the
        daemon, so edits made since are registered as a new version.

        Text files under `assets/` and `references/` become the skill's
        resources, with the same rules as Borril's Rust loader: files ending
        in `.md`, `.txt`, `.json`, `.yaml`, `.yml`, `.toml`, `.csv`, `.tsv`
        or `.xml`, at most four directories deep, skipping hidden names. Other
        files are ignored.

        Args:
            path: The skill directory, or its `SKILL.md` file.

        Returns:
            The parsed skill.

        Raises:
            ValueError: The file is missing required frontmatter, the name is
                not a lowercase hyphenated identifier of at most 64 characters
                matching its directory, the description is empty or longer
                than 1024 characters, the instructions are empty, the file
                is larger than 16 KiB, or a resource is a symlink, is not
                UTF-8, or breaks the size limits.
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
        skill = cls(
            name=name,
            description=description,
            instructions=body,
            resources=_read_resources(file.parent),
        )
        object.__setattr__(skill, "_path", os.path.abspath(file.parent))
        return skill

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
        wire: dict[str, Any] = {
            "id": self.name,
            "version": self.version,
            "summary": self.description,
            "body_md": self.instructions,
            "sha256": self.sha256,
        }
        if self.resources:
            wire["resources"] = dict(self.resources)
        return wire


def _read_resources(skill_dir: Path) -> dict[str, str]:
    """Reads the text resources under a skill's resource directories."""
    resources: dict[str, str] = {}
    total = 0

    def walk(directory: Path, prefix: str, depth: int) -> None:
        nonlocal total
        for entry in sorted(directory.iterdir(), key=lambda p: p.name):
            name = entry.name
            if (
                name.startswith(".")
                or "\\" in name
                or "`" in name
                or any(ord(ch) < 32 or ord(ch) == 127 for ch in name)
            ):
                continue
            rel = f"{prefix}/{name}"
            if entry.is_symlink():
                raise ValueError(
                    f"{entry}: symlinked skill resources are not supported"
                )
            if entry.is_dir():
                if depth >= _MAX_RESOURCE_DEPTH:
                    raise ValueError(
                        f"{entry}: skill resource directory nesting is too deep"
                    )
                walk(entry, rel, depth + 1)
            elif entry.is_file() and entry.suffix.lower() in _RESOURCE_SUFFIXES:
                if len(resources) >= _MAX_RESOURCE_FILES:
                    raise ValueError(
                        f"{entry}: skill has more than {_MAX_RESOURCE_FILES} resources"
                    )
                if len(rel.encode("utf-8")) > 220 or '"' in rel:
                    raise ValueError(
                        f"{entry}: resource path must be at most 220 bytes "
                        "and contain no double quotes"
                    )
                data = entry.read_bytes()
                if len(data) > _MAX_RESOURCE_BYTES:
                    raise ValueError(
                        f"{entry}: file exceeds {_MAX_RESOURCE_BYTES} bytes"
                    )
                total += len(data)
                if total > _MAX_RESOURCES_TOTAL:
                    raise ValueError(
                        f"{skill_dir}: resources exceed {_MAX_RESOURCES_TOTAL} bytes"
                    )
                try:
                    resources[rel] = data.decode("utf-8")
                except UnicodeDecodeError as exc:
                    raise ValueError(
                        f"{entry}: skill files must be UTF-8 text"
                    ) from exc

    for folder in _RESOURCE_DIRS:
        path = skill_dir / folder
        if path.is_symlink() or (path.exists() and not path.is_dir()):
            raise ValueError(f"{path}: resource directory must be a real directory")
        if path.is_dir():
            walk(path, folder, 1)
    return resources


def resolve_skills(
    available: Iterable[SkillSource], pinned: Iterable[SkillSource] = ()
) -> tuple[list[Skill], list[Skill]]:
    """Resolves skill objects and paths into available and pinned skills.

    Pinned skills are resolved first, so an available skill with the same name
    must be identical to the pinned one.

    Args:
        available: Skills or paths of skills the model can load on demand.
        pinned: Skills or paths of skills always included in the prompt.

    Returns:
        A tuple of the available skills and the pinned skills.

    Raises:
        ValueError: No skill is found at a path, a skill is invalid, or two
            different skills share a name.
        TypeError: A source is not a `Skill` or a path.
    """
    pinned_skills = _dedupe(_expand(pinned), {})
    seen = {skill.name: skill for skill in pinned_skills}
    available_skills = _dedupe(_expand(available), seen)
    return available_skills, pinned_skills


def _expand(sources: Iterable[SkillSource]) -> list[Skill]:
    """Expands skill objects and paths, including a single non-list source."""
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
    """Drops repeated skills, rejecting different skills with the same name."""
    out: list[Skill] = []
    for skill in skills:
        existing = seen.get(skill.name)
        if existing is None:
            seen[skill.name] = skill
            out.append(skill)
        elif existing != skill:
            first, second = (
                s._path or "a Skill built in code" for s in (existing, skill)
            )
            raise ValueError(
                f"two different skills are named '{skill.name}', "
                f"from {first} and from {second}"
            )
    return out


def _split_frontmatter(source: str, file: Path) -> tuple[dict[str, str], str]:
    """Splits a skill file into its parsed frontmatter and body text."""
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
    """Parses the limited YAML frontmatter supported for skills."""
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
    """Joins one frontmatter value from its lines, unquoting and dropping comments."""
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
