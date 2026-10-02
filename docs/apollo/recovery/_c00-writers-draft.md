# C00 — Inventario de rutas de escritura (actuación OS)

**Alcance:** repositorio `apollo-silicon-reactor`, lectura estática (sin `cargo`, sin edits en Rust de producción).  
**Fecha:** 2026-10-01.  
**Propósito:** mapa de quién muta el kernel/procesos, con qué `RootAction` (o equivalente), modo live/shadow/legacy, cadena de autorización y si puede eludir a `CognitiveCore` como productor único de intent adaptivo.

---

## Resumen ejecutivo

| Mecanismo | Escritor principal | ¿Pasa por `execute_actions`? | ¿Bypass CognitiveCore? |
|-----------|-------------------|------------------------------|-------------------------|
| Nice / boost PID | `execute_actions::execute_actions` (Boost) | Sí | Parcial (learned-policy, prewarm, leases) |
| Mach task/thread QoS | `execute_actions`, `mach_qos`, `mediator`, `daemon_cycle_tail` | Parcial | Sí (Interaction lease, Chromium e-core, reconcile) |
| Jetsam / memorystatus | `execute_actions`, `jetsam_control`, `mediator`, side paths | Parcial | Sí (budget, chromium, hints, warn cleanup) |
| SIGSTOP / SIGCONT / freeze | `execute_actions`, `mediator`, `daemon_helpers`, `chromium` tick | Parcial | Sí (Chromium, startup/shutdown, markov prewarm) |
| sysctl | `execute_actions` (SetSysctl), `sysctl_governor` | Sí (governor emite acciones) | Sí (governor no es CognitiveCore) |
| Spotlight / mdutil | `execute_actions` (async queue) | Sí | Emisión legacy retirada; arm aún existe |
| Chromium e-core | `daemon_chromium_tick` → `MachPolicyEffector` | No | Sí |
| InteractionQoS leases | `daemon_cycle_tail::{acquire,release}_acceleration_lease` | No | Sí (adquisición exige `core_qos_proposed`; hoy `false` en main) |
| Cache prewarm | `cache_warmer::CacheWarmer::warm_pid`, markov coalition | No | Prewarm kernel sí exige Core Proposed; cache-only también |

**Único chokepoint de `RootAction` → kernel (ruta feliz):**  
`daemon_dispatch_tick` → `ActuationBroker::execute` → `execute_actions::execute_actions` (+ `ContinuityGuardian` vía broker, dedup, utility gate, reflex admission en boost, circuit breaker).

**Escritores directos al OS (sin `RootAction`):** Chromium tick, memory budget, effect-ledger reconcile, startup orphan-nice cleanup, markov prewarm (SIGCONT/jetsam/cache), InteractionQoS leases, warn-limit expiry.

---

## 1. Nice / prioridad de proceso (`setpriority`)

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `crates/apollo-engine/src/engine/execute_actions.rs` — `execute_actions`, rama `BoostProcess` | `RootAction::BoostProcess` → `set_nice(pid, -10)` + Mach Foreground/latency/IO | **live** (dry-run no-op) | `safety::acceleration_permitted`, identidad PID, caps; PolicyScorer/shadow upstream | No (si solo viene de `decide_actions` materialize) |
| Misma función, rama `ThrottleProcess` | `RootAction::ThrottleProcess` | **live** | `safety::classify_protection_canonical`, coalición, caps | Emisores legacy añaden acciones |
| `daemon_cycle_tail.rs` — `acquire_acceleration_lease` / `apply_nice_fallback` | N/A (`setpriority` directo) | **live** | Reflex lanes (`lane_admission.nice`), Continuity, effect-ledger ownership | **Sí** (lease path; adquisición bloqueada si `!core_qos_proposed`) |
| `effect_ledger.rs` — `reconcile_global` | N/A (undo TTL) | **live** | Ledger ownership + identidad PID | **Sí** (reversión automática) |
| `main.rs` startup (~L1842) | N/A orphan cleanup | **live** | Heurística `is_orphan_boost_signature` | **Sí** (defensivo, no Core) |
| `local_policy_learning.rs` — `apply_learned_policy_actions` | Emite `BoostProcess` | **live** | Learned policy + `is_boost_forbidden` | **Sí** (legacy merge post-`decide_actions`) |

