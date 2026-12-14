from __future__ import annotations

import sys

from .cli import _load_agent, main

__all__ = ["_load_agent", "main"]

if __name__ == "__main__":
    sys.exit(main())
