"""The rows of the comparison: which harness, how many agents, and for how long."""

ROWS: dict[str, tuple[str, int, list[str]]] = {
    "borril-1": ("borril", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "borril-10": ("borril", 10, ["--seconds", "50", "--ramp-s", "3"]),
    "borril-100": ("borril", 100, ["--seconds", "45", "--ramp-s", "10"]),
    "borril-800": ("borril", 800, ["--seconds", "35", "--ramp-s", "16"]),
    "borril-1000": ("borril", 1000, ["--seconds", "35", "--ramp-s", "16"]),
    "borril-1400": ("borril", 1400, ["--seconds", "40", "--ramp-s", "20"]),
    "interactive-2000": (
        "borril",
        2000,
        [
            "--seconds",
            "120",
            "--ramp-s",
            "75",
            "--think-s",
            "60",
            "--idle-evict-s",
            "20",
        ],
    ),
    "chat-1000": ("borril-chat", 1000, ["--seconds", "25", "--ramp-s", "6"]),
    "codex-1": ("codex", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "opencode-1": ("opencode", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "pi-1": ("pi", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "pi-durable-1": ("pi-durable", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "pi-durable-100": ("pi-durable", 100, ["--seconds", "45", "--ramp-s", "10"]),
    "codex-server-100": ("codex-server", 100, ["--seconds", "35", "--ramp-s", "10"]),
    "codex-microvm-1": ("codex-microvm", 1, ["--seconds", "60", "--ramp-s", "0"]),
    "codex-microvm-12": ("codex-microvm", 12, ["--seconds", "40", "--ramp-s", "8"]),
    "codex-microvm-13": ("codex-microvm", 13, ["--seconds", "40", "--ramp-s", "8"]),
}