---

## 2. Mach QoS / task policy / thread QoS

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `execute_actions.rs` — `BoostProcess` | Mach `set_tier(Foreground)`, latency/throughput, IO interactive | **live** | caps.can_taskpolicy, phantom-enroll guards | Vía acciones emitidas |
| `execute_actions.rs` — `ThrottleProcess` | `set_tier_audited(Background)`, latency/IO plan | **live** | safety, ML guard, CPU pegged | Vía acciones |
| `execute_actions.rs` — `SetThreadQoS` | `ThreadPolicyEffector` → `mach_qos::apply_thread_qos_audited` | **live** | coalición (si demote), identidad | Vía acciones |
| `execute_actions.rs` — `UnfreezeProcess` | Post-SIGCONT pulse `set_tier(Foreground)` | **live** | fast-unfreeze receipt | Restaurativo |
| `mach_qos.rs` | `set_tier`, `set_latency_and_throughput`, `set_thread_affinity_tag`, TASK_CATEGORY | **live** (llamado desde effectors) | SIP/platform checks internos | Cuando llamado fuera de Core |
| `mediator.rs` — `MachPolicyEffector`, `ThreadPolicyEffector`, `JetsamEffector` | Effects tipados | **live** | PreCondition + effector | Chromium / freeze saga |
| `daemon_chromium_tick.rs` — `DemoteToEcores` | `Effect::SetMachPolicy(Background)` | **live** | Continuity, contextual bias, audio-call suppress | **Sí** |
| `daemon_cycle_tail.rs` — leases | `acquire_task_policy_lease`, `set_latency_and_throughput_with_lease`, IO shaper | **live** / **shadow** adquisición | `core_qos_proposed`, reflex lanes, exploration scheduler | **Sí** (diseñado fuera de materialize; hoy main pasa `core_qos_proposed: false` → solo release/refresh) |
| `effect_ledger.rs` — reconcile | Restaura tiers por TTL | **live** | Ledger | **Sí** |

---

## 3. Jetsam / memorystatus / límites

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `execute_actions.rs` — `SetMemorystatus` | `memory_relief::select_self_contained_relief` → vm pressure send / purgeable / etc. | **live** | coalición, protected names, caps | Emisores múltiples |
| `execute_actions.rs` — `FreezeProcess` (pre-SIGSTOP) | `mediator::SetJetsamTier(Background)` vía freeze saga | **live** | saga + safety freeze | Vía freeze intent |
| `jetsam_control.rs` | `set_priority`, `set_memlimit`, `get_priority` | **live** | root / probe | Llamado desde mediator, ledger, side modules |
| `decide_actions.rs` — post-`CognitiveCore::materialize` | `RootAction::set_memorystatus` desde `tick.jetsam_hints` (B.6 cooperation) | **live** | Core tick + freeze_gate | **Parcial** (hints salen del tick Core, no de materialize puro) |
| `daemon_paging_hints.rs` | Emite `SetMemorystatus` (-1 paging hint) | **live** | dedup recently_applied | **Sí** |
| `daemon_agent_actions.rs` | `SetMemorystatus` (deep scan / agent) | **live** | agent pipeline | **Sí** |
| `main.rs` — zombie / phase-2 (~L7613) | `set_memorystatus`, `ThrottleProcess` | **live** | survival/zombie heuristics | **Sí** |
| `daemon_memory_budget.rs` — `run_memory_budget_with_decisions` | `jetsam_control::set_memlimit` directo | **live** | pressure zone, significant-change dedup, effect ledger | **Sí** |
| `daemon_chromium_tick.rs` — `DemoteJetsam` | `apply_reversible_background_jetsam` | **live** | Continuity, contextual bias, TTL ledger | **Sí** |
| `daemon_markov_tick.rs` — prewarm coalition | `jetsam_control::set_priority(FOREGROUND)` (boost restore path) | **live** | Continuity, Core-admitted prewarm | **Sí** (executor Markov, no RootAction) |
| `daemon_warn_limits.rs` — `expire_warn_limits` | `set_warn_limit(pid, 0)` cleanup | **live** (solo limpieza legacy) | countdown map | **Sí** (no nuevas escrituras adaptivas) |
| `daemon_helpers.rs` — unfreeze verified | Restaura jetsam si `original_jetsam_priority` | **live** | identidad congelado | Restaurativo |

