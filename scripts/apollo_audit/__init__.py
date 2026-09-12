"""Shared, honest access to Apollo's production artifacts.

Seven scripts used to parse these three files with seven private readers, each
converting failure into an empty value. This package is the single way in, and
its contract is one line: a read that failed returns `value=None` and says why.

    from apollo_audit import runtime_metrics

    metrics = runtime_metrics()
    if not metrics:
        print("cannot measure: {}".format(metrics.error))
        raise SystemExit(EXIT_UNMEASURABLE)

Standard library only. These run as root during incidents; there is no
virtualenv to activate first.
"""

from .journal import journal_entries
from .learned_state import learned_state
from .metrics import MAX_TRUSTWORTHY_AGE_SECS, runtime_metrics
from .read import (
    CTL,
    STATE_DIR,
    Read,
    Source,
    ctl_status,
    failed,
    read_json,
    read_jsonl,
    read_jsonl_tail,
    read_text,
    run_command,
)

#: Distinct from any "a regression was found" code. A tool that could not read
#: production must not exit 0, and must not share an exit code with a tool that
#: read production and found it healthy.
EXIT_UNMEASURABLE = 3

__all__ = [
    "CTL",
    "EXIT_UNMEASURABLE",
    "MAX_TRUSTWORTHY_AGE_SECS",
    "Read",
    "STATE_DIR",
    "Source",
    "ctl_status",
    "failed",
    "journal_entries",
    "learned_state",
    "read_json",
    "read_jsonl",
    "read_jsonl_tail",
    "read_text",
    "run_command",
    "runtime_metrics",
]
