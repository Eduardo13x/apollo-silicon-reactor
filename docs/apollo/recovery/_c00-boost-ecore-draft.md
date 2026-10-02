# C00 — Trazas read-only: BoostProcess y chromium_ecore

Borrador de recuperación arquitectónica (sin cambios en Rust de producción, sin `cargo`).
Repositorio: `apollo-silicon-reactor`. Fecha de lectura: 2026-10-01.

---

## 1. BoostProcess: decide → materialize → admit → utility → execute → kernel

### 1.1 Dos productores en el daemon (coexisten)

| Camino | Entrada | Materialización | Archivos ancla |
|--------|---------|-----------------|----------------|
| **Marco legacy (frame)** | `decide_actions::run` | `CognitiveCore::decide_tick` → `CognitiveCore::materialize` | `crates/apollo-engine/src/engine/decide_actions.rs` (~791–802), `cognitive_model.rs` (~691–829) |
| **Unified Core** | `CognitiveRuntime::decide` + plan | `CognitiveCore::materialize_unified_report` (`UnifiedIntent::ProcessBoost`) | `cognitive_runtime.rs` (~505–640), `cognitive_model.rs` (~613–685), `main.rs` (~8502–8571) |

**Legacy — ranking y frame**

1. `CognitiveCore::decide_tick` llama a `rank(&perception)` y rellena `ApolloDecisionFrame.actions.boost` con `commit_targets(ranked.intent.boosts)`.
2. `CognitiveCore::materialize(frame)` emite `RootAction::BoostProcess { pid, name, reason, decision_reason, start_sec, start_usec }` solo si el head `boost` está en estado **Proposed** con targets.

**Unified — Apply → RootAction**

1. `UnifiedHeads::plan_with_authority` produce un `UnifiedPlan` con decisiones `DecisionRoute::Apply`.
2. `materialize_unified_report` mapea `UnifiedIntent::ProcessBoost` → mismo `RootAction::BoostProcess` (mismos campos de identidad).

Otros emisores de `BoostProcess` (no Core): `decide_actions` (display pipeline / compositor), `local_policy_learning`, enriquecimiento de procesos, agentes, etc. Entran vía `ActionAccumulator::push_raw` / `extend_raw` en `main.rs` (~7288+).

### 1.2 `filter_to_frame` — contrato, no cable en daemon

- Implementación: `CognitiveCore::filter_to_frame` en `cognitive_model.rs` (~934+). Solo deja pasar `BoostProcess` si coincide **exactamente** con un target Proposed en `frame.actions.boost`.
- `commit_teacher_targets` inserta nominaciones tardías de teachers en el frame antes del filtro (tests y documentación).
- **Producción:** `tests/unified_cognitive_daemon_contract.rs` exige que `main.rs` **no** llame `filter_to_frame(&decision.cognitive_frame, …)` ni `commit_teacher_targets`. El equivalente operativo en Unified es: solo decisiones `Apply` materializadas; en legacy, solo lo que `materialize` sacó del frame Proposed.
- Métrica reservada: `cognitive_filter_dropped_total` (`types.rs` ~2512) — drops por `filter_to_frame`; no hay incremento en el loop del daemon mientras no se cable el filtro.

### 1.3 Acumulación y `actions_pushed_boost`

- Tras `decide_actions`, acciones → dedup `recently_applied` → `local_policy_learning` → `ActionAccumulator::extend_raw` (`main.rs` ~7264–7297).
- Cada `BoostProcess` en `push_raw` incrementa **`LSE_COUNTERS.actions_pushed_boost_total`** y contadores locales del acumulador (`action_accumulator.rs` ~479–483).
- **Semántica:** contador de **emisiones tipadas hacia el pipeline** (fase Decide y sites mecánicos), no de syscalls exitosas. Comparable con journal forensics (`scripts/audit/journal_forensics.py` — desajuste histórico push vs `boosts_applied`).

### 1.4 “Admit” (presupuesto / governance)

En `main.rs` (~9341–9417), después de prefilter de seguridad:

1. `daemon_action_safety::filter_dispatch_candidates_with_report`
2. Cooldown boost (`process_enrichment::filter_boost_cooldown_with_report`) → `cognitive_cooldown_dropped_total`
3. `enforce_limits_with_budget_report` → par `(admitted, dropped)` con `SafetyPolicy` y `budgets.cycle_boosts`

**`cognitive_admitted_total`** (~9402–9417): suma acumulada (sesión) del **conteo de acciones adaptivas** en el lote `admitted` que son `BoostProcess | ThrottleProcess | FreezeProcess | SetThreadQoS`. Es **admisión al dispatch de este ciclo**, no ejecución kernel.

Interpretación: **intentos admitidos tras cooldown + prefilter + presupuesto**, contador **lifetime del daemon** (no ventana 5m/2h).

Admisiones adicionales en dispatch (no incrementan `cognitive_admitted_total`):

- **Reflex broker** para boosts temporales (`daemon_dispatch_tick.rs` ~1344–1376): `allows_current_actuation` o veto/bloqueo con eventos ledger.
- **Survival bypass** en utility gate (presión ≥ 0.65) para Boost/ThreadQoS.

### 1.5 `evaluate_utility_gate`

`daemon_dispatch_tick.rs` (~405–446), invocado en `run_dispatch_tick` (~1216–1240).

Para **`BoostProcess`:**

- `utility_veto_eligible` en `telemetry_medallion.rs` (~6046–6055) **excluye** Boost y ThreadQoS; solo sysctl / Spotlight / quarantine activo.
- Por tanto la rama casi siempre es **`UtilityGateDecision::Admit`** sin consultar utilidad.

**`world_model_utility_vetoes_total`:** incremento solo en **`Veto`** del gate (~1244–1247). **No aplica a Boost** con el código actual. Abstenciones del modelo siguen admitiendo la acción (~1234–1236) y registran abstention counters aparte.

### 1.6 Pipeline dispatch → execute

Orden en `run_dispatch_tick` (`daemon_dispatch_tick.rs`):

1. `daemon_action_pipeline::run_filter_pipeline` (modo operativo, coalition, freezes cognitivos, etc.)
2. Utility gate (§1.5)
3. `consolidate_actions_per_pid_with_dropped` (dedup boost por PID)
4. Predictive thaw gate (solo Unfreeze)
5. Reflex admission (Boost)
6. Counterfactual holdout (exploración; puede rechazar un boost elegible)
7. **`ActuationBroker::execute`** → **`execute_actions`** (~1541–1619)

### 1.7 Syscalls macOS (BoostProcess)

`execute_actions.rs` (~773–897), rama `RootAction::BoostProcess`:

| Paso | API / mecanismo | Condición |
|------|-----------------|-----------|
| Identidad | `ProcessIdentity::verify(pid, name, start_sec, start_usec)` | Fallo → `BlockReason::PidRecycled`, sin boost |
| Protección | `acceleration_permitted(name)`, self/apollo PID | skip / ProtectedProcess |
| QoS task | `MachQoSManager::set_tier(pid, SchedulingTier::Foreground)` | `caps.can_taskpolicy` + `qos_mgr` |
| Latencia / throughput | `set_latency_and_throughput(Interactive, High)` | mismo guard |
| IO tier | `set_io_tier(Interactive)` | mismo guard |
| Nice | `setpriority(PRIO_PROCESS, pid, -10)` vía `set_nice` | siempre intentado si no dry_run |
| Contabilidad | `action_applied \|= tier_syscall_ok \|\| latency \|\| io \|\| nice_applied` | |
| **`boosts_applied`** | `+= (action_applied \|\| dry_run) as u64` | dry_run cuenta como applied en outcomes |

`mutated` vs `success` en Mach QoS evita contar cache-hit / SIP skip como mutación real (~841–849).

Efectos reversibles registrados en `effect_ledger` (nice + tier/latency cuando hubo syscall).