---

## 4. Freeze / SIGSTOP / SIGCONT

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `execute_actions.rs` — `FreezeProcess` | `mediator::SigStop` + jetsam saga | **live** | `safety::freeze_is_permitted`, ML, assertions, pressure bypass | Vía acciones |
| `execute_actions.rs` — `UnfreezeProcess` | SIGCONT vía fast-unfreeze batch + QoS pulse | **live** | Continuity (broker Restore) | Restaurativo |
| `execute_actions.rs` — `QuarantineDaemon` | `killall_by_name` SIGSTOP/SIGCONT | **live** | freeze_is_permitted si active | Raro |
| `mediator.rs` — `SignalEffector` | `libc::kill(SIGSTOP/SIGCONT)` | **live** | PreCondition | Invocado desde execute + chromium |
| `daemon_helpers.rs` | `unfreeze_pids_outcome*`, startup/shutdown en `main.rs` | **live** | verified identity / optional authority callback | **Sí** (defensivo lifecycle) |
| `daemon_wake_unfreeze.rs`, `daemon_freeze_executor.rs`, `daemon_process_collector` (pre-sleep) | Emite/ejecuta unfreeze | **live** | stagger/bulkhead | **Sí** (restaurativo) |
| `daemon_chromium_tick.rs` — `FreezeRenderer` | `ChromiumManager::freeze_renderer` → SIGSTOP | **legacy/disabled** (`CHROMIUM_FREEZE_DISABLED`) | Continuity, safety | **Sí** (código presente, SIGSTOP chromium off) |
| `daemon_chromium_tick.rs` — `ThawRenderer` | SIGCONT directo | **live** | Continuity Restore | **Sí** |
| `daemon_markov_tick.rs` — `acquire_coalition_prewarm` | `unfreeze_pids_verified_outcome` | **live** | Core-admitted prewarm + Continuity | **Sí** |
| `process_enrichment.rs` | Puede emitir `FreezeProcess` / upgrade throttle | **live** | enrichment heuristics | **Sí** |
| `daemon_stale_apps.rs`, `daemon_cluster_actions.rs`, `daemon_action_pipeline.rs` | Emiten freeze/throttle | **live** | cluster/stale rules | **Sí** |
| `local_policy_learning.rs` | `ThrottleProcess`/`FreezeProcess` (tests + noise path) | **live** | learned policy + safety | **Sí** |

---

## 5. sysctl

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `sysctl_governor.rs` — `tick` / `revert_to_defaults` | Emite `RootAction::SetSysctl` (clamped) | **live** | governor rules, screen-capture inhibit, network monitor | **Sí** (productor paralelo; main es dueño TCP sysctl) |
| `execute_actions.rs` — `SetSysctl` | `sysctl_numeric_transaction_with_timeout` | **live** | allowlist + range clamp + caps.can_sysctl | Ejecutor único |
| `main.rs` | Revert RPC `revert_sysctls_requested`, shutdown revert | **live** | operator RPC | Restaurativo |
| `sysctl_direct.rs`, `collector.rs` | Solo lectura | n/a | — | — |

---

## 6. Spotlight / mdutil

| Ubicación | RootAction / API | Modo | Autoriza | Bypass Core |
|-----------|------------------|------|----------|-------------|
| `execute_actions.rs` — `ToggleSpotlight` | Async `submit_spotlight` → mdutil | **live** (si emitido) | caps.can_mdutil, actuation broker | Emisión retirada 2026-04-30 en main/cluster |
| `main.rs` comentarios | — | **legacy off** | — | — |
| `daemon_feature_gates.rs` | No auto-mdutil | **legacy off** | — | — |

