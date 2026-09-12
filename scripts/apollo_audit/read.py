"""How Apollo's audit tools read production, and how they admit they could not.

Every script here used to carry its own reader, and every one of them turned a
failure into an empty value:

    except Exception:
        return []

A permission error, a daemon that was not running, a `sudo` ticket that had
expired and a genuinely empty journal all arrived at the caller as the same
`[]`. `apollo-regression-probe.py` is the one that matters most - it reports
behavioural regressions in production - and it would print a clean "nothing
wrong" report having read nothing at all.

So the one rule this module exists to enforce: **absence is not a value.** A
read that failed returns `Read(value=None, error=...)`, which is false in a
boolean test and cannot be iterated or subscripted by accident. Provenance and
age travel with the data, because "stale" and "missing" are different problems
and a 28-minute-old metrics file once cost a whole diagnosis.

Standard library only, and Python 3.9 syntax: these run as root, on a machine
in trouble, with no virtualenv to activate first.
"""

from __future__ import annotations

import json
import os
import subprocess
import time
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, Callable, Optional

STATE_DIR = Path(os.environ.get("APOLLO_STATE_DIR", "/var/lib/apollo"))
CTL = os.environ.get("APOLLO_CTL", "apollo-optimizerctl")

DEFAULT_TIMEOUT_SECS = 5


class Source(Enum):
    """Where a value actually came from.

    The socket answers with what the daemon holds right now; a file answers
    with whatever was last written to it, which can be minutes behind. A
    caller that cannot tell them apart cannot judge freshness.
    """

    CTL = "ctl"
    DIRECT = "direct"
    SUDO = "sudo"


@dataclass(frozen=True)
class Read:
    """One attempt to read something, successful or not.

    `value is None` always means the read failed, and `error` says why. No
    caller has to guess whether an empty result is an answer.
    """

    value: Optional[Any] = None
    source: Optional[Source] = None
    error: Optional[str] = None
    age_secs: Optional[float] = None

    def __bool__(self) -> bool:
        return self.value is not None

    @property
    def ok(self) -> bool:
        return self.value is not None

    def unwrap_or(self, fallback: Any) -> Any:
        """The value, or an explicit fallback the caller chose knowingly.

        Use this where a default is genuinely correct. Do not use it to make a
        failed read look like an empty one - that is the bug this module was
        written to remove.
        """
        return self.value if self.ok else fallback

    def describe(self) -> str:
        if not self.ok:
            return "unreadable: {}".format(self.error or "unknown")
        where = self.source.value if self.source else "?"
        if self.age_secs is None:
            return "ok via {}".format(where)
        return "ok via {} ({:.0f}s old)".format(where, self.age_secs)


def failed(error: str) -> Read:
    return Read(value=None, error=error)


def _age_of(path: Path) -> Optional[float]:
    try:
        return max(0.0, time.time() - path.stat().st_mtime)
    except OSError:
        return None


def run_command(argv, timeout: float = DEFAULT_TIMEOUT_SECS) -> Read:
    """Run a command and return its stdout, or say why it could not.

    `check=True` is deliberate. None of the 26 subprocess calls this replaces
    passed it, so a command that failed handed back an empty string that read
    as a legitimately empty answer.
    """
    try:
        completed = subprocess.run(
            list(argv),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=True,
        )
    except FileNotFoundError:
        return failed("{} not found".format(argv[0]))
    except subprocess.TimeoutExpired:
        return failed("{} timed out after {}s".format(argv[0], timeout))
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or "").strip().splitlines()
        tail = detail[-1] if detail else "exit {}".format(error.returncode)
        return failed("{} failed: {}".format(argv[0], tail))
    except OSError as error:
        return failed("{} could not run: {}".format(argv[0], error))
    return Read(value=completed.stdout, source=Source.DIRECT)