Evento ledger: `decision_event_for_root_action` → `action_key` vía `actuator_action_key` → forma **`boost:{class}`** (`telemetry_medallion.rs` ~5897–6021, classify por `FreezeIntelligence::classify(name)`).

### 1.8 Métricas — intentos vs aplicados vs horizontes

| Campo | Productor | ¿Qué mide? |
|-------|-----------|------------|
| `actions_pushed_boost_total` | LSE / acumulador | Emisiones Boost al pipeline (typed push) |
| `cognitive_admitted_total` | `main.rs` post-budget | Adaptive admitidas a dispatch (acumulado sesión) |
| `cognitive_materialized_total` / `cognitive_root_materialized_total` | Unified materialization | Proyección Core → RootAction (pre-governance) |
| `world_model_utility_vetoes_total` | dispatch utility gate | Vetos de utilidad (sysctl/spotlight/quarantine; **no boost**) |
| `boosts_applied` | `ExecuteOutcomes` → `metrics_reporter` | Mutaciones kernel confirmadas (+ dry_run) |
| `boosts_applied_last_5m` / `_last_2h` | `WindowedCounter` en `metrics_reporter.rs` (~829–855) | **Horizontes** sobre delta de `boosts_applied` por minuto |
| `budgets.cycle_boosts` | safety durante execute | Consumo por ciclo vs `max_boosts_per_cycle` |

Persistencia: `runtime_metrics.json` vía `daemon_state::sync_from_lockfree` (LSE) + merge de outcomes.

### 1.9 Dashboard (`apollo-optimizerctl/dashboard.rs`)

| Etiqueta UI | Fuente | Notas |
|-------------|--------|-------|
| **Exec** | `actuation.mutations` · `actuation.mutations_this_cycle` | schema ≥2; recibos con mutación Applied/Reverted |
| **Types boost** | `actuation.families.boost` | Prefijo `action_key` `boost` en recibos **Applied/Reverted** (`actuation_metrics.rs` ~562–565) |
| **Roots B** | `metrics.boosts_applied` | Totales legacy de execute (§1.8) |
| **Did** | `last_episode_action` → familia + `last_episode_target` | Solo si `live_episode_visible()` (~1169–1184); episodio cerrado del medallion, **no** “último boost” dedicado — familia puede ser `boost` si la acción fue `boost:Editor` |
| **Cdown / adm** (CORE) | `cognitive_cooldown_dropped_total` / `cognitive_admitted_total` | (~563–566) |
| **LastF** | `actuation.last_execution_failure` | schema actuation ≥3 (~1079–1091): `{action_family} {reason} {retry\|hard\|unk}` |

**LastF en fila FG:** el fixture `tests/apollo/fixtures/dashboard-original.txt` muestra `LastF` junto a FG; el código actual de `render_think_q` solo imprime `FG     {emoji} {name}` (~949–953). **LastF vive en la banda ACT** (`render_actuation_rows`).

---

## 2. chromium_ecore / demotion E-core

### 2.1 Planificación (ChromiumManager)

- Módulo: `crates/apollo-engine/src/engine/chromium_manager.rs`.
- `ChromiumManager::update(...)` → `ChromiumAction::DemoteToEcores { pid, name }` para renderers background no congelados, dedup en `ecore_demoted`, backoff `ecore_retry_after` (~930–971, ~1258–1260).
- Comentario de diseño: demotion CPU vía política Mach **Background** (turnstile / PRIO_DARWIN_BG lineage); freeze SIGSTOP es camino aparte y puede estar deshabilitado (`CHROMIUM_FREEZE_DISABLED`).

Tick daemon: `src/bin/apollo-optimizerd/daemon_chromium_tick.rs`.

### 2.2 Actuator family y action_key

| Concepto | Valor |
|----------|--------|
| `ActuatorFamily::ChromiumEcore` | `"chromium_ecore"` (`telemetry_medallion.rs` ~156–204) |
| Event key | `"chromium_ecore:background_renderer"` (`daemon_chromium_tick.rs` ~56–57, ~413) |
| World model bias | `contextual_action_bias("chromium_ecore:background_renderer", workload)` (~363–370) |