---

## 7. Chromium e-core demotion

| Ubicación | Equivalente | Modo | Autoriza | Bypass Core |
|-----------|-------------|------|----------|-------------|
| `chromium_manager.rs` — `update()` | Emite `ChromiumAction::DemoteToEcores` | planificación | visibility, pressure, fluidity | N/A (no syscall) |
| `daemon_chromium_tick.rs` | Aplica `MachPolicyEffector` Background | **live** | Continuity SoftReversible, contextual bias, call suppress | **Sí** |
| `chromium_manager.rs` — `DemoteJetsam`, `PurgePurgeable` | jetsam / purge | **live** | contextual + Continuity | **Sí** |

---

## 8. InteractionQoS leases (aceleración foreground)

| Ubicación | Efectos | Modo | Autoriza | Bypass Core |
|-----------|---------|------|----------|-------------|
| `daemon_cycle_tail.rs` — `update_acceleration_lease` | Task QoS lease, nice fallback, IO promote | **live** (release/refresh siempre; acquire condicionado) | `core_qos_proposed`, Continuity, thermal/fluidity/build resources, exploration scheduler, reflex model signals | **Sí** por diseño |
| `main.rs` (~L9972) | Llama con `core_qos_proposed: false` | **live** limitado | Comentario: InteractionQoS es teacher-only hasta UnifiedIntent | Adquisición nueva **bloqueada**; release/reconcile sigue |

Familias de telemetría: `interaction_qos:foreground@*`, `interaction_qos:task_qos`, `interaction_qos:nice`, `io_shaping:interactive_release`.

---

## 9. Cache prewarm (Markov / temporal)

| Ubicación | API | Modo | Autoriza | Bypass Core |
|-----------|-----|------|----------|-------------|
| `cache_warmer.rs` — `warm_pid` | `fcntl(F_RDADVISE)` / read fallback | **live** | dedup 30s, max 64MB | Llamado desde Markov |
| `daemon_markov_tick.rs` — `apply_pending_prewarm` | cache-only o coalition (unfreeze+jetsam boost) | **live** | Requiere `CognitiveCore` **Proposed** prewarm (`admitted` intent) | Executor, no productor; teachers no actúan solos |
| `cognitive_model.rs` | Teachers → `Decision::Proposed` prewarm bajo confianza | **shadow/teacher** | Gold/confidence gates | Core decide, no ejecuta |

---

## 10. Emisores de `RootAction` (upstream de dispatch)

| Módulo | Variantes típicas | Bypass Core |
|--------|-------------------|-------------|
| `decide_actions.rs` | Boost, Freeze, Throttle, SetThreadQoS + jetsam hints | **No** (materialize Core + hints tick) |
| `local_policy_learning.rs` | Boost, Throttle | **Sí** |
| `process_enrichment.rs` | Freeze, Throttle, Boost upgrades | **Sí** |
| `daemon_paging_hints.rs` | SetMemorystatus | **Sí** |
| `daemon_agent_actions.rs` | SetMemorystatus | **Sí** |
| `daemon_stale_apps.rs`, `daemon_cluster_actions.rs` | Freeze, Throttle | **Sí** |
| `sysctl_governor.rs` | SetSysctl | **Sí** |
| `main.rs` (zombie, deep-scan inline) | SetMemorystatus, Throttle, Freeze filters | **Sí** |
| `daemon_resource_interrupt_tick.rs` | Freeze (interrupt path) | **Sí** |
| `daemon_skill_tick.rs` | Filtra/nombra; no syscall directo | — |

Consolidación: `daemon_dispatch_tick` dedup per-PID, utility gate (world model), reflex broker (boost), predictive thaw gate, luego `ActuationBroker`.

---

## 11. Modos live / shadow / legacy

