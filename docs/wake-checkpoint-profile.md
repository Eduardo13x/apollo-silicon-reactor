# Profiling Apollo's first cycle after wake

## Installed baseline on the M4

The 17 complete native wake records on Dec 11-13, 2026 separate into:

| Checkpoint diagnostic before cycle completion | Wakes | Median | Range |
| --- | ---: | ---: | ---: |
| Present | 6 | 560 ms | 382-580 ms |
| Absent | 11 | 75 ms | 28-124 ms |

This is observational, not randomized. The diagnostic is emitted from the
same block that flushes learning state, serializes the checkpoint, rotates its
previous generation, syncs the file and directory and inspects native undo.
The installed daemon does not publish exact individual timings for this block.

## Instrumented trial, disabled by default

Use only an immutably staged, verified build with identical protection and
actuator code for both arms. A root-managed service may set
`APOLLO_WAKE_CHECKPOINT_AB_SEED` to an unsigned integer before startup for an
explicit trial. Do not set it for normal production. Within a daemon run this
preassigns at most eight pairs with one arm of each kind. A sample exists only
when a native wake has a naturally due checkpoint; changing power settings,
forcing a write or turning off protections to fill pairs invalidates the run.

- Control: current compact encoding for provenance and a second pretty
  encoding for the on-disk checkpoint.
- Treatment: one pretty encoding, used both for validation and for the same
  transactional write. Retains the lock, ordering checks, old checkpoint,
  fsync and native undo path.

Collect `wake durable checkpoint profile` and `first active control cycle
completed after wake` with the same cycle number and daemon run. Keep full
wakes and dark wakes separate using the power log. Report the durable write
success, flush, collect/commit, WAL verification and tail, plus the entire
first-cycle interval separately. An incomplete pair or failed write is not a
win. After both arms have eligible physical data under comparable conditions,
require a consistent improvement in checkpoint and first-cycle times, no
durability or protection regressions, and no degradation in independent
visible response. The internal cycle interval does not establish the last
criterion; use a visible AppKit probe with a local operator.

The isolated filesystem test is a real transaction on the local M4, but its
input is generated and it cannot stand in for physical wake comparison.

| Debug fixture | Pairs | Control median | Treatment median | Median paired saving |
| --- | ---: | ---: | ---: | ---: |
| 922,213 bytes | 12 | 43.12 ms | 38.93 ms | 4.34 ms |
| 7,440,253 bytes | 12 | 291.94 ms | 265.42 ms | 25.82 ms |

The two encodings produced identical committed bytes, and the candidate
rejected an older undo capture. This is not yet evidence of a win during
actual wake. The trial was not deployed or activated.
