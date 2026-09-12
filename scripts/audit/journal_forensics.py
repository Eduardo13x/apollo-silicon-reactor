#!/usr/bin/env python3
"""Read-only forensics over Apollo's journal and state directory.

Merges `journal-forensics.py` and `journal-forensics2.py`, which were a
copy-fork: the same `say`, `action_key` and `action_name` helpers under two
sets of names, with genuinely different analysis bolted on each side. The
second pass answers the two questions that keep coming back - when did boosts
actually happen, and why do throttles fail - so it is kept rather than
archived.

Modifies nothing under /var/lib/apollo. Writes its transcript as the invoking
user even when run under sudo, so the result is readable afterwards without
root.

    sudo python3 scripts/audit/journal_forensics.py
"""

from __future__ import annotations

import argparse
import collections
import io
import os
import pwd
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import apollo_audit  # noqa: E402

STATE = apollo_audit.STATE_DIR
JOURNAL = STATE / "journal.jsonl"

_buffer = io.StringIO()


def say(*parts) -> None:
    print(*parts)
    print(*parts, file=_buffer)


def transcript_path() -> Path:
    """Where to write, as the user who typed sudo rather than as root."""
    real_user = os.environ.get("SUDO_USER") or pwd.getpwuid(os.getuid()).pw_name
    try:
        home = Path(pwd.getpwnam(real_user).pw_dir)
    except KeyError:
        home = Path.home()
    return home / ".apollo-audit" / "journal-forensics.txt"


def action_key(entry: dict) -> str:
    action = entry.get("action")
    if isinstance(action, dict) and action:
        return next(iter(action))
    if isinstance(action, str):
        return action
    return "?"


def action_name(entry: dict) -> str:
    action = entry.get("action")
    if isinstance(action, dict) and action:
        value = next(iter(action.values()))
        if isinstance(value, dict):
            return value.get("name") or value.get("key") or ""
    return ""


def state_inventory() -> None:
    say("\n## 0. state files")
    try:
        names = sorted(os.listdir(STATE))
    except OSError as error:
        say("   could not list {}: {}".format(STATE, error))
        return
    for name in names:
        path = STATE / name
        try:
            say("   {:>12,d} B  {}".format(path.stat().st_size, name))
        except OSError as error:
            say("   {:>12}    {}  ({})".format("?", name, error.strerror))


def journal_summary(records: list) -> None:
    say("\n## 1. journal summary")
    say("   entries read: {:,}".format(len(records)))

    say("\n## 2. action x success")
    by_action = collections.Counter(
        (action_key(e), bool(e.get("success"))) for e in records
    )
    for (key, ok), count in by_action.most_common(20):
        say("   {:<26} success={!s:<5} {:,}".format(key, ok, count))

    say("\n## 3. most frequent reasons")
    reasons = collections.Counter(str(e.get("reason", ""))[:80] for e in records)
    for reason, count in reasons.most_common(15):
        say("   {:>7,}  {}".format(count, reason))