| Modo | Mecanismo |
|------|-----------|
| **live** | `ActuationBroker` con `dry_run=false` → syscalls reales |
| **dry-run** | CLI/daemon flag: `execute_actions` simula contadores, no muta |
| **shadow (reflex)** | `ReflexRolloutPhase::Shadow`: conserva acción legacy, admission observada |
| **shadow (value scheduler)** | Recomendaciones no ocupan capacidad ejecutable |
| **shadow (microexperiment / janelia)** | Pairs no abren/ejecutan actuación |
| **legacy off** | Spotlight auto-toggle; Chromium renderer SIGSTOP (disabled flag); nuevos warn limits |

---

## 12. Autorización transversal (quién puede vetar)

1. **`safety.rs`** — protegidos, freeze/boost/throttle forbids, Chromium family.  
2. **`ContinuityGuardian`** — direct effects (Chromium, prewarm members) y broker guarded paths.  
3. **`PolicyScorer` + gate tower + `shadow_evaluator`** — upstream de acciones en decide pipeline.  
4. **Utility gate / world model** — `daemon_dispatch_tick` vetoes.  
5. **Reflex broker** — admission de Boost (temporal).  
6. **Coalition guard** — SetMemorystatus, throttle demote, thread QoS demote.  
7. **Circuit breaker** — solo Unfreeze si abierto.  
8. **CapabilityReport** — can_taskpolicy, can_sysctl, can_memorystatus, can_mdutil.  
9. **Exploration scheduler** — InteractionQoS TTL bands / withhold control.

---

## 13. Persistencia bajo `/var/lib/apollo`

### 13.1 Archivos (root install; `/tmp/apollo-*` en no-root)

Definidos principalmente en `crates/apollo-engine/src/engine/daemon_helpers.rs` y módulos satélite:

| Archivo / ruta | Contenido |
|----------------|-----------|
| `runtime_metrics.json` | Snapshot métricas daemon |
| `runtime_metrics_history.jsonl` | Historial por ciclo |
| `journal.jsonl` | Auditoría actuaciones (`execute_actions` append) |
| `policy_audit.jsonl` | Auditoría policy |
| `deep_scan_audit.jsonl` | Deep scan |
| `learned_state.json` | Persistencia unificada (hazard, NARS, outcome, frozen, causal, …) |
| `governor_state.json` | Profile governor |
| `profile_timeline.jsonl` | Cambios de perfil |
| `frozen_state.json` | PIDs congelados + metadata |
| `wake_state.json` | Wake/sleep |
| `learned_policy.json`, `pending_trial.json` | Policy store (`policy_store.rs`) |
| `learn/feedback.jsonl`, `learn/usage_events.jsonl` | Feedback / usage |
| `optimization_skills.json` | Skills |
| `rl_threshold.json`, `predictive_agent.json` | RL / agente |
| `markov_transitions.json` | Markov focus |
| `signal_intelligence.json`, `holt_winters.json` | Señales / HW |
| `temporal_histograms.json` | Predictor temporal |
| `rsi_state.json`, `jepa_state.json`, `survival_evolution.json` | RSI / JEPA / survival |
| `reflex_state.json`, `adaptive_stutter_envelope.json` | Reflex / stutter |
| `canary_intent.json` | Micro-canary operator |
| `hrpo_groups.json` | HRPO |
| `overflow_history.json` | Overflow guard |
| `recently_applied.jsonl` | Dedup actuaciones |
| `sysctl_defaults.json` | Defaults sysctl governor (`sysctl_governor.rs`) |
| `telemetry/` | Medallion / export |
| `installation_id` | ID instalación |
| `user_profile.json` | Perfil usuario (`main.rs` SharedState) |
| `planner_hints.json`, `calibration.jsonl` | Planner / calibración |
| `self_diagnosis.jsonl` | Self diagnosis |
| `novel_patterns.jsonl` | Patrones |
| `session.running` | Sentinel sesión |
| `experiments.enable` | Opt-in microexperiments (presencia = enable) |
| `usage_model.json` | Usage model |
| `llm_state.json`, `llm_api_key` | Policy store (legacy LLM) |
| `typesafe.key` | Cliente gold distil (no commitear) |

Kill switch / control (no persistencia de aprendizaje): `/var/run/apollo.disable`.

