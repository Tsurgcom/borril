"""The rows of each suite: which harness, how many agents, and for how long."""

Row = tuple[str, int, list[str]]

LONG_ENOUGH = {
    "borril": {200: 60, 400: 60, 800: 65, 1400: 80, 2000: 100, 2600: 130},
    "pi-durable": {200: 60, 400: 120, 800: 190, 1000: 240},
    "codex-server": {200: 70, 400: 120, 800: 240},
    "fx": {200: 60, 400: 65, 800: 120, 1200: 190},
    "eve": {200: 130, 400: 220},
}


def microvm_row(harness: str, agents: int) -> Row:
    options = ["--seconds", "60", "--ramp-s", "8" if agents > 1 else "0"]
    return f"{harness}-microvm", agents, options


FLEET: dict[str, Row] = {
    "borril-1": ("borril", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "borril-100": ("borril", 100, ["--seconds", "45", "--ramp-s", "10"]),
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
    "fx-1": ("fx", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "fx-100": ("fx", 100, ["--seconds", "45", "--ramp-s", "10"]),
    "eve-1": ("eve", 1, ["--seconds", "65", "--ramp-s", "0"]),
    "eve-100": ("eve", 100, ["--seconds", "75", "--ramp-s", "10"]),
    "pi-durable-100": ("pi-durable", 100, ["--seconds", "45", "--ramp-s", "10"]),
    "codex-server-100": ("codex-server", 100, ["--seconds", "60", "--ramp-s", "10"]),
    **{
        f"{harness}-10": (harness, 10, ["--seconds", "50", "--ramp-s", "3"])
        for harness in LONG_ENOUGH
    },
    **{
        f"{harness}-{agents}": (
            harness,
            agents,
            ["--seconds", str(seconds), "--ramp-s", "12" if agents == 200 else "16"],
        )
        for harness, sizes in LONG_ENOUGH.items()
        for agents, seconds in sizes.items()
    },
    **{
        f"{harness}-microvm-1": microvm_row(harness, 1)
        for harness in ("codex", "opencode", "pi", "pi-durable", "fx", "eve")
    },
}

MICROVM_SIZES = {
    f"{harness}-microvm-{agents}": microvm_row(harness, agents)
    for harness in ("codex", "opencode", "pi", "pi-durable", "fx", "eve")
    for agents in range(2, 41)
}

FILL_TOKENS = 25_000
RAISED_WINDOW = 1_050_000


def context_row(harness: str, agents: int, tokens: int) -> Row:
    options = ["--seconds", "45", "--ramp-s", "0"]
    options += ["--fill-turns", str(tokens // FILL_TOKENS)]
    if harness == "borril-default":
        return harness, agents, options
    if harness == "borril-cold":
        options += ["--think-s", "5", "--idle-evict-s", "0.5"]
    return harness, agents, [*options, "--window", str(RAISED_WINDOW)]


CONTEXT: dict[str, Row] = {
    f"{harness}-{agents}-{tokens // 1000}k": context_row(harness, agents, tokens)
    for agents, harnesses in [
        (
            1,
            [
                "borril",
                "borril-resend",
                "borril-default",
                "borril-cold",
                "codex",
                "opencode",
                "pi",
                "pi-durable",
                "fx",
                "eve",
            ],
        ),
        (
            20,
            [
                "borril",
                "borril-resend",
                "borril-default",
                "borril-cold",
                "codex-server",
                "pi-durable",
                "eve",
            ],
        ),
    ]
    for harness in harnesses
    for tokens in (100_000, 250_000, 500_000)
}

for harness in ("borril", "borril-resend"):
    CONTEXT[f"{harness}-100-500k"] = context_row(harness, 100, 500_000)

for agents in (1, 20):
    for tokens in (100_000, 250_000, 500_000):
        small = ["--seconds", "45", "--ramp-s", "0", "--window", str(RAISED_WINDOW)]
        small += ["--fill-tokens", "1000", "--fill-turns", str(tokens // 1000)]
        CONTEXT[f"borril-small-{agents}-{tokens // 1000}k"] = (
            "borril-small",
            agents,
            small,
        )

SUITES = {
    "fleet": [*FLEET, *MICROVM_SIZES],
    "context": list(CONTEXT),
}
DEFAULT_ROWS = {"fleet": list(FLEET), "context": list(CONTEXT)}
ROWS = {**FLEET, **MICROVM_SIZES, **CONTEXT}
