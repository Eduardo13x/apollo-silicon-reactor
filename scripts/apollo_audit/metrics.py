"""`runtime_metrics.json`, preferring the reading that is actually current."""

from __future__ import annotations

from typing import Optional

from .read import STATE_DIR, Read, Source, ctl_status, failed, read_json

MAX_TRUSTWORTHY_AGE_SECS = 120.0


def runtime_metrics(prefer_ctl: bool = True, max_age_secs: Optional[float] = None) -> Read:
    """The daemon's metrics, from the socket when it answers.

    The socket is preferred because the file is written on a cadence the
    continuity budget can stretch: a 28-minute-old `runtime_metrics.json` once
    produced a confident, wrong claim about what production was running. When
    the file is the only source its age comes back with it, and `max_age_secs`
    turns "too old to mean anything" into a failed read rather than a number
    the caller will quote.
    """
    if prefer_ctl:
        status = ctl_status()
        if status:
            metrics = status.value.get("metrics")
            if isinstance(metrics, dict):
                return Read(value=metrics, source=Source.CTL, age_secs=0.0)
            return failed("daemon answered without a metrics object")

    from_disk = read_json(STATE_DIR / "runtime_metrics.json")
    if not from_disk:
        return from_disk
    if max_age_secs is not None and (from_disk.age_secs or 0.0) > max_age_secs:
        return failed(
            "runtime_metrics.json is {:.0f}s old, past the {:.0f}s the caller "
            "said it could trust".format(from_disk.age_secs or 0.0, max_age_secs)
        )
    return from_disk