### 13.2 Código que escribe (productores principales)

| Writer | Archivos |
|--------|----------|
| `daemon_helpers::{write_metrics, write_json, write_frozen_state, write_governor_state, write_wake_state, append_jsonl}` | metrics, frozen, governor, wake, jsonl genéricos |
| `metrics_reporter.rs` | `runtime_metrics.json` cada ciclo |
| `daemon_cycle_tail.rs` — `run_periodic_stage` | skills persist, history jsonl, learned_state vía inputs |
| `main.rs` — tail persist | `LearnedState::persist_improved`, frozen, governor, RSI atomic, usage_model, policy json |
| `execute_actions.rs` | `journal.jsonl` (batched append) |
| `learned_state.rs` | `learned_state.json` |
| `sysctl_governor.rs` | `sysctl_defaults.json` |
| `policy_store.rs`, `usage_model.rs`, `focus_markov.rs`, `temporal_predictor.rs`, `overflow_guard.rs`, `self_diagnosis.rs`, `recently_applied.rs` | Sus paths respectivos |
| `survival_evolution.rs` / writer async | `survival_evolution.json` |
| `socket_handler.rs` | Puede escribir policy/learned vía RPC paths |
| `adaptive_stutter.rs`, `local_policy_learning.rs`, `daemon_skill_tick.rs` | Stutter / policy / skills |

---

## 14. Matriz CognitiveCore — productor único

**Contrato (`cognitive_model.rs`, tests `cognitive_core_unique_producer.rs`):**  
Solo `CognitiveCore::decide` + `materialize` (y unified plan) deben producir intent adaptivo ejecutable (boost/freeze/throttle/thread QoS).

**Bypass documentados (pueden emitir o ejecutar sin materialize Core):**

| Bypass | Severidad |
|--------|-----------|
| `local_policy_learning::apply_learned_policy_actions` | Alto — merge post-decide |
| `process_enrichment`, paging hints, agent actions, cluster/stale | Alto |
| `sysctl_governor.tick` | Medio — sysctl no es intent Core |
| `daemon_memory_budget` | Medio — memlimit directo |
| `daemon_chromium_tick` (e-core, jetsam, purge; SIGSTOP si re-enabled) | Alto |
| `daemon_cycle_tail` InteractionQoS (si `core_qos_proposed=true`) | Alto — diseñado con gate Core |
| `effect_ledger::reconcile_global` | Medio — undo TTL |
| Lifecycle unfreeze / startup nice cleanup | Bajo — restaurativo |
| `apply_pending_prewarm` | Bajo si no admitted — **bloqueado** sin Proposed |

**Nota operativa (2026-10):** `main.rs` fija `core_qos_proposed: false` en `update_acceleration_lease`, por lo que **no se adquieren leases InteractionQoS nuevos**; solo release/refresh/reconcile.

---

## 15. Referencias rápidas de archivos clave

- Tipos actuación: `crates/apollo-engine/src/engine/action_types.rs` (`RootAction`)  
- Ejecutor: `crates/apollo-engine/src/engine/execute_actions.rs`  
- Dispatch: `src/bin/apollo-optimizerd/daemon_dispatch_tick.rs`  
- Decisión Core: `crates/apollo-engine/src/engine/decide_actions.rs`  
- Chromium: `src/bin/apollo-optimizerd/daemon_chromium_tick.rs`, `chromium_manager.rs`  
- Leases QoS: `src/bin/apollo-optimizerd/daemon_cycle_tail.rs`  
- Prewarm: `src/bin/apollo-optimizerd/daemon_markov_tick.rs`, `cache_warmer.rs`  
- Jetsam FFI: `crates/apollo-engine/src/engine/jetsam_control.rs`  
- Mediator effectors: `crates/apollo-engine/src/engine/mediator.rs`  
- Paths: `crates/apollo-engine/src/engine/daemon_helpers.rs`

---

*Draft C00 — generado por inventario read-only; verificar en prod con journal + `runtime_metrics.json` antes de tratar como cerrado.*
