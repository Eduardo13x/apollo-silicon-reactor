# Systemic Core Installation Readiness

Fix the two review findings without changing the single arbiter or safety gates.

1. Preserve GPU activity in systemic context but carry OS thermal pressure as a
   separate optional typed observation. GPU activity must not trigger the
   thermal demotion. Missing thermal is not nominal temperature.
2. Keep multi-step ranking separate from measurement. Capture a single-action
   prediction at the actuator's exact measurement horizon, with matching learned
   transition support, no imagined followup, and the same utility function as
   the observed outcome. Legacy/mixed horizon state remains planning history,
   not an exact-horizon measurement forecast.
3. Persist the observation horizon with action transition vectors; when fresh
   local evidence changes that horizon, restart only the vector's evidence
   cohort. Preserve scalar/history counters and all unrelated learning.
4. Attach vector error only for a matching stamped measurement forecast. Old
   unstamped provenance remains readable but cannot silently become matched.

Tests: cold busy GPU, missing thermal, real hot thermal, survival/restoration;
single action at 3/5/30 cycles, mismatched/legacy horizon, imagined followup,
same measurement utility, vector cohort changes, restore and old payloads.
Run focused red/green, one independent review and one final official portable
build/test gate without deploying or restarting production. Keep all existing
dirty-tree changes. No new actuators, privileges or claimed real speedup.
