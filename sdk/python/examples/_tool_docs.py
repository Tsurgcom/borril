from pathlib import Path


def with_tool_docs(fn):
    path = Path(fn.__code__.co_filename)
    docs = path.with_name("tool-descriptions.md").read_text(encoding="utf-8")
    heading = f"\n## {path.stem}.{fn.__name__}\n"
    fn.__doc__ = docs.split(heading, 1)[1].split("\n## ", 1)[0].strip()
    return fn
