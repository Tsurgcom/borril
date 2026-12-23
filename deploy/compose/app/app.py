"""Sample host: connects to borrild over TCP with TLS and runs one agent turn."""

import os
import sys
import time
from pathlib import Path

from borril import Agent

ADDRESS = os.environ.get("BORRIL_ADDRESS", "borrild:7443")
TOKEN_FILE = Path(os.environ.get("BORRIL_AUTH_TOKEN_FILE", "/run/secrets/borril_token"))
CA_FILE = os.environ.get("BORRIL_TLS_CA_FILE", "/run/secrets/borril_ca")
MODEL = os.environ.get("BORRIL_MODEL", "anthropic/claude-sonnet-5-5")
PROMPT = os.environ.get("APP_PROMPT", "Say hello.")


def main() -> int:
    agent = Agent(
        name="compose-sample",
        model=MODEL,
        instructions="You are a terse assistant.",
        address=ADDRESS,
        auth_token=TOKEN_FILE.read_text().strip(),
        tls_ca_file=CA_FILE,
    )
    reply = agent.ask(PROMPT)
    print(f"app: reply: {reply}", flush=True)
    Path("/tmp/turn-ok").write_text("ok")
    if "--once" in sys.argv:
        return 0
    while True:
        time.sleep(3600)


if __name__ == "__main__":
    sys.exit(main())
