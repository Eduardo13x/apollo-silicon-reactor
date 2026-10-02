# Apollo recovery — architecture decisions (C00+)

Decisions frozen for the robust-architecture campaign. Amend only for demonstrated safety/correctness gaps.

| ID | Decision | Rationale | Deferred |
|----|----------|-----------|----------|
| ADR-C00-1 | Recovery docs live under `docs/apollo/recovery/` in **apollo-silicon-reactor**, not POS | Implementation and authority map must sit with production code | POS plan remains research source; do not implement in POS |
| ADR-C00-2 | C00 is inventory + docs + baseline evidence only — **no production Rust edits** in the C00 commit | Scenario-first: freeze map before remodeling writers | Muscle/Continuity WIP already in working tree stays uncommitted until its own task/commit |
| ADR-C00-3 | `CognitiveCore` remains the unique **intended** producer of adaptive intent (boost/freeze/throttle/thread QoS) | Project safety/contract; teachers nominate, Core admits | Side writers catalogued; C01+ converge or quarantine |
| ADR-C00-4 | Chromium e-core, memory budget jetsam, effect-ledger reconcile, lifecycle unfreeze are **non-Core writers** that must be named in recovery maps | Honest inventory beats pretend single choke | Redesign ownership in later commits |
| ADR-C00-5 | Build/test only via `scripts/hardware-build-profile.sh` / adaptive-multicore target | Bare release builds sequential and break profile_matches | — |
| ADR-C00-6 | No deploy / launchctl without explicit user go-ahead | Supervision mode | — |
| ADR-C00-7 | RSI, Gold Distill daemon worker, MutationAuthority redesign out of campaign scope unless reopened | Keep recovery focused | Separate tracks |
| ADR-C00-8 | Dashboard fixture `tests/apollo/fixtures/dashboard-original.txt` is the UI baseline for later ACT/THINK commits | Prevent silent layout drift | UI changes only in their plan commits |
| ADR-C00-9 | Keep journal / metrics on existing JSON + JSONL writers under `/var/lib/apollo`; **do not** introduce SQLite WAL in this campaign unless a later commit proves durability loss | Repo already has single-writer metrics/journal/learned_state patterns | SQLite branch deferred |

## Non-goals for C00

- Closing production actuation starvation.  
- Declaring sprint “closed” on NotebookLM or small N.  
- Merging all dirty tree changes into the C00 docs commit.