def boost_chronology(records: list) -> None:
    """When boosts actually landed, and why throttles did not.

    `actions_pushed_boost_total` counted 1833 against `boosts_applied` of 0 on
    a fourteen-minute-old daemon, and nothing in the metrics explained the gap.
    This is the view that can: the journal says what was attempted and what the
    kernel said back.
    """
    say("\n## 4. chronology of successful boosts (UTC)")
    boosts = []
    by_hour = collections.Counter()
    for entry in records:
        if action_key(entry) == "BoostProcess" and entry.get("success"):
            stamp = str(entry.get("timestamp", ""))[:19]
            boosts.append((stamp, action_name(entry), str(entry.get("reason", ""))[:80]))
            by_hour[stamp[:13]] += 1
    say("   total: {:,}".format(len(boosts)))
    if boosts:
        boosts.sort()
        say("   first : {}  {}".format(boosts[0][0], boosts[0][1]))
        say("   last  : {}  {}".format(boosts[-1][0], boosts[-1][1]))
        say("\n   per hour (UTC):")
        for hour, count in sorted(by_hour.items()):
            say("      {}:00Z  {} {}".format(hour, "#" * min(count, 50), count))
        say("\n   15 most recent:")
        for stamp, name, reason in boosts[-15:]:
            say("      {}  {:<26} {}".format(stamp, name, reason))

    say("\n## 5. throttles — why they fail")
    ok_counts = collections.Counter()
    by_reason = collections.Counter()
    by_name = collections.Counter()
    for entry in records:
        if action_key(entry) != "ThrottleProcess":
            continue
        ok = bool(entry.get("success"))
        ok_counts[ok] += 1
        if not ok:
            by_reason[str(entry.get("reason", ""))[:80]] += 1
            by_name[action_name(entry)] += 1
    say("   success=True : {:,}".format(ok_counts.get(True, 0)))
    say("   success=False: {:,}".format(ok_counts.get(False, 0)))

    # By day, because "it has never worked" and "it has not been tried since
    # the fix" are different conclusions and the totals cannot tell them
    # apart. setpriority was corrected on 2026-09-06; whether a throttle was
    # even attempted after that is the whole question.
    by_day = collections.Counter()
    for entry in records:
        if action_key(entry) != "ThrottleProcess":
            continue
        day = str(entry.get("timestamp", ""))[:10]
        by_day[(day, bool(entry.get("success")))] += 1
    if by_day:
        days = sorted({day for day, _ in by_day})
        say("\n   attempts by day (ok/failed):")
        for day in days:
            ok = by_day.get((day, True), 0)
            bad = by_day.get((day, False), 0)
            say("      {}  {:>4} ok  {:>5} failed".format(day, ok, bad))
    if by_reason:
        say("\n   reasons when it FAILS (top 15):")
        for reason, count in by_reason.most_common(15):
            say("      {:>7,}  {}".format(count, reason))
        say("\n   targets when it FAILS (top 15):")
        for name, count in by_name.most_common(15):
            say("      {:>7,}  {}".format(count, name))


def metrics_counters() -> None:
    say("\n## 6. relevant runtime_metrics counters")
    metrics = apollo_audit.runtime_metrics()
    if not metrics:
        say("   unreadable: {}".format(metrics.error))
        return
    say("   source: {}".format(metrics.describe()))
    interesting = [
        "cycles",
        "daemon_uptime_secs",
        "boosts_applied",
        "throttles_applied",
        "freezes_applied",
        "actions_pushed_boost_total",
        "actions_pushed_throttle_total",
        "hard_protected_boost_skipped_total",
    ]
    for key in interesting:
        if key in metrics.value:
            say("   {:<38} {}".format(key, metrics.value[key]))


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--tail",
        type=int,
        default=0,
        help="only the last N journal records (0 reads the whole file)",
    )
    args = parser.parse_args(argv)

    say("=" * 68)
    say("APOLLO — journal forensics (read-only)")
    say("=" * 68)

    state_inventory()

    if args.tail:
        journal = apollo_audit.read_jsonl_tail(JOURNAL, args.tail)
    else:
        journal = apollo_audit.read_jsonl(JOURNAL)

    if not journal:
        # The whole point. The forked originals returned an empty list here and
        # then reported "0 boosts", which reads as a finding about Apollo
        # rather than about the reader's permissions.
        say("\n## journal UNREADABLE — every count below would be a lie")
        say("   {}".format(journal.error))
        metrics_counters()
        _write_transcript()
        return apollo_audit.EXIT_UNMEASURABLE

    records = journal.value["records"]
    if journal.value["malformed"]:
        say(
            "\n   note: {} record(s) would not parse and are excluded".format(
                journal.value["malformed"]
            )
        )
    journal_summary(records)
    boost_chronology(records)
    metrics_counters()
    _write_transcript()
    return 0


def _write_transcript() -> None:
    out = transcript_path()
    try:
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(_buffer.getvalue(), encoding="utf-8")
        print("\n   transcript: {}".format(out))
    except OSError as error:
        print("\n   ! transcript not written ({}): {}".format(error, out))


if __name__ == "__main__":
    sys.exit(main())
