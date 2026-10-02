# Recovery metrics semantics (C01)

Companion to `schemas/apollo/v1/` and `engine::recovery_contracts`.  
Rule: **MISSING / UNSUPPORTED / STALE / ERROR never display as `0`**. A receipt is not a benefit.

## Units and directions

| Unit | Meaning |
|------|---------|
| `count` | Discrete events / actions |
| `ratio-01` | Fraction in \[0,1\] |
| `score-0-to-100` | Bounded score (e.g. AIS) |
| `bytes` | Memory / IO size |
| `nanoseconds` | Duration / monotonic stamp |
| `watts` / `celsius` | Energy / thermal |

Directions: `higher-is-better`, `lower-is-better`, `higher-is-more-actuation`, `neutral`. VALID metrics require a non-`unspecified` unit and direction.

## Scopes

Every counter projection declares a window (`last_5m`, `last_2h`, `session`, `episode`, …), monotonic bounds, and schema version. Dashboard numbers without a window are **instrumentation gaps**, not zeros.

## Dashboard abbreviations → metrics

| UI label | Source field(s) | Unit / notes | Attempt vs applied vs horizon |
|---------|-----------------|--------------|-------------------------------|
| Exec | `actuation.mutations` / `mutations_this_cycle` | count | Applied/reverted receipts with mutation |
| Mat / mat | materialized root actions (cycle vs cumulative — confirm live schema) | count | Pre-governance projection |
| adm | `cognitive_admitted_total` | count | Session cumulative admits to dispatch |
| Cdown | `cognitive_cooldown_dropped_total` | count | Cooldown drops (not failures) |
| Roots B/T/F | `boosts_applied` / `throttles_applied` / `freezes_applied` | count | Execute confirmed (+ dry_run) |
| Types boost | `actuation.families.boost` | count | Receipt family bucket |
| Types qos | families qos + chromium_ecore + interaction_qos | count | Shared bucket |
| LastF | `actuation.last_execution_failure` | enum | Family + reason class + retryability |
| Fail retry/hard/unk | `failed_retryability.*` | count | Session; unk ≠ “1000 unknown kernel errors” alone |
| e-core= | `chromium_renderers_ecore` | gauge | Current demoted set size |
| chromium demotions total | `chromium_ecore_demotions_total` | count | Confirmed Background applies |
| WM veto | `world_model_utility_vetoes_total` | count | Utility Veto; **not** Boost under current eligibility |
| AIS | intelligence score | score-0-to-100 | Quality, not actuation |
| Pressure | memory pressure | ratio-01 | Sensor; survival bypass ≥0.65 |
| Did | last closed episode family/target | label | Medallion episode, not “last boost” |
| FG | foreground process name | identity | Presence, not actuation |

## Open instrumentation (not closed)

- Exact Mat vs mat cycle/cumulative wiring in live dashboard — verify against `dashboard.rs` before rewriting UI.
- Historical dashboards that printed blank as `0` must be treated as **ambiguous**, not re-labeled as measured zeros (ADR: no reinterpretation of ambiguous history).
