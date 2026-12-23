# Systemic Core Installation Readiness

## Scope

Keep the shared current tree and existing learning. Fix GPU/thermal conflation
and mismatched prediction horizons without changing actuators or safety gates.

GPU demand remains systemic context; optional OS thermal pressure alone supplies
the thermal demotion signal. Missing thermal data does not imply measured heat.

Measurement forecasts now describe one action at its exact typed horizon, using
the same utility function as outcomes. Multi-step scores remain planning advice.
Legacy horizonless data stays readable but cannot become measured provenance.
Changing an observed horizon restarts only its vector cohort, not scalar history.

## Review And Regressions

Independent read-only review found two additional holes: scalar/GPU fallback
could still be relabeled as a horizon-specific forecast, and the Decision Ledger
join discarded a captured vector forecast. Both were reproduced by failing tests
and corrected. Exact forecast provenance now survives the matching ledger join;
recovery and mismatched windows cannot reuse it.

Focused tests cover cold busy GPU, missing/invalid/hot thermal, single-action
3/5/30-cycle forecasts, legacy/mismatched horizons, unrelated imagined followups,
vector-cohort migration, typed-horizon precedence and ledger attribution.

## Verification Receipt

- Date: 2026-11-07.
- Command: `./scripts/pipeline.sh --skip-deploy`; exit 0; 1,077 seconds.
- Release build: passed, 14m 54s.
- Clippy: clean.
- Workspace tests: 5,559 passed, including isolated serial daemon E2E.
- Format and whitespace checks: passed.
- Manifest schema 4: verified, portable Apple Silicon baseline with
  `adaptive-multicore`; daemon, ctl, agent, web bridge, model and plist verified.
- Both release CLI `--help` smoke checks: exit 0.
- Source fingerprint remained unchanged across the build and tests:
  `c32647f64510036ad38fe2b996e4397fad4fd7e94353ba7363d3e7eaa779d2a5`.
- Candidate daemon SHA-256:
  `1f3fc5da46e49ad57447a14c87a0668671349c72c4306deaf8151967acbbaced`.
- Installed daemon SHA-256 remained:
  `bae67fa4523b1e5c5626ec5e830baf79d9cadfeb36c10a658ec4c27013924db7`.

No deployment, production restart, reset of learning, commit or push was performed.
Tests establish these contracts, not real-world speedup or causal benefit. Live
post-install validation remains necessary. M1 execution was not tested physically.

## Install

From the repository root run `./scripts/apollo-deploy-gate.sh`. It revalidates the
candidate, installs through the scoped deployer and checks the restarted daemon.
Authenticate in Terminal when sudo requests it; do not run Cargo as root.