def read_text(path: Path, max_bytes: Optional[int] = None) -> Read:
    """Read a file directly, then via `sudo -n` if permission was refused.

    `sudo -n` never prompts. A daemon tool that blocks on a password is worse
    than one that reports it cannot read: the first hangs a cron job, the
    second is a result.
    """
    try:
        with path.open("r", encoding="utf-8", errors="replace") as handle:
            body = handle.read() if max_bytes is None else handle.read(max_bytes)
        return Read(value=body, source=Source.DIRECT, age_secs=_age_of(path))
    except FileNotFoundError:
        return failed("{} does not exist".format(path))
    except PermissionError:
        pass
    except OSError as error:
        return failed("{} unreadable: {}".format(path, error))

    elevated = run_command(["sudo", "-n", "cat", str(path)])
    if not elevated:
        return failed(
            "{} needs root and sudo did not grant it ({})".format(path, elevated.error)
        )
    body = elevated.value
    if max_bytes is not None:
        body = body[:max_bytes]
    return Read(value=body, source=Source.SUDO, age_secs=_age_of(path))


def read_json(path: Path) -> Read:
    """A JSON document, or the reason there isn't one.

    A truncated or corrupt file is reported as such rather than as an empty
    object. Apollo writes these from a live daemon; catching a half-written
    file is a real outcome, and pretending it was `{}` hides a persistence
    bug behind a clean-looking report.
    """
    text = read_text(path)
    if not text:
        return text
    try:
        parsed = json.loads(text.value)
    except json.JSONDecodeError as error:
        return failed("{} is not valid JSON: {}".format(path, error))
    return Read(value=parsed, source=text.source, age_secs=text.age_secs)


def read_jsonl(path: Path, keep: Optional[Callable[[dict], bool]] = None) -> Read:
    """Every parsable record of a JSON-lines file, with the unparsable ones counted.

    A single corrupt line - the last one, usually, because the daemon was
    mid-write - must not discard the file. But the count is returned so a
    caller can tell a clean read from a salvaged one.
    """
    text = read_text(path)
    if not text:
        return text
    records = []
    malformed = 0
    for line in text.value.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            malformed += 1
            continue
        if keep is None or keep(record):
            records.append(record)
    return Read(
        value={"records": records, "malformed": malformed},
        source=text.source,
        age_secs=text.age_secs,
    )


def read_jsonl_tail(path: Path, lines: int) -> Read:
    """The last `lines` records, without reading the whole file.

    The journal reaches megabytes on a machine that has been up for a while,
    and every caller here only ever wants its tail. Seeking from the end and
    growing the window keeps that cheap. The first partial line of the window
    is dropped rather than counted as malformed - it is an artefact of where
    the seek landed, not of the file.
    """
    try:
        size = path.stat().st_size
    except FileNotFoundError:
        return failed("{} does not exist".format(path))
    except PermissionError:
        # Fall back to the full read, which knows how to escalate.
        return read_jsonl(path)
    except OSError as error:
        return failed("{} unreadable: {}".format(path, error))

    if size == 0:
        return Read(
            value={"records": [], "malformed": 0},
            source=Source.DIRECT,
            age_secs=_age_of(path),
        )

    window = min(size, max(65536, lines * 1024))
    try:
        with path.open("rb") as handle:
            while True:
                handle.seek(size - window)
                blob = handle.read()
                if window < size:
                    blob = blob.split(b"\n", 1)[-1]
                raw = blob.split(b"\n")
                if len(raw) > lines or window >= size:
                    break
                window = min(size, window * 2)
    except PermissionError:
        return read_jsonl(path)
    except OSError as error:
        return failed("{} unreadable: {}".format(path, error))

    records = []
    malformed = 0
    for line in raw[-lines:]:
        text = line.strip()
        if not text:
            continue
        try:
            records.append(json.loads(text.decode("utf-8", errors="replace")))
        except json.JSONDecodeError:
            malformed += 1
    return Read(
        value={"records": records, "malformed": malformed},
        source=Source.DIRECT,
        age_secs=_age_of(path),
    )


def ctl_status() -> Read:
    """The daemon's own answer, which is the only reading that is current.

    Falls back to nothing: if the socket does not answer, the caller should
    know that rather than silently receive a file from some earlier minute.
    """
    out = run_command([CTL, "status"])
    if not out:
        return failed("daemon did not answer: {}".format(out.error))
    try:
        parsed = json.loads(out.value)
    except json.JSONDecodeError as error:
        return failed("{} status was not JSON: {}".format(CTL, error))
    return Read(value=parsed, source=Source.CTL, age_secs=0.0)