Dashboard **Types**: familia contada en **`actuation.families.qos`** (bucket compartido con `thread_qos`, `interaction_qos`, `contention`) — `actuation_metrics.rs` ~565.

### 2.3 Ejecución → API nativa

Bucle `DemoteToEcores` (~394–515):

1. Supresión llamada: audio activo + presión &lt; 0.75 → `Blocked` “active audio call”, `confirm_ecore_demotion(pid, false)`.
2. Veto contextual: bias maduro negativo → `Vetoed`.
3. `ProcessIdentity` + `ContinuityGuardian::authorize_direct_effect(SoftReversible)`.
4. **`mediate(Effect::SetMachPolicy { policy: MachPolicyKind::Background }, …, MachPolicyEffector)`**
5. Confirmación: postcondición `receipt.after.mach_policy == Background` → `confirm_ecore_demotion(pid, true)`.

**MachPolicyEffector** (`mediator.rs` ~566–649): port-hub guard en demotions → `MachQoSManager::set_tier(pid, SchedulingTier::Background)` → **`task_policy_set`** vía `apply_task_policy` (`mach_qos.rs`).

Outcomes ledger:

- `Applied` / `NoOp` / `Failed` según `result` y `confirmed` (~486–500).
- Detalle en fallo: `format!("{error:?}")` del `BlockReason` / error de mediate — a menudo **sin** cadenas `errno`/`permission`/`esrch`.

### 2.4 Métricas Chromium

| Campo | Semántica |
|-------|-----------|
| `chromium_ecore_demotions_total` | **Aplicados confirmados** (postcondición Background), incremento +1 solo en `confirmed` (~501–506). Acumulado sesión. |
| `chromium_renderers_ecore` | **Gauge de estado**: `ecore_demoted.len()` — PIDs actualmente tratados como demoted, no intentos del ciclo (`chromium_manager.rs` ~1317–1324; publicado post-syscall ~900–908). |
| `ecore_demotions` (campo manager) | Contador **por ciclo** en el manager; se resetea en `update` (~647–648). |
| Medallion | `ActuatorFamily::ChromiumEcore`, horizonte en ventanas de utilidad (`horizon_cycles` en specs coordinados, ~2703–2711 telemetry_medallion). |

Dashboard banda **🌳 CHROMIUM** (~1355–1357):

```text
renderers={total} freeze={frozen} e-core={chromium_renderers_ecore} freed={MB}
```

- **`e-core=`** → gauge `chromium_renderers_ecore` (estado), no `chromium_ecore_demotions_total`.

### 2.5 Clasificación de fallos → `LastF chromium_ecore other unk`

Pipeline en `actuation_metrics.rs` al ingestir `ActuatorDecisionOutcome::Failed`:

1. **`ExecutionFailureReasonClass::classify(detail)`** (~96–145): busca subcadenas (`permission`, `esrch`, `errno`, …). Detalle típico de chromium: **`Debug` de `BlockReason`** (`PreconditionViolated`, `IdentityMismatch`, port hub, …) → cae en **`other`**.
2. **`RetryabilityClass::classify(detail)`** (~180–216): sin `EAGAIN`/`EPERM`/… reconocibles → **`unknown`**.
3. Dashboard **LastF** (~1080–1090): `retryability == "unknown"` → etiqueta **`unk`**.

Ejemplo compuesto: **`LastF chromium_ecore other unk`**

- `action_family` = primer segmento de `action_key` → `chromium_ecore`
- `reason` = bucket `other`
- tercer token = retryability abreviada `unk`

**No implica** “1k fallos desconocidos” por sí solo: son contadores **`failed_retryability.unknown`** (sesión) y **`failed_by_reason.other`** en actuation schema v3 (`Fail retry{} hard{} unk{}`).

Bloqueos **Blocked/Vetoed** (audio, contextual, continuity) **no** alimentan LastF; incrementan `blocked` / `vetoed`.

### 2.6 Números: intentos vs aplicados vs horizontes (ecore)

