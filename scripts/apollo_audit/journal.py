"""`journal.jsonl` — the record of what Apollo actually did."""

from __future__ import annotations

from typing import Callable, Optional

from .read import STATE_DIR, Read, read_jsonl


def journal_entries(
    keep: Optional[Callable[[dict], bool]] = None,
    limit: Optional[int] = None,
) -> Read:
    """Journal records, with the count of lines that would not parse.

    The value is `{"records": [...], "malformed": n}`. `malformed` is part of
    the answer rather than a warning nobody reads: a journal tail caught
    mid-write loses its last line, and a caller drawing conclusions from the
    most recent events needs to know one went missing.
    """
    result = read_jsonl(STATE_DIR / "journal.jsonl", keep=keep)
    if not result or limit is None:
        return result
    payload = dict(result.value)
    payload["records"] = payload["records"][-limit:]
    return Read(value=payload, source=result.source, age_secs=result.age_secs)
