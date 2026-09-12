"""`learned_state.json` — the persistence Apollo restores on boot."""

from __future__ import annotations

from .read import STATE_DIR, Read, read_json


def learned_state() -> Read:
    """The unified persisted state.

    Only ever read from disk: it is written on shutdown and on checkpoint
    cadence, and there is no socket that serves it. Its age is therefore
    meaningful and always returned - a file older than the daemon's uptime
    means nothing has been checkpointed this boot.
    """
    return read_json(STATE_DIR / "learned_state.json")