| Observación | Tipo |
|-------------|------|
| `ChromiumAction::DemoteToEcores` emitido por manager | Intento de ciclo |
| Evento `Applied` / `NoOp` / `Failed` | Recibo ledger (actuation) |
| `chromium_ecore_demotions_total` | **Aplicado confirmado** (acumulado) |
| `chromium_renderers_ecore` | **Estado actual** (cardinalidad set) |
| Ventanas medallion / GPU imagination | **Horizontes de evaluación** de utilidad (ciclos), separados de contadores runtime |

---

## 3. Diagrama resumido

```mermaid
flowchart LR
  subgraph core [Cognitive Core]
    D[decide_tick / Unified plan]
    M[materialize / materialize_unified]
  end
  subgraph gov [Governance main.rs]
    A[ActionAccumulator push_boost]
    C[cooldown + prefilter + budget]
    CA[cognitive_admitted_total]
  end
  subgraph disp [run_dispatch_tick]
    U[evaluate_utility_gate Admit for Boost]
    R[reflex / dedup]
    B[ActuationBroker]
  end
  subgraph kern [execute_actions]
    T[task_policy Foreground + nice -10]
    BA[boosts_applied]
  end
  D --> M --> A --> C --> CA --> disp
  U --> R --> B --> T --> BA
```

```mermaid
flowchart LR
  CM[ChromiumManager.update]
  DT[daemon_chromium_tick]
  MED[mediate SetMachPolicy Background]
  MQ[MachQoSManager.set_tier Background]
  CF[confirm_ecore_demotion]
  MET[chromium_ecore_demotions_total]
  GAU[chromium_renderers_ecore gauge]
  CM --> DT --> MED --> MQ --> CF
  CF -->|confirmed| MET
  CF --> GAU
```

---

## 4. Lagunas / no verificado en esta pasada

- Estado de feature flags en runtime (Unified rollout Active vs legacy-only) en el binario desplegado.
- Correlación en producción entre `actions_pushed_boost_total` y `boosts_applied` (requiere `runtime_metrics.json` + journal).
- Contenido exacto de `BlockReason` Debug en fallos ecore reales en macOS 26 (clasificación `other/unk` es heurística sobre strings).

---

## 5. Índice de archivos citados

| Tema | Ruta absoluta |
|------|----------------|
| decide + materialize legacy | `/Users/edcrtz/Documents/Codex/2026-07-04/in/work/apollo-silicon-reactor/crates/apollo-engine/src/engine/decide_actions.rs` |
| CognitiveCore | `.../crates/apollo-engine/src/engine/cognitive_model.rs` |
| filter_to_frame (contrato) | mismo |
| Unified runtime | `.../crates/apollo-engine/src/engine/cognitive_runtime.rs` |
| Accumulator boost counter | `.../crates/apollo-engine/src/engine/action_accumulator.rs` |
| Admit + cognitive_admitted | `.../src/bin/apollo-optimizerd/main.rs` |
| Utility gate + dispatch | `.../src/bin/apollo-optimizerd/daemon_dispatch_tick.rs` |
| utility_veto_eligible | `.../crates/apollo-engine/src/engine/telemetry_medallion.rs` |
| execute boost syscalls | `.../crates/apollo-engine/src/engine/execute_actions.rs` |
| Broker | `.../crates/apollo-engine/src/engine/actuation_broker.rs` |
| Mach demotion | `.../crates/apollo-engine/src/engine/mediator.rs`, `mach_qos.rs` |
| Actuation + LastF | `.../crates/apollo-engine/src/engine/actuation_metrics.rs` |
| Dashboard | `.../src/bin/apollo-optimizerctl/dashboard.rs` |
| Chromium manager | `.../crates/apollo-engine/src/engine/chromium_manager.rs` |
| Chromium tick | `.../src/bin/apollo-optimizerd/daemon_chromium_tick.rs` |
| Métricas runtime schema | `.../crates/apollo-engine/src/engine/types.rs` |
| Windowed boosts | `.../src/bin/apollo-optimizerd/metrics_reporter.rs` |
