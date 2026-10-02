# APOLLO — Robust Architecture and Recovery Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:executing-plans` to implement this plan task-by-task; use `superpowers:subagent-driven-development` only if that execution method is subsequently selected. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Convertir APOLLO en un optimizador que pueda demostrar beneficio neto, explicar cada decisión y recuperarse de fallos sin repetir efectos ni modificar el proceso equivocado.

**Architecture:** Migración incremental hacia medición versionada, catálogo de capacidades, propuestas tipadas, árbitro único, ejecutor con recuperación y evaluación independiente. El maestro propone; un núcleo determinista conserva las restricciones y la autoridad de ejecución. El entrenamiento y los experimentos quedan fuera del camino crítico.

**Tech Stack:** Conservar el lenguaje, runtime, runner de pruebas y mecanismos de macOS que use el repositorio real. Contratos serializables versionados, reloj monotónico, almacenamiento transaccional local y pruebas con adaptadores del sistema operativo. No se ha inspeccionado todavía el stack de APOLLO; este documento no prescribe Rust, Swift, Python ni un proveedor de modelos sin esa inspección.

**Spec:** Este documento contiene la especificación y el plan en un único archivo. Evidencia inicial: panel aportado por el usuario, adjunto `8d941764-b587-4be7-aed1-8e8460eb45fd/Texto pegado.txt`, y análisis de la conversación. Fecha del plan: **2026-10-01**; la hora de captura del panel no está disponible.

**Estado:** Plan activo en `apollo-silicon-reactor`. C00 inventario/docs en curso o hecho (ver `docs/apollo/recovery/`). No modificar el POS para implementar este plan.

## 1. Alcance, restricciones y resultado esperado

### Global Constraints

- Cubrir los 19 hallazgos del panel mediante diagnóstico, corrección si se confirma el defecto y una regresión verificable.
- Una señal del panel no demuestra por sí sola un bug. Ningún cambio de política se justifica solamente por el volumen de contadores.
- No interpretar `rev` como fallo, un porcentaje negativo como daño, `balanced-root` como arquitectura del modelo, ni `gold` como exactitud sin comprobar sus definiciones.
- No perseguir más actuaciones, menos bloqueos o menor RAM como objetivos independientes. El objetivo es la experiencia acordada y su costo total.
- No desactivar protecciones existentes para conseguir que pase una prueba o aumentar el número de acciones.
- No reconstruir todo APOLLO de una vez. Introducir contratos y desviar una familia de actuaciones a la vez.
- Mantener un único escritor por recurso, incluyendo rutas antiguas, helpers y procesos de recuperación. Un modo sombra nunca posee autoridad de escritura.
- No ejecutar comandos de shell generados por el maestro. Solo acciones tipadas de un catálogo permitido y comprobado.
- No prometer colocación de hilos en E/P cores por haber solicitado una preferencia de QoS.
- Mantener desconocido, ausente, obsoleto, no soportado y cero como estados distintos.
- No promover automáticamente una política sin cobertura, comparación válida y ausencia de regresiones dentro de límites definidos antes de medir.
- No fijar hoy un presupuesto universal de vatios, CPU o latencia como si estuviera medido. C05 convierte mediciones reales en un perfil versionado y obligatorio para los pasos posteriores.
- No incorporar títulos de ventanas, contenido de usuario o líneas de comandos completas a la telemetría de entrenamiento por defecto.
- Los valores nuevos de configuración deben quedar tipados, documentados y versionados; la ausencia de un perfil validado permite observación, pero no experimentación autónoma.
- Los comandos `git commit` de este documento son mensajes planificados. No representan hashes, cambios existentes ni autorización para publicar o desplegar.

### Review Focus

Cinco escenarios transversales que deben tener pruebas explícitas:

1. Un PID termina y se reutiliza antes de aplicar o restaurar: C03, C11 y C24 deben impedir actuar sobre el nuevo proceso.
2. La escritura al SO ocurre pero se pierde el acuse o muere el daemon: C09–C12 y C24 deben reconciliar sin repetir ciegamente el efecto.
3. Cambia la aplicación activa, comienza audio o se suspende el equipo durante una intervención: C06, C13–C15 y C24 deben revalidar, cancelar o censurar según el estado.
4. Se mezclan sesiones, horizontes o evaluaciones repetidas: C01, C04, C15–C16 y C18 deben impedir que se conviertan en evidencia independiente falsa.
5. Se agota disco, crece una cola o falla un teacher: C09, C17 y C24 deben degradar de forma acotada y conservar capacidad de recuperación.

### Definition of Done del programa

- Cada decisión observable se puede reconstruir desde su instantánea, versiones, motivos, acción y resultado.
- Los contadores del dashboard se reconcilian con el registro fuente en la misma ventana y alcance.
- Los errores provocados en pruebas tienen clasificación específica; los nuevos errores desconocidos se conservan y generan diagnóstico, no éxito ni reintentos ilimitados.
- No hay doble autoridad de actuación; reinicio, PID reutilizado, expiración y pérdida de acuse no causan escrituras indebidas.
- El modelo puede abstenerse y no controla sus propios límites ni aprueba su promoción.
- Al menos una intervención real muestra beneficio repetible frente a una referencia, con costo completo y guardas de experiencia.
- Las intervenciones sin evidencia quedan explícitamente en observación o sombra; no se presentan como funciones optimizadoras verificadas.
- La versión nueva pasa el banco de fallos y la transición de producción controlada antes de retirar la ruta antigua.

## 2. Hallazgos y trazabilidad

**O:** observación directa. **H:** hipótesis a comprobar. Los IDs son estables para issues, pruebas y commits.

| ID | Evidencia original | Diagnóstico que falta / solución prevista | Commits |
|---|---|---|---|
| H01 | `fail1k`, `unk1k`, `chromium_ecore other unk` | O: fallos sin causa útil visible. Clasificar error nativo, capacidad y recuperación. | C07, C08, C25 |
| H02 | `UX-p insufficient-samples` | O: ese indicador no tiene muestra suficiente. Definir objetivo UX y capturar señal válida. | C03, C05, C14, C15 |
| H03 | `expected -- measured -3%`, `S-5.9 H+0.2 AU-2.6%` | O: efecto ambiguo. Identificar magnitud, signo favorable, referencia, intervalo y horizonte. | C01, C14, C15, C25 |
| H04 | `cand984 pass801 fail508` | H: duplicación o dimensiones mezcladas. Separar candidatos, evaluaciones por criterio y veredicto final. | C04, C16, C25 |
| H05 | `Exec202`, `+757 -553 rec630`, miles en otras filas | O: alcance no explícito. Separar intentos, intervenciones, restauraciones y evaluaciones; no deducir tasas entre ellos. | C01, C04, C25 |
| H06 | `gold q100%`, `MetaCal88%`, `CalGold0/10` | H: calidad y validez confundidas. Publicar dimensiones y procedencia independientes. | C16, C18, C23, C25 |
| H07 | `MAE11% n1 cov0%` | O: una evaluación concreta carece de soporte para generalizar. Gates por cobertura y unidades independientes. | C15, C20, C23 |
| H08 | `JEPA:ood`, `n0`, `cens18 boundary-change` | O: contexto fuera de distribución y censura. Abstener o usar referencia conservadora; no etiquetar como cero. | C13, C15, C18, C20 |
| H09 | `prop34k blk48k noop27k rec12k` | H: trabajo repetido. Rastrear costo y duplicados; descartar inviables antes de inferir. | C05, C06, C10, C17 |
| H10 | `apply101 rev101` | H: alternancia innecesaria o restauración correcta. Registrar causa y duración, añadir histéresis donde proceda. | C04, C12, C13 |
| H11 | `boost201 sys1`, otros tipos en cero | H: sesgo de selección o capacidades ausentes. Embudo por tipo; investigar elegibilidad antes de ampliar acciones. | C06, C08, C20, C25 |
| H12 | `boost → pid29616`, WindowServer en ese PID | O: intervención sobre componente compartido. Identidad fuerte, protección por rol y validación de impacto global. | C03, C06, C11, C14 |
| H13 | `chromium_ecore`, `e-core0`, `freezeoff` | H: contrato de efecto imposible o capacidad desactivada. Descubrimiento real y verificación de postcondición. | C06, C08, C11 |
| H14 | daemon `1.26W`, `Saved0.00Wh` | O: costo atribuido visible; beneficio neto no demostrado por el panel. Comparación de equipo completo. | C05, C14, C15, C17 |
| H15 | `sensor:n/a`, `HAL n/a`, fallback de audio | O: señales incompletas. Tipar disponibilidad, frescura, origen y limitación de fallback. | C01, C03, C06, C13 |
| H16 | `active-incident`, presión moderada, score bajo | H: tiempos o semánticas distintos. Máquina de estados explícita con motivos de apertura y cierre. | C13, C25 |
| H17 | canary `promising ev0/0 … insufficient` | H: estado de promoción poco claro. Separar predicción, evaluación y elegibilidad de promoción. | C20, C23, C25 |
| H18 | numerosos teachers, Legacy/Unified, shadow/live | H: múltiples escritores o arbitraje opaco. Inventario de autoridad y árbitro/executor únicos. | C00, C10, C21, C22, C26 |
| H19 | `c-p95 105…`, `execfail…`, filas truncadas | O: presentación pierde datos. Vista resumida y exportación completa con unidades. | C04, C25 |

**No son defectos demostrados:** 21 renderers, 0.3 GB de swap, freeze apagado, cero purges, muchos rechazos ni un valor bajo de utilización. El plan no fuerza actividad para mejorar una cifra del panel.

## 3. Decisiones de arquitectura

### ADR-A: evolución modular del runtime actual

**Elegida:** mantener el proceso principal y sus módulos existentes, introducir interfaces internas y un límite claro para privilegios. Reutilizar el helper de macOS si existe; si no existe y una actuación exige privilegios, aislar solo esa función en un helper mínimo autenticado. No convertir APOLLO en una red de microservicios.

**Alternativa descartada:** reescritura completa. Dificultaría atribuir mejoras y obligaría a reemplazar simultáneamente sensores, control y aprendizaje.

**Alternativa descartada como primer paso:** cambiar el modelo maestro o añadir más teachers. No corrige errores de contabilidad, permisos, recuperación ni objetivos mal medidos.

### ADR-B: autoridad y privilegios

| Componente lógico | Puede hacer | No puede hacer |
|---|---|---|
| Collectors / Snapshot | Leer sensores, normalizar y marcar desconocidos | Ejecutar acciones o fabricar valores ausentes |
| Capability / Feasibility | Describir capacidades verificadas y restricciones | Suponer soporte por el nombre de la acción |
| Teachers / Maestro | Proponer sobre el conjunto viable, con procedencia | Escribir al SO, ampliar permisos o autoaprobarse |
| Safety / Arbiter | Revalidar, decidir prioridad y reservar recursos | Convertir falta de señal en permiso |
| Executor / Helper | Ejecutar una acción tipada autorizada y verificarla | Aceptar shell libre, recursos arbitrarios o tokens caducados |
| Journal / Recovery | Persistir intención, reconciliar y restaurar según contrato | Repetir una operación incierta sin inspeccionar el estado |
| Evaluator | Evaluar efecto, soporte e incertidumbre | Alterar retrospectivamente el objetivo para declarar éxito |
| Trainer / Registry | Crear candidatos y registrar versiones | Activar directamente un candidato en el runtime |
| Dashboard | Leer proyecciones y solicitar operaciones administrativas autorizadas | Mantener una segunda ruta de actuación |

### ADR-C: caminos rápido y lento

- **Camino de protección:** determinista, acotado, independiente del maestro. Gestiona cancelación, salud de sensores, límites y recuperación. El fallo del modelo no debe impedir restaurar un efecto.
- **Camino de decisión:** usa una instantánea inmutable y acciones viables; tiene timeout, límite de concurrencia y cancelación por cambio de contexto.
- **Camino de evaluación:** espera ventanas completas, detecta contaminación y agrega por intervención/episodio independiente.
- **Camino de aprendizaje:** opera fuera del ciclo sensible a latencia y consume solo datasets versionados y elegibles.
- Las frecuencias y presupuestos se fijan en C05 por dispositivo y workload; no se deducen de `c-p95 105…`.

### ADR-D: persistencia local y semántica de efectos

Reutilizar almacenamiento transaccional duradero si el repositorio ya lo tiene. Si no lo tiene, introducir SQLite con WAL para el journal, con un único escritor y pruebas de recuperación. El cierre de C00 identifica cuál de las dos ramas se implementa.

No existe una transacción atómica general entre la base local y las APIs de macOS. Se registra intención antes de escribir y se reconcilia después. La garantía es **no repetir ciegamente y converger al estado permitido**, no una promesa falsa de ejecución exactamente una vez frente a cualquier fallo del SO.

La propiedad temporal de un efecto se conserva con lease y token de generación. El helper comprueba el token; si el mecanismo de escritura no puede hacerlo, toda escritura debe pasar por un único broker que sí serialice y compruebe la generación.

La caducidad de un lease no demuestra que desapareció el efecto en el SO. El recurso permanece reservado para recuperación hasta inspeccionar y resolver el efecto anterior. La nueva instancia adquiere autoridad mediante exclusión comprobable del escritor anterior; un timeout no basta para asumir que dejó de escribir.

### ADR-E: beneficio neto y maestro

Antes de activar cada perfil se define un objetivo primario: por ejemplo, latencia de una tarea, tiempo de finalización o energía por tarea terminada. Las otras dimensiones son límites que no se pueden compensar arbitrariamente con un score.

Para objetivos de latencia/energía se puede expresar beneficio como `referencia - tratamiento`; para throughput, `tratamiento - referencia`. La magnitud, unidad y regla forman parte del contrato de métrica. No mezclar porcentajes con unidades diferentes en una suma sin pesos previamente validados.

El maestro aprende a elegir entre acciones viables y abstención usando beneficio condicionado al contexto, incertidumbre y costo de intervención. No identifica causalidad por el mero hecho de observar un antes/después. El baseline determinista permanece como alternativa y referencia.

## 4. Contratos compartidos

Los nombres siguientes son interfaces de diseño, no declaraciones de un lenguaje ya detectado. Se implementan en el lenguaje nativo del repo conservando estos significados.

| Tipo / interfaz | Campos y semántica obligatorios |
|---|---|
| `ProcessIdentity` | `boot_id`, `pid`, `start_time`, identidad ejecutable obtenida de fuente confiable; identidad de aplicación cuando exista. Un PID solo no identifica un recurso. |
| `MetricValue` | `metric_id`, valor numérico opcional, unidad, estado `VALID/MISSING/STALE/UNSUPPORTED/ERROR`, fuente, timestamp monotónico, incertidumbre si se conoce. `VALID` exige valor; ausente no equivale a cero. |
| `Snapshot` | `snapshot_id`, `boot_id`, secuencia, hora monotónica y UTC, `context_epoch`, identidades y métricas, versiones de esquema/colector. Cada señal conserva su tiempo real de captura. |
| `Capability` | `action_kind`, alcance, plataformas/versiones soportadas, privilegio requerido, soporte `SUPPORTED/UNSUPPORTED/UNKNOWN`, método de comprobación y contrato de efecto/restauración. |
| `DecisionContext` | Snapshot, catálogo versionado, conjunto viable, motivos de exclusión, perfil de objetivos/presupuestos y versiones activas. |
| `Proposal` | `proposal_id`, snapshot/contexto, versión de política/modelo, acción o `ABSTAIN`, recursos, precondiciones, caducidad, beneficio esperado y unidad, incertidumbre y procedencia. |
| `Grant` | Identidad de intervención, recursos concedidos, token de generación, identidad del proponente, expiración, límites y hash/versiones de la decisión autorizada. |
| `ActionReceipt` | `intervention_id`, `attempt_id`, grant, identidad objetivo, antes/después verificable, tiempos, estado de ejecución, error tipado y motivo de restauración cuando exista. |
| `ExecutionError` | Código interno, dominio/código nativo, etapa, capacidad, identidad objetivo, clasificación retryable/permanent/uncertain y diagnóstico reducido sin contenido privado. |
| `Evaluation` | `evaluation_id`, intervención o episodio, métrica, horizonte, contexto, protocolo/estimador, evidencia, efecto, incertidumbre, soporte y estado. La ejecución aceptada no es una evaluación positiva. |
| `PromotionDecision` | Candidato, baseline, dataset y protocolos versionados, resultados por estrato, gates, decisión `REJECT/HOLD/PROMOTE` y motivos. `PROMOTE` no equivale a ejecución del cambio. |

Interfaces funcionales:

```text
capture() -> Snapshot
feasible(snapshot, capabilities, profile) -> DecisionContext
propose(context, deadline) -> Proposal | Abstain
authorize(proposal, current_snapshot, reservations) -> Grant | Denial
execute(grant, proposal) -> ActionReceipt
reconcile(intervention_id, current_snapshot) -> RecoveryResult
evaluate(episode, protocol) -> Evaluation
assess_promotion(candidate, evidence, policy) -> PromotionDecision
```

### Identificadores y ventanas

- `session_id`: ejecución del runtime, cambia al reiniciar; no reemplaza `boot_id`.
- `intervention_id`: una intervención lógica, compartida por reintentos y recuperación.
- `attempt_id`: un intento concreto; no cuenta como una nueva intervención beneficiosa.
- `evaluation_id`: clave única por episodio/intervención, métrica, horizonte y versión del evaluador. Revisiones se relacionan explícitamente.
- Cada proyección declara alcance temporal, timestamps, filtros, versión y denominador. La fuente es el journal, no incrementos locales independientes en el dashboard.
- La reconciliación compara eventos y proyecciones hasta el mismo checkpoint confirmado. El dashboard muestra la antigüedad de ese checkpoint; no compara dos lecturas que avanzaron por separado como si fueran una instantánea coherente.
- Una restauración esperada no incrementa fallos. Una acción bloqueada no incrementa efectos negativos. Una evaluación censurada no incrementa éxitos ni ceros.

### Máquina de estados de intervención

```text
PROPOSED -> DENIED | EXPIRED | RESERVED
RESERVED -> PREPARED | CANCELLED
PREPARED -> APPLYING
APPLYING -> APPLIED_VERIFIED | FAILED | UNCERTAIN
UNCERTAIN -> RECONCILING
RECONCILING -> APPLIED_VERIFIED | NOT_APPLIED | RESTORED | CONFLICT | UNRECOVERABLE
APPLIED_VERIFIED -> ACTIVE
ACTIVE -> RESTORE_PENDING | COMPLETED
RESTORE_PENDING -> RESTORING
RESTORING -> RESTORED | CONFLICT | UNCERTAIN
```

`COMPLETED` solo es válido para contratos que no requieren restauración o cuyo efecto terminó y se verificó. `NOT_APPLIED` puede iniciar un nuevo intento únicamente con autorización revalidada. Una discrepancia entre generaciones o identidad detiene la escritura. La ruta `UNCERTAIN` conserva qué operación estaba pendiente: aplicación o restauración.

### Evaluación separada

Estados: `PENDING`, `VALID`, `INSUFFICIENT`, `CENSORED`, `INVALID`. Solo una evaluación `VALID` produce una conclusión de beneficio/daño/no diferencia según el protocolo. No inferir que el beneficio es cero si un intervalo incluye cero: puede no haber precisión suficiente.

## 5. Seguridad de ejecución y recuperación

1. Validar snapshot, contexto, contrato, privilegios y caducidad antes de reservar; revalidar al aplicar.
2. Para recursos superpuestos, conceder reservas en orden canónico y de manera atómica: una acción sobre una aplicación puede entrar en conflicto con acciones sobre sus hijos.
3. Persistir `PREPARED` y el baseline verificable antes de invocar el SO. Si no se puede persistir, no iniciar un nuevo efecto.
4. Aplicar por el broker autorizado; verificar postcondición y persistir el resultado. Un retorno exitoso de API no demuestra por sí solo el efecto solicitado.
5. Ante pérdida de acuse o crash, consultar journal y estado actual antes de reintentar.
6. Restaurar únicamente sobre la misma identidad y cuando el estado coincide con el efecto que APOLLO posee. Si existe cambio externo, registrar `CONFLICT` y no sobrescribirlo.
7. No asumir compare-and-swap nativo donde no existe. Cuando no puede garantizarse una restauración suficientemente segura, esa capacidad queda fuera del conjunto autónomo.
8. Tras reboot no reproducir escrituras sobre procesos de la sesión anterior. Cerrar referencias antiguas mediante recuperación y evidencia de cambio de arranque.
9. El kill switch detiene nuevas autorizaciones y ejecuta drenaje/restauración verificable. No matar primero al único componente capaz de restaurar.
10. Errores permanentes no se reintentan por tiempo. Errores transitorios usan límite finito, backoff y caducidad; operaciones inciertas se reconcilian.
11. El helper valida identidad del cliente, contrato permitido, grant, generación y límites. No acepta paths, PIDs o argumentos arbitrarios fuera del recurso autorizado.
12. Si falla almacenamiento durante un efecto activo, priorizar la recuperación permitida usando estado verificable; registrar por canal acotado independiente el fallo. No iniciar más efectos hasta reconciliar.
13. La recuperación obtiene una autorización propia y limitada a reconciliar/restaurar el efecto registrado; no reutiliza para aplicar una acción un grant ya vencido.
14. El broker conserva su exclusión frente a instancias antiguas y conexiones IPC pendientes. Una partición o bloqueo del helper produce indisponibilidad explícita; nunca habilita un segundo escritor como fallback.

## 6. Archivos y mapeo al repositorio

**Importante:** las rutas de código actuales no son conocidas. C00 debe registrar el mapeo entre los módulos lógicos de la tabla y archivos reales, con referencias a funciones existentes. No crear un segundo árbol paralelo porque un directorio sugerido no coincida con el proyecto.

Rutas nuevas propuestas de documentación y contratos, relativas a APOLLO:

| Ruta | Responsabilidad |
|---|---|
| `docs/apollo/recovery/repository-map.md` | Rutas reales, stack, comandos nativos y autoridad de cada componente |
| `docs/apollo/recovery/evidence-register.md` | H01–H19, evidencia, diagnóstico y cierre |
| `docs/apollo/recovery/architecture-decisions.md` | ADRs aprobados durante ejecución |
| `docs/apollo/recovery/metrics.md` | Semántica, unidades, denominadores y ventanas |
| `docs/apollo/recovery/experiment-protocol.md` | Objetivos, guardas, diseño experimental y reglas de promoción |
| `docs/apollo/recovery/runbook.md` | Arranque, recuperación, kill switch, rollback y diagnóstico |
| `schemas/apollo/v1/*.schema.json` | Contratos serializados de snapshot, propuesta, recibo, error y evaluación |
| `tests/apollo/fixtures/` | Eventos, instantáneas y secuencias reproducibles sin datos privados |
| `tests/apollo/cases.json` | Selectores de pruebas y comandos nativos; tests ausentes no pasan |
| `config/apollo/recovery-flags.*` | Archivo nativo de flags; extensión exacta se decide en C00 |
| `config/apollo/profiles/` | Perfiles validados por hardware/workload, umbrales y presupuestos |
| `tools/apollo-check` | Entrada nueva y estable al runner real, creada en C02 |

Módulos lógicos que C00 mapea: `contracts`, `telemetry`, `metrics`, `capabilities`, `errors`, `actuators`, `journal`, `arbiter`, `executor`, `recovery`, `control`, `experiments`, `evaluator`, `quality`, `runtime-budget`, `datasets`, `baseline`, `master`, `teachers`, `migration`, `promotion`, `faults`, `dashboard`.

### Mapeo C00 → rutas reales (apollo-silicon-reactor)

| Módulo lógico | Ruta / ancla real |
|---|---|
| `contracts` / Core | `crates/apollo-engine/src/engine/cognitive_model.rs`, `cognitive_contract.rs`, `cognitive_runtime.rs` |
| `telemetry` / medallion | `crates/apollo-engine/src/engine/telemetry_medallion.rs`, `actuation_metrics.rs` |
| `metrics` / LSE | `crates/apollo-engine/src/engine/lse_counters.rs`, `types.rs` (`RuntimeMetrics`), `src/bin/apollo-optimizerd/metrics_reporter.rs`, `daemon_state.rs` |
| `capabilities` | `CapabilityReport` en engine types / collector; Continuity budgets en `continuity.rs` |
| `errors` / BlockReason | `mediator.rs`, `execute_actions.rs`, clasificación dashboard en `actuation_metrics.rs` |
| `actuators` | `execute_actions.rs`, `mach_qos.rs`, `jetsam_control.rs`, `mediator.rs` effectors |
| `journal` | `journal.rs` + append desde `execute_actions`; path `/var/lib/apollo/journal.jsonl` |
| `arbiter` / gates | `safety.rs`, `action_policy.rs`, `shadow_evaluator.rs`, utility gate en `daemon_dispatch_tick.rs` |
| `executor` | `ActuationBroker` + `daemon_dispatch_tick.rs` → `execute_actions` |
| `recovery` / Continuity | `continuity.rs`; docs under `docs/apollo/recovery/` |
| `control` / kill switch | `/var/run/apollo.disable`; feature gates `daemon_feature_gates.rs` |
| `experiments` | `microexperiment_lab.rs`, `experiments.enable` sentinel |
| `evaluator` / shadow | `shadow_evaluator.rs`, `shadow_signals.rs` |
| `quality` / AIS | `intelligence_score.rs`, deploy-gate scripts |
| `runtime-budget` | `SafetyPolicy` budgets, `adaptive_overhead.rs`, Continuity adaptive budget |
| `datasets` / learned | `learned_state.rs` → `learned_state.json` |
| `baseline` / HW profile | `scripts/hardware-build-profile.sh`, `HardwareRegime` |
| `master` / Core | `CognitiveCore` unique producer contract + tests `cognitive_core_unique_producer.rs` |
| `teachers` | heads / nominations in `cognitive_model.rs`; prewarm Markov `daemon_markov_tick.rs` |
| `migration` / dual path | Legacy frame vs Unified in `decide_actions.rs` / `cognitive_runtime.rs` |
| `promotion` | evidence promotion / canary modules (later commits) |
| `faults` | circuit breaker, LastF / `failed_by_reason` |
| `dashboard` | `src/bin/apollo-optimizerctl/dashboard.rs`; fixture `tests/apollo/fixtures/dashboard-original.txt` |

**Almacenamiento local (C00):** reutilizar JSON/JSONL existentes bajo `/var/lib/apollo` (ADR-C00-9). No introducir SQLite en el primer bloque.  
**Flags recovery:** formato nativo pendiente C02+; hoy kill switch file + env/plist existentes — no crear `config/apollo/recovery-flags.*` vacío en C00.  
**Retiro/restauración:** effect-ledger TTL reconcile; startup orphan nice cleanup; Continuity Restore; shutdown unfreeze — ver `repository-map.md` / writers draft.

### Comandos de verificación propuestos

Estos comandos **no existen todavía**. C02 crea el wrapper y lo conecta al runner encontrado en C00; no sustituye pruebas reales por fixtures estáticos.

**Runner nativo documentado en C00 (mientras tanto):**

```bash
source scripts/hardware-build-profile.sh
cargo test -p apollo-engine --test cognitive_core_unique_producer --test continuity_guardian_contract -- --test-threads=1
```

```bash
./tools/apollo-check unit contracts
./tools/apollo-check integration recovery
./tools/apollo-check replay metrics
./tools/apollo-check bench overhead --profile <perfil-versionado>
./tools/apollo-check bench benefit --protocol <protocolo-versionado>
./tools/apollo-check faults recovery
./tools/apollo-check all
```

Cada selector se registra en `tests/apollo/cases.json` con archivos/casos nativos. Selector inexistente, conjunto vacío, resultado omitido o dependencia requerida ausente da salida no exitosa. Las pruebas reales sobre macOS se ejecutan solo en la máquina de ensayo indicada en el protocolo; los tests ordinarios usan adaptadores falsos y nunca alteran WindowServer del equipo de trabajo.

## 7. Secuencia de commits y dependencias

Cada commit debe ser revisable, pasar su verificación específica y actualizar el registro de evidencia. Los mensajes siguientes son los mensajes exactos propuestos; no agruparlos en un único commit masivo.

| Commit | Mensaje | Depende de |
|---|---|---|
| C00 | `docs(apollo): map runtime authority and establish recovery baseline` | Repositorio de APOLLO identificado |
| C01 | `feat(contracts): define versioned decision and effect semantics` | C00 |
| C02 | `test(apollo): add native verification entrypoint and scenario fixtures` | C00, C01 |
| C03 | `fix(telemetry): preserve signal validity and process identity` | C01, C02 |
| C04 | `fix(metrics): reconcile counters by intervention and evaluation scope` | C01, C02 |
| C05 | `perf(apollo): measure optimizer overhead and define runtime budgets` | C03, C04 |
| C06 | `feat(capabilities): filter unsupported and unsafe actions before planning` | C03, C05 |
| C07 | `fix(errors): classify native actuator failures and retry eligibility` | C01, C02 |
| C08 | `fix(actuators): verify supported effects and expose capability failures` | C06, C07 |
| C09 | `feat(journal): persist action intent and uncertain execution state` | C01, C02, C07 |
| C10 | `feat(arbiter): enforce exclusive grants and bounded proposal admission` | C05, C06, C09 |
| C11 | `feat(executor): validate grants and verify operating system effects` | C08, C09, C10 |
| C12 | `fix(recovery): reconcile uncertain effects and restore owned state` | C11 |
| C13 | `fix(control): prevent action oscillation and stale-context execution` | C03, C10, C12 |
| C14 | `test(experiments): add controlled UX and energy comparison protocols` | C03, C05, C12, C13 |
| C15 | `feat(evaluator): separate observed changes from validated benefits` | C01, C04, C14 |
| C16 | `fix(quality): separate evidence support from gold and calibration labels` | C04, C15 |
| C17 | `perf(runtime): bound inference queues and suspend redundant work` | C05, C10, C13 |
| C18 | `fix(learning): curate independent versioned training episodes` | C15, C16 |
| C19 | `feat(policy): add a measured deterministic baseline with abstention` | C06, C13, C15 |
| C20 | `feat(master): rank feasible actions with uncertainty and explicit abstention` | C17, C18, C19 |
| C21 | `refactor(teachers): route bounded advisory outputs through one arbiter` | C10, C17, C20 |
| C22 | `refactor(runtime): migrate one action family to the unified executor` | C12, C13, C19, C21 |
| C23 | `feat(promotion): gate policy activation on independent validated evidence` | C15, C16, C18, C20, C22 |
| C24 | `test(resilience): verify crash recovery and control-loop invariants` | C12, C13, C17, C22, C23 |
| C25 | `fix(dashboard): expose scoped outcomes and complete diagnostics` | C04, C07, C16, C23 |
| C26 | `feat(release): stage migration with verified drain and rollback` | C24, C25 |
| C27 | `chore(apollo): retire bypass writers after validated migration` | C26 y evidencia del período de observación |

Hasta C21, las nuevas rutas permanecen en pruebas/sombra salvo observación y correcciones pasivas que no alteren actuaciones. C22 habilita únicamente una familia controlada; C26 gobierna la ampliación. C23 es obligatorio antes de cualquier promoción autónoma.

## 8. Tareas por commit

Regla general para cada cambio de comportamiento: reproducir la condición con una prueba que falle por la causa esperada, corregir, verificar, revisar diff y crear el commit indicado. No hacer pasar pruebas relajando contratos ni contando `skipped` como validación.

### C00 — Inventario y baseline del sistema real

**Archivos:** crear `docs/apollo/recovery/repository-map.md`, `evidence-register.md`, `architecture-decisions.md` y fixture de panel en `tests/apollo/fixtures/dashboard-original.txt`.

**Consume:** repositorio real y captura. **Produce:** mapeo de módulos a rutas, runner y comandos exactos, build identificable y tabla de escritores.

- [x] Identificar lenguaje, entrypoints, daemon/helper, configuración efectiva, persistencia, versiones de macOS/arquitectura soportadas y runner existente. No imprimir credenciales.
- [x] Trazar una propuesta de `boost` y un fallo de `chromium_ecore` hasta la API y la proyección del panel. Documentar si los números son intentos, acciones u horizontes.
- [x] Enumerar todas las rutas que modifican prioridades, QoS, memoria, freeze, procesos y políticas; marcar `live/shadow/legacy` y quién las autoriza.
- [x] Ejecutar build y suites existentes con sus comandos nativos; guardar resultado, omisiones, revisión/configuración y estado inicial. No usar resultados del POS.
- [x] Rellenar el mapeo de la sección 6 con rutas reales. Registrar reglas de retiro/restauración y decisión de almacenamiento local.
- [x] Commit: `docs(apollo): map runtime authority and establish recovery baseline`.

**Aceptación:** se puede señalar el archivo y función que generan cada contador H01–H19, o se registra exactamente qué instrumentación falta. Las hipótesis no comprobadas permanecen abiertas.

### C01 — Contratos, objetivos y errores de semántica

**Archivos:** `schemas/apollo/v1/{snapshot,proposal,receipt,error,evaluation}.schema.json`, `docs/apollo/recovery/metrics.md`; módulo nativo `contracts` según C00.

**Consume:** inventario. **Produce:** tipos y validadores de la sección 4.

- [x] Añadir pruebas `unknown_is_not_zero`, `metric_requires_unit_and_direction`, `evaluation_is_not_receipt` y `scope_requires_window_and_version` al runner nativo. Probar que se rechazan mezclas de unidades y estados inválidos.
- [x] Ejecutarlas con el comando nativo documentado en C00 y comprobar el fallo esperado antes de implementar.
- [x] Implementar contratos y compatibilidad de lectura; añadir defaults solo cuando su semántica esté definida, nunca para fabricar una medición.
- [x] Documentar qué significa cada abreviatura del panel o sustituirla por una métrica definida. No reinterpretar históricos ambiguos como datos nuevos.
- [x] Verificar round trip, versiones incompatibles y campos obligatorios; commit: `feat(contracts): define versioned decision and effect semantics`.

**Aceptación:** no se puede serializar un beneficio válido sin objetivo, unidad, horizonte y procedencia.

### C02 — Pruebas reproducibles y runner común

**Archivos:** `tools/apollo-check`, `tests/apollo/cases.json`, fixtures de reloj, identidades y adaptadores SO en rutas nativas del mapeo.

**Consume:** C00/C01. **Produce:** wrapper real, reloj inyectable y adaptador de SO sustituible.

- [x] Probar `empty_selector_fails`, `missing_runner_fails`, `skipped_required_case_fails` y que las pruebas ordinarias no invocan APIs mutantes reales.
- [x] Implementar el wrapper que despacha al runner nativo, conserva salida/código y publica un resumen estructurado con casos ejecutados.
- [x] Introducir fixtures de proceso vivo/terminado/reutilizado, fallo de permisos, señal ausente, grant y crash entre etapas. No cambiar todavía la política activa.
- [x] Registrar selectores base y verificar `./tools/apollo-check unit contracts` y el autotest del wrapper.
- [x] Commit: `test(apollo): add native verification entrypoint and scenario fixtures`.

**Aceptación:** un comando que no corre pruebas falla claramente; la simulación de SO no puede escribir sobre procesos reales.

### C03 — Sensores, tiempos e identidad

**Archivos:** módulo `telemetry`, adaptadores de proceso y snapshot; fixtures en `tests/apollo/fixtures/telemetry/`.

**Interfaces:** `capture() -> Snapshot`, `same_process(a, b) -> bool`, `freshness(metric, now, profile) -> SignalState`.

- [x] Reproducir PID reutilizado, reinicio de máquina, salto del reloj UTC, sensor térmico ausente y datos de audio obsoletos.
- [x] Preservar timestamp por señal y coherencia por `context_epoch`; rechazar snapshots aparentemente recientes que contienen una señal necesaria caducada.
- [x] Normalizar CPU con denominador explícito —un núcleo o capacidad total— y energía con origen/método. Conservar UTC para correlación y reloj monotónico para duraciones.
- [x] Verificar atribución aplicación/coalición/proceso con hijos Chromium y procesos compartidos. Un consumidor del ranking ausente del inventario de aplicaciones debe figurar como alcance no cubierto; no asignarlo a otra aplicación por similitud de nombre.
- [x] Ejecutar `./tools/apollo-check unit telemetry` y `./tools/apollo-check integration telemetry`.
- [x] Commit: `fix(telemetry): preserve signal validity and process identity`.

**Aceptación:** ninguna señal desconocida habilita una acción que requiere esa señal válida; un proceso nuevo nunca coincide con el anterior por compartir PID.

### C04 — Contadores y proyecciones reconciliables

**Archivos:** módulo `metrics`, `docs/apollo/recovery/metrics.md`, fixtures `metrics/mixed-scopes.jsonl`.

**Interfaces:** `project(events, window, scope) -> ScopedMetrics`; `reconcile_projection(events, projection) -> ReconciliationReport`.

- [x] Crear un fixture con una intervención, dos intentos, una restauración, dos horizontes y un evento duplicado. Afirmar conteos distintos y deduplicación por identidad; probar también llegada tardía y lectura concurrente usando un checkpoint común.
- [x] Separar propuestas, admisiones, aplicaciones, errores, restauraciones y evaluaciones. Modelar `pass/fail` por criterio si pueden coexistir para un candidato.
- [x] Añadir lectura de eventos históricos etiquetados como legado; lo que no tenga alcance verificable no entra en tasas nuevas.
- [x] Ejecutar `./tools/apollo-check replay metrics`; exigir igualdad exacta de la proyección y contadores recalculados para la misma ventana.
- [x] Commit: `fix(metrics): reconcile counters by intervention and evaluation scope`.

**Aceptación:** el caso `cand984/pass801/fail508` es explicable por dimensiones explícitas o produce una alerta de inconsistencia, nunca una tasa engañosa.

### C05 — Costo del optimizador y presupuesto operativo

**Archivos:** módulos `experiments` y `runtime-budget`; `config/apollo/profiles/`; protocolo y runner de benchmark nativos.

**Interfaces:** `measure_overhead(workload, mode, profile) -> OverheadReport`; `validate_profile(profile) -> ValidationResult`.

- [x] Implementar protocolo reproducible con APOLLO desactivado, observador y activo, variando orden y controlando caché/calor/alimentación; probar que reportes con diferente workload no se combinan.
- [x] Medir daemon, helper, teachers y dashboard; registrar CPU, memoria, despertares, I/O, energía total disponible y latencia del ciclo con unidades.
- [x] Seleccionar un perfil real de dispositivo/workload, fijar objetivos, presupuesto de recursos, límites de colas y límites de experiencia **antes** de evaluar candidatos. Justificar valores con el baseline.
- [x] Distinguir consumo medido de atribución estimada por proceso. Cero muestras de energía produce “no evaluable”, no ahorro cero validado.
- [x] Ejecutar `./tools/apollo-check bench overhead --profile <perfil-versionado-creado>`; guardar datos, build y configuración.
- [x] Commit: `perf(apollo): measure optimizer overhead and define runtime budgets`.

**Aceptación:** existe un perfil versionado concreto. Sin él, C10/C17 permiten observar pero no admiten experimentación autónoma.

### C06 — Capacidad y factibilidad antes del maestro

**Archivos:** módulo `capabilities`, política de recursos protegidos y pruebas de compatibilidad.

**Interfaces:** `discover_capabilities(host) -> CapabilityCatalog`; `feasible(snapshot, catalog, profile) -> DecisionContext`.

- [ ] Probar capacidad desconocida, permiso ausente, API no soportada, proceso crítico, audio/video activo o de estado desconocido y datos obsoletos.
- [ ] Construir catálogo por versión de SO, privilegios y adaptador; una capacidad desconocida no se ofrece como ejecutable.
- [ ] Excluir intervenciones experimentales directas sobre procesos críticos como WindowServer salvo protocolo específico validado; identificar por identidad/rol confiables, no solo nombre.
- [ ] Cachear motivos de inviabilidad con invalidación por cambio relevante; repetir la comprobación crítica al autorizar/aplicar.
- [ ] Ejecutar `./tools/apollo-check unit capabilities`; commit: `feat(capabilities): filter unsupported and unsafe actions before planning`.

**Aceptación:** una operación no soportada se rechaza antes de inferencia y aparece con motivo concreto; abstención sigue disponible.

### C07 — Errores y reintentos con significado

**Archivos:** módulo `errors`, adaptadores nativos; fixtures de códigos observados en C00.

**Interfaces:** `classify(native_error, stage, capability) -> ExecutionError`; `retry_policy(error, attempt, deadline) -> RetryDecision`.

- [ ] Reproducir el error real de `chromium_ecore`; fijar su clasificación sin borrar dominio/código originales.
- [ ] Cubrir `UNSUPPORTED`, `PERMISSION_DENIED`, `PROCESS_GONE`, `IDENTITY_CHANGED`, `STALE_CONTEXT`, `TIMEOUT`, `CONFLICT`, `POSTCONDITION_FAILED`, `UNCERTAIN` y `UNKNOWN` con diagnósticos pertinentes.
- [ ] Prohibir reintentos de errores permanentes; limitar transitorios por perfil y caducidad. `UNCERTAIN` va a recuperación; `UNKNOWN` conserva evidencia y activa supresión acotada de la capacidad afectada, sin tormenta de reintentos.
- [ ] Ejecutar `./tools/apollo-check unit errors`; commit: `fix(errors): classify native actuator failures and retry eligibility`.

**Aceptación:** todos los errores conocidos de la matriz tienen categoría concreta; desconocidos siguen visibles y no se ocultan mediante una categoría genérica de éxito.

### C08 — Contrato real de cada actuador

**Archivos:** módulo `actuators`, registro de capacidades y tests por acción.

**Interfaces:** `preflight(action, identity) -> PreflightResult`; `inspect_effect(action, identity) -> EffectState`; `apply_native(action) -> NativeResult`.

- [ ] Para cada acción existente, documentar qué API usa, privilegio, postcondición observable, idempotencia y capacidad de restauración.
- [ ] Probar éxito de API sin efecto observable, API no soportada y diferencias entre preferencia QoS y ubicación real de ejecución.
- [ ] Corregir el adaptador de `chromium_ecore` si hay un defecto soportado por evidencia; si el efecto no es verificable/soportado, retirarlo del conjunto autónomo y explicarlo. No reemplazar una promesa imposible por un éxito simulado.
- [ ] Ejecutar `./tools/apollo-check integration actuators` con SO falso y matriz real de compatibilidad en host de ensayo.
- [ ] Commit: `fix(actuators): verify supported effects and expose capability failures`.

**Aceptación:** cada capacidad que se anuncia ejecutable tiene una prueba de efecto y una política explícita de recuperación.

### C09 — Journal y estado incierto duraderos

**Archivos:** módulo `journal`, migración transaccional nativa, pruebas de crash/corrupción.

**Interfaces:** `prepare(grant, baseline) -> PreparedAction`; `append_transition(id, expected_version, event) -> TransitionResult`; `list_unresolved() -> Intervention[]`.

- [ ] Probar intención duplicada, transición ilegal, proceso que muere tras persistir, disco lleno, escritura parcial y reapertura del journal.
- [ ] Persistir máquina de estados con unicidad por intervención y versión; registrar intentos por separado, compatibilidad de esquema y lectura de estados pendientes.
- [ ] Añadir retención por tamaño/edad sin eliminar intervenciones activas o sin reconciliar; bloquear nuevas actuaciones si no se puede guardar su intención.
- [ ] Ejecutar `./tools/apollo-check integration journal`.
- [ ] Commit: `feat(journal): persist action intent and uncertain execution state`.

**Aceptación:** un reinicio permite distinguir no iniciado, aplicado, incierto y pendiente de restaurar; ningún efecto nuevo comienza sin intención persistida.

### C10 — Árbitro exclusivo y admisión acotada

**Archivos:** módulo `arbiter`, definición de recursos y leases.

**Interfaces:** `authorize(proposal, current_snapshot, reservations) -> Grant | Denial`; `release(grant) -> ReleaseResult`.

- [ ] Probar propuestas duplicadas, acciones opuestas, solapamiento padre/hijo, expiración, saturación, proponente en sombra y token antiguo. Un lease vencido con efecto aún presente bloquea una nueva aplicación hasta reconciliar.
- [ ] Implementar reservas atómicas por conjunto de recursos, orden canónico, generaciones y presupuesto; no mantener grants que no puedan ejecutarse antes de caducar.
- [ ] Unificar deduplicación por acción normalizada, recurso/contexto y objetivo. Un cambio relevante de contexto permite reevaluar sin reutilizar un rechazo obsoleto.
- [ ] Ejecutar `./tools/apollo-check unit arbiter` y `./tools/apollo-check integration arbiter`.
- [ ] Commit: `feat(arbiter): enforce exclusive grants and bounded proposal admission`.

**Aceptación:** dos rutas concurrentes no obtienen permiso efectivo sobre recursos en conflicto; los rechazos tienen motivo y no se etiquetan como fallos de ejecución.

### C11 — Ejecutor y frontera de privilegio

**Archivos:** módulo `executor`, helper/broker nativo y validación de IPC existente.

**Interfaces:** `execute(grant, proposal) -> ActionReceipt`; consume contratos C08 y journal C09.

- [ ] Probar caller no autorizado, contrato malformado, grant vencido, generación vieja, PID reutilizado y cambio de contexto entre admisión y aplicación.
- [ ] Serializar las escrituras por broker autorizado; revalidar recurso y privilegios, guardar baseline, aplicar y comprobar postcondición.
- [ ] Restringir IPC a acciones y recursos del grant; limitar tamaño, concurrencia y caducidad. El helper nunca acepta texto de comando del modelo.
- [ ] Probar pérdida de acuse después de aplicar: resultado `UNCERTAIN`, sin segunda aplicación automática.
- [ ] Ejecutar `./tools/apollo-check integration executor`; commit: `feat(executor): validate grants and verify operating system effects`.

**Aceptación:** un éxito reportado corresponde a una postcondición verificada; no se promete atomicidad entre SO y journal.

### C12 — Recuperación y restauración de efectos propios

**Archivos:** módulo `recovery`, startup del daemon y watchdog/helper según contrato existente.

**Interfaces:** `reconcile(intervention_id, current_snapshot) -> RecoveryResult`; `drain(reason) -> DrainReport`.

- [ ] Inyectar crash antes de escribir, después de escribir, antes de confirmar y durante restauración; probar también identidad cambiada y modificación externa.
- [ ] Recuperar usando baseline, estado esperado y estado actual; no repetir si el efecto ya existe, ni restaurar encima de un cambio externo. Obtener autorización de recuperación limitada, sin resucitar grants vencidos.
- [ ] Implementar drenaje con estados verificables y reporte de pendientes/conflictos. Tras reboot invalidar identidades anteriores y nunca reemitir sus acciones.
- [ ] Ejecutar `./tools/apollo-check integration recovery` y `./tools/apollo-check faults recovery`.
- [ ] Commit: `fix(recovery): reconcile uncertain effects and restore owned state`.

**Aceptación:** las pruebas prueban convergencia o conflicto explícito; ningún estado ambiguo se oculta como restaurado.

### C13 — Control estable, incidentes y cambios de contexto

**Archivos:** módulo `control`, configuración versionada de histéresis/duración.

**Interfaces:** `update_control(snapshot, events, profile) -> ControlState`; `context_changed(old, current) -> ContextChange`.

- [ ] Crear secuencias que oscilan alrededor del umbral, aplicación que cambia, audio que inicia, sensor que queda obsoleto y suspensión/reanudación.
- [ ] Separar estados `NORMAL/DEGRADED/INCIDENT/RECOVERING` con condiciones de entrada/salida, razón y tiempo. No cerrar un incidente solo porque cayó un score no relacionado.
- [ ] Añadir histéresis y ventanas de estabilización según perfil C05; respetar límite de duración y permitir cancelación inmediata por una guarda crítica.
- [ ] Distinguir restauración programada, cancelación de contexto, conflicto y reversión por regresión observada.
- [ ] Ejecutar `./tools/apollo-check replay control`; commit: `fix(control): prevent action oscillation and stale-context execution`.

**Aceptación:** señales ruidosas no producen aplicación/restauración por cada muestra y un contexto nuevo no hereda decisiones antiguas.

### C14 — Experimentos de UX y energía

**Archivos:** módulo `experiments`, `docs/apollo/recovery/experiment-protocol.md`, workloads versionados.

**Interfaces:** `run_protocol(protocol, profile, seed) -> ExperimentRun`.

- [ ] Definir métricas primarias, límites secundarios, unidad independiente, diferencia mínima relevante, calentamiento y lavado entre condiciones antes de observar resultados.
- [ ] Usar orden aleatorizado/balanceado cuando sea seguro, carga comparable y baseline del SO más política conservadora. Controlar batería/corriente, calor, caché y cambio de tarea.
- [ ] Medir energía del sistema por tarea completa o ventana comparable; incluye implícitamente APOLLO. No restar nuevamente el costo del daemon si ya está dentro del total.
- [ ] Separar escenarios idle, interacción UI, carga CPU y audio/video; utilizar tareas reproducibles con alcance documentado.
- [ ] Ejecutar `./tools/apollo-check bench benefit --protocol <protocolo-versionado-creado>` y comprobar que una condición contaminada queda fuera del análisis primario con causa visible.
- [ ] Commit: `test(experiments): add controlled UX and energy comparison protocols`.

**Aceptación:** una comparación antes/después sin control no se etiqueta como efecto causal validado; energía no disponible no autoriza una afirmación de ahorro.

### C15 — Evaluación independiente del resultado

**Archivos:** módulo `evaluator`, contratos de episodio y evaluación.

**Interfaces:** `evaluate(episode, protocol) -> Evaluation`; `aggregate(evaluations, protocol) -> EvidenceSummary`.

- [ ] Probar mejora, daño, efecto incierto, una sola muestra, cambio de contexto, intervención superpuesta, recuperación y referencia ausente.
- [ ] Distinguir resultado observado de estimación validada por el protocolo. Contabilizar correlación por sesión/episodio; varios horizontes no inflan el tamaño efectivo de muestra.
- [ ] Censurar ventanas contaminadas con motivo y medir la tasa de censura por condición; no descartar selectivamente resultados adversos.
- [ ] Producir intervalo/estimador, soporte, dirección y estado; para tamaños insuficientes emitir `INSUFFICIENT`.
- [ ] Ejecutar `./tools/apollo-check unit evaluator` y `./tools/apollo-check replay evaluator`.
- [ ] Commit: `feat(evaluator): separate observed changes from validated benefits`.

**Aceptación:** `n1/cov0` no produce un certificado de calidad, y una API exitosa con resultado adverso se contabiliza como ejecución exitosa y evaluación adversa, sin contradicción.

### C16 — Calidad, Gold y calibración separadas

**Archivos:** módulo `quality`, proyecciones de candidatos y evaluación.

**Interfaces:** `assess_quality(episode, criteria_version) -> QualityVector`; `calibration_report(predictions, labels, split) -> CalibrationReport`.

- [ ] Reproducir candidatos con varios criterios, duplicados, predicción sin etiqueta y etiqueta sin protocolo válido.
- [ ] Separar integridad del dato, validez de ejecución, evaluabilidad, cobertura, calibración y beneficio. Definir el uso de `gold` como una etiqueta concreta y versionada o retirarla del resumen.
- [ ] Preservar recuentos de candidatos únicos y resultados por criterio; publicar `not_evaluable` separado de fallo de calidad.
- [ ] Ejecutar `./tools/apollo-check unit quality` y `./tools/apollo-check replay metrics`.
- [ ] Commit: `fix(quality): separate evidence support from gold and calibration labels`.

**Aceptación:** no se puede interpretar `q100%` como porcentaje de optimizaciones beneficiosas; la interfaz indica qué dimensión califica.

### C17 — Limitar el trabajo interno inútil

**Archivos:** módulo `runtime-budget`, scheduler de inference/teachers, colas y cachés.

**Interfaces:** `admit_work(kind, context, budget) -> WorkPermit | WorkDenial`; `cancel_epoch(epoch) -> CancellationReport`.

- [ ] Reproducir tormenta de propuestas idénticas, teacher bloqueado, cola llena, contextos que cambian rápido y presión del propio daemon.
- [ ] Limitar tamaño de colas, concurrencia, memoria y tiempo; cancelar trabajo obsoleto y reservar recursos para guards, journal y recovery.
- [ ] Evitar inferencias con el mismo contexto y ningún cambio relevante; muestreo adaptativo con techo de latencia para señales críticas, sin reducir vigilancia por debajo de su contrato.
- [ ] Ejecutar `./tools/apollo-check integration runtime-budget` y repetir el benchmark de overhead C05.
- [ ] Commit: `perf(runtime): bound inference queues and suspend redundant work`.

**Aceptación:** el backlog permanece acotado y el cumplimiento del presupuesto no depende de que el maestro responda.

### C18 — Dataset limpio y episodios independientes

**Archivos:** módulo `datasets`, manifiestos de dataset y reglas de retención.

**Interfaces:** `build_dataset(events, eligibility_policy, split_policy) -> DatasetManifest`.

- [ ] Probar rechazo convertido indebidamente en daño, censura convertida en cero, duplicación por horizonte, labels tardíos y filtración entre train/eval.
- [ ] Construir ejemplos con contexto, opciones viables, acción tomada, versión/procedencia y evaluación elegible. Conservar exclusiones con motivo.
- [ ] Separar entrenamiento/evaluación por bloques de sesiones, tiempo y escenarios; agrupar medidas correlacionadas. Registrar probabilidad de selección solo si existe y es conocida.
- [ ] Mantener históricos ambiguos en cuarentena analítica; no rellenar probabilidades ni resultados faltantes para hacer funcionar una evaluación contrafactual.
- [ ] Ejecutar `./tools/apollo-check unit datasets`; commit: `fix(learning): curate independent versioned training episodes`.

**Aceptación:** manifiesto reproducible, sin leakage de episodios y sin datos privados innecesarios; cada etiqueta se remonta a su protocolo/evaluación.

### C19 — Referencia determinista con abstención

**Archivos:** módulo `baseline`, perfil de referencia y tests de decisiones.

**Interfaces:** `baseline_propose(context) -> Proposal | Abstain`.

- [ ] Probar contexto normal sin necesidad de intervenir, capacidad ausente, señal crítica inválida, límite de presupuesto y escenario elegible validado.
- [ ] Implementar una política sencilla usando las guardas y acciones ya verificadas; para contextos sin evidencia, abstenerse. No seleccionar boost por defecto para cualquier problema.
- [ ] Medirla con C14 y registrar su costo/beneficio frente a no intervenir; fijarla como referencia versionada, no como supuesto ganador.
- [ ] Ejecutar `./tools/apollo-check unit baseline` y el protocolo de referencia.
- [ ] Commit: `feat(policy): add a measured deterministic baseline with abstention`.

**Aceptación:** el sistema sigue funcionando si el modelo está ausente; las acciones de referencia también obedecen journal, arbitraje y evaluación.

### C20 — Maestro con opciones viables e incertidumbre

**Archivos:** módulo `master`, interfaz de modelo, evaluaciones offline y matriz de compatibilidad.

**Interfaces:** `propose(context, deadline) -> Proposal | Abstain`; `compare_candidate(candidate, baseline, dataset) -> ModelReport`.

- [ ] Probar salida malformada, acción inventada, recurso no viable, timeout, OOD, incertidumbre alta, costo superior al beneficio esperado y contexto caducado.
- [ ] Adaptar primero el maestro existente al contrato. Validar salida, limitar inferencia y no confiar en una confianza autodeclarada sin calibración independiente.
- [ ] Comparar selección, abstención, daño, costo y calibración por tipo de tarea. No optimizar solo acierto de clasificación o MAE agregado.
- [ ] Evaluar un modelo distinto únicamente si, con datos/harness corregidos, persiste una brecha medible frente a la referencia. Dejar en un ADR por qué cambiar o conservar el actual.
- [ ] Ejecutar `./tools/apollo-check unit master` y `./tools/apollo-check bench master` sobre evaluación independiente.
- [ ] Commit: `feat(master): rank feasible actions with uncertainty and explicit abstention`.

**Aceptación:** OOD y soporte insuficiente provocan abstención/referencia permitida; el modelo no puede cambiar permisos, objetivos ni gates.

### C21 — Teachers como asesores acotados

**Archivos:** módulo `teachers`, adaptadores de cada teacher existente, inventario C00.

**Interfaces:** `advise(context, budget) -> Advice`; `merge_advice(advice, context) -> AdvisoryContext`.

- [ ] Probar teacher caído, respuestas contradictorias, salida tardía y teacher marcado `shadow` que intenta actuar.
- [ ] Eliminar autoridad de escritura del contrato de teachers; pasar recomendaciones al mismo maestro/árbitro con versión, caducidad y costo.
- [ ] Definir desacuerdo explícito; no votar promedios de scores no calibrados ni tratar señales correlacionadas como evidencias independientes.
- [ ] Conservar apagado individual y comparar aporte marginal de cada teacher. Un teacher sin beneficio demostrado permanece en sombra o desactivado.
- [ ] Ejecutar `./tools/apollo-check integration teachers`; commit: `refactor(teachers): route bounded advisory outputs through one arbiter`.

**Aceptación:** el fallo de un teacher no bloquea seguridad/recuperación; no aparece una nueva ruta de escritura fuera del broker.

### C22 — Primera migración de una familia de acciones

**Archivos:** módulo `migration`, routing Legacy/Unified real y flags nativos.

**Interfaces:** `route(action_kind, mode, ownership) -> ExecutionRoute`.

- [ ] Seleccionar una familia reversible y verificada en un proceso de prueba no crítico. No usar WindowServer como primera canary.
- [ ] Probar que activar la ruta nueva retira autoridad de la vieja para esa familia antes de emitir grants; fallo de handoff conserva observación y no dos escritores.
- [ ] Comparar decisiones en sombra sin ejecutar dos veces. Las propuestas no aplicadas no reciben beneficios reales inventados.
- [ ] Habilitar una canary explícita y limitada, con política fija y recuperación disponible; promociones automáticas siguen apagadas hasta C23.
- [ ] Ejecutar `./tools/apollo-check integration migration` y protocolo de esa familia.
- [ ] Commit: `refactor(runtime): migrate one action family to the unified executor`.

**Aceptación:** la familia seleccionada tiene un único escritor efectivo y un rollback probado; el resto conserva su comportamiento e inventario explícitos.

### C23 — Promoción separada y basada en evidencia

**Archivos:** módulo `promotion`, registro de modelos/políticas y política de activación.

**Interfaces:** `assess_promotion(candidate, evidence, policy) -> PromotionDecision`; `activate(decision, registry) -> ActivationResult`.

- [ ] Probar `ev0/0`, cobertura cero, MAE con una muestra, datos contaminados, múltiples comparaciones y promoción solicitada por el propio candidato.
- [ ] Exigir perfil/protocolo registrados antes del experimento, precisión suficiente para el efecto mínimo relevante, guardas por escenario y control de selección/secuencialidad declarado.
- [ ] No usar “no significativo” como prueba de no daño. Exigir que el intervalo del guardrail quede dentro del margen permitido según el diseño estadístico del protocolo.
- [ ] Implementar estados `REGISTERED/SHADOW/CANARY/ELIGIBLE/ACTIVE/REJECTED/ROLLED_BACK`; `promising` es solo anotación, no estado autorizante.
- [ ] Ejecutar `./tools/apollo-check unit promotion` y pruebas de activación con rollback.
- [ ] Commit: `feat(promotion): gate policy activation on independent validated evidence`.

**Aceptación:** un candidato con evidencia insuficiente queda en `HOLD`; la activación requiere decisión válida, versión exacta y autoridad independiente del modelo.

### C24 — Fallos, concurrencia e invariantes de punta a punta

**Archivos:** módulo/test suite `faults`, escenarios del runner nativo y CI.

**Interfaces:** `run_fault_scenario(scenario, seed) -> FaultReport`.

- [ ] Probar crash en cada transición de la sección 4, ACK perdido, disco lleno, grant viejo, PID reutilizado, reloj UTC alterado, reboot, suspensión y helper desconectado. Simular dos instancias del daemon, un helper antiguo que reaparece y solicitudes IPC pendientes: ninguna puede violar la exclusión.
- [ ] Añadir pruebas generativas de secuencias: nunca doble escritor, nunca restauración sobre identidad distinta, ningún efecto sin intención, ninguna promoción sin evidencia.
- [ ] Simular saturación y caída conjunta de modelo/teacher; el camino de protección y recovery debe conservar sus límites.
- [ ] Ejecutar `./tools/apollo-check faults recovery`, suites de concurrencia y `./tools/apollo-check all`; casos requeridos omitidos impiden release.
- [ ] Commit: `test(resilience): verify crash recovery and control-loop invariants`.

**Aceptación:** todo fallo termina en resultado verificable, recuperación pendiente visible o conflicto explícito, nunca éxito ficticio.

### C25 — Dashboard honesto y exportación completa

**Archivos:** módulo `dashboard`, proyecciones de métricas y comando de diagnóstico existente.

**Interfaces:** `render_summary(scoped_metrics, width) -> View`; `export_diagnostics(window, scope) -> DiagnosticBundle`.

- [ ] Crear snapshots de terminal estrecha/ancha, métricas ausentes, energía estimada, incidentes en recuperación, gold por criterio y canary sin evidencia.
- [ ] Mostrar objetivo, beneficio/incertidumbre, overhead, actuaciones verificadas, causas de rechazo/fallo y estado de recuperación antes que la lista de teachers.
- [ ] Unidades, ventana, denominador y antigüedad deben ser consultables sin truncamiento. Exportar JSON versionado y texto completo, con redacción de datos privados.
- [ ] `Saved` no medido se muestra “sin estimación válida”. CO₂ solo se deriva con energía/factor/origen/fecha explícitos; un cálculo estimado se etiqueta como tal.
- [ ] Ejecutar `./tools/apollo-check unit dashboard` y `./tools/apollo-check replay metrics`.
- [ ] Commit: `fix(dashboard): expose scoped outcomes and complete diagnostics`.

**Aceptación:** se puede responder qué hizo APOLLO, por qué, qué cambió, qué evidencia existe y cuánto costó sin interpretar abreviaturas opacas.

### C26 — Release progresivo y rollback verificado

**Archivos:** flags/config nativos, módulo `migration`, `docs/apollo/recovery/runbook.md`, automatización de release existente.

**Interfaces:** `advance_stage(evidence, stage_policy) -> StageDecision`; `rollback(reason) -> DrainReport`.

- [ ] Definir etapas `OBSERVE`, `SHADOW`, `LIMITED`, `EXPANDED` y `DEFAULT` con familias/procesos/perfiles permitidos; cubrir escenarios y evidencia, no solo horas transcurridas.
- [ ] Validar en cada etapa contratos, recovery, presupuesto C05 y criterio experimental C23. Daño fuera del margen detiene expansión y activa el drenaje seguro.
- [ ] Probar rollback de binario/config/modelo con schema compatible: primero detener admisión y reconciliar; solo después transferir autoridad o volver a ruta anterior.
- [ ] Guardar manifiesto reproducible de build, esquema, perfil, modelo, flags y evidencia que autorizó la etapa.
- [ ] Ejecutar `./tools/apollo-check integration release` y ensayo real de rollback en host de prueba.
- [ ] Commit: `feat(release): stage migration with verified drain and rollback`.

**Aceptación:** volver atrás no abandona efectos activos ni reactiva dos escritores; cada ampliación tiene evidencia específica de los escenarios que incorpora.

### C27 — Retirar bypasses y cerrar los hallazgos

**Archivos:** rutas antiguas identificadas por C00, inventario actualizado, registro de evidencia y runbook.

**Consume:** evidencia de C26. **Produce:** arquitectura única y cierre documentado H01–H19.

- [ ] Confirmar por trazas y búsqueda de llamadas que la ruta vieja no posee escrituras activas de las familias migradas; conservar compatibilidad de lectura del journal necesaria para recuperación.
- [ ] Retirar bypasses, contadores duplicados y flags transitorios solo después del período de observación definido por cobertura en C26.
- [ ] Cerrar cada hallazgo como `FIXED`, `EXPECTED_BEHAVIOR_DOCUMENTED` o `CAPABILITY_DISABLED_WITH_REASON`, con evidencia y test. Si queda `UNRESOLVED`, el programa no se declara completo.
- [ ] Ejecutar `./tools/apollo-check all`, los benchmarks exigidos por el perfil y el ensayo de rollback final; actualizar el runbook.
- [ ] Commit: `chore(apollo): retire bypass writers after validated migration`.

**Aceptación:** no hay autoridad oculta ni un resumen que declare terminado un hallazgo sin resolución sustentada.

## 9. Migración, flags y retrocompatibilidad

Flags lógicos propuestos; C00 los adapta al formato nativo y C22/C26 los implementan:

| Flag | Default inicial | Regla |
|---|---|---|
| `decision_mode` | `observe` | Valores `observe/shadow/limited/active`; estado independiente de disponibilidad del modelo |
| `unified_executor_enabled` | `false` | Activación por familia con handoff de autoridad probado |
| `automatic_promotion_enabled` | `false` | No habilitar antes de C23 y evidencia de release |
| `experimental_actions_enabled` | `false` | No anula guardas, capacidades ni permisos |
| `profile_id` | Sin perfil activo nuevo | Requerido para admitir actuaciones del nuevo camino |
| `active_policy_version` | Referencia validada | Identidad exacta y rollback disponible |
| `diagnostic_export_enabled` | Según política local | Exportación redactada, acotada y bajo solicitud explícita |

- Las migraciones de datos son aditivas antes de retirar escritores antiguos.
- El binario de rollback debe poder interpretar las intervenciones pendientes o el drenaje debe completarse antes de volver atrás. Probar esta condición; no asumirla.
- La ruta nueva aprende en sombra sin consumir beneficios inventados de acciones que no se ejecutaron.
- No borrar datos históricos para que cuadren tasas; etiquetarlos como legado y conservar su procedencia.
- Cambiar configuración/modelo invalida propuestas pendientes que dependen de la versión anterior.

## 10. Evidencia y criterios de release

El bundle de validación de cada etapa contiene:

1. Build y revisión de código, esquema, configuración y perfil completos con datos sensibles redactados.
2. Identificador de máquina/OS anonimizado y método de medición.
3. Suites ejecutadas, casos omitidos y causas; cero casos requeridos omitidos.
4. Dataset y protocolo versionados, seeds y orden de condiciones.
5. Beneficio por escenario con incertidumbre, censura y tamaño efectivo de muestra.
6. Guardrails de UX, estabilidad, audio/video y costo dentro del perfil.
7. Prueba de drenaje/rollback y estado final sin efectos propios abandonados.
8. Registro H01–H19 actualizado, incluyendo hipótesis descartadas.

**Gates no negociables:**

- No publicar porcentajes con denominador o ventana desconocidos.
- No promover con datos sin soporte, `ev0/0`, contextos fuera de distribución sin estrategia validada o censura que invalide la comparación.
- No declarar ahorro energético si el método solo mide una parte y omite el costo restante.
- No declarar “sin regresiones” porque una prueba de diferencia no resultó significativa; demostrar compatibilidad con márgenes definidos.
- No usar promedios globales para ocultar degradación de un escenario protegido.
- No activar una acción autónoma sin capacidad, identidad y recuperación verificadas.

**No fijar un número universal de muestras:** el tamaño requerido depende del ruido, correlación, efecto mínimo relevante y diseño del protocolo. El protocolo C14 debe dejarlo calculable y registrado antes del experimento, incluyendo reglas de parada y corrección de comparaciones cuando proceda.

## 11. Prioridad de ejecución y decisiones sobre el maestro

**Primer bloque de entrega: C00–C08.** Permite explicar los fallos, leer métricas correctas, conocer capacidades y medir costo. No necesita cambiar de modelo.

**Segundo bloque: C09–C17.** Da control exclusivo, ejecución recuperable, estabilidad, evidencia de beneficio y límites al costo propio. Es la base del harness robusto.

**Tercer bloque: C18–C23.** Corrige aprendizaje, establece referencia, adapta al maestro y habilita promoción independiente. La elección de un modelo más grande se decide aquí con una comparación, no por cantidad de componentes del panel.

**Cuarto bloque: C24–C27.** Prueba fallos, entrega diagnóstico claro, migra gradualmente y retira la arquitectura anterior solo después de demostrar estabilidad.

Estos bloques organizan un único plan; no obligan a instalar servicios nuevos ni a crear repositorios separados. La tabla de dependencias manda sobre el orden visual si se adelanta una tarea independiente.

Preguntas que C00/C05/C14 deben resolver mediante evidencia, sin bloquear la escritura de este plan:

- ¿Qué APIs y privilegios usa cada actuador actualmente?
- ¿Qué significan exactamente `rev`, `rec`, `Gold`, `MetaCal`, `S/H/AU` y sus ventanas?
- ¿El maestro toma decisiones de acción, arbitra propuestas o solo clasifica contexto?
- ¿Qué tarea perceptible del usuario se optimiza y cuál es su métrica primaria?
- ¿Qué presupuesto de costo y margen de regresión puede sostener el dispositivo objetivo?

## 12. Referencias técnicas y límites de interpretación

- [Panel original aportado por el usuario](</Users/edcrtz/.codex/attachments/8d941764-b587-4be7-aed1-8e8460eb45fd/Texto pegado.txt>). Fuente de H01–H19; copiarlo al repo de APOLLO en C00 para que el plan no dependa de la ruta de esta máquina.
- [Apple: Optimize for Apple Silicon with performance and efficiency cores](https://developer.apple.com/news/?id=vk3m204o). El SO decide colocación y QoS aporta intención; verificar capacidades por versión y distinguir preferencias de efectos medidos.
- [Google SRE: Monitoring Distributed Systems](https://sre.google/sre-book/monitoring-distributed-systems/). Fundamento para separar síntomas/causas, exponer métricas interpretables y mantener observabilidad comprensible.
- [Dudík, Langford y Li: Doubly Robust Policy Evaluation and Learning](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/02/double_robust.pdf). Referencia para evaluación con decisiones históricas sesgadas. No convierte por sí sola un optimizador temporal en un bandit independiente; exige revisar soporte, probabilidades, dependencia y supuestos. La validación inicial de este plan prioriza experimentos controlados.

## 13. Checklist de revisión del documento y entrega

- [x] H01–H19 tienen tareas, evidencia de cierre y criterios de aceptación.
- [x] La arquitectura diferencia propuesta, permiso, aplicación, observación y beneficio.
- [x] Existen commits explícitos para journal, incertidumbre, recuperación, identidad, concurrencia y autoridad única.
- [x] Se incluye prueba de costo propio, objetivos del usuario y beneficio neto.
- [x] Maestro, teachers, calidad, dataset y promoción tienen responsabilidades separadas.
- [x] El plan declara qué rutas/comandos son nuevos y cuáles requieren el mapeo del repo real.
- [x] No se afirma que el código de APOLLO haya sido auditado, modificado o probado.
- [x] No se crean commits reales ni se cambia el sistema operativo al generar este archivo.
- [ ] C00 ejecutado en el repositorio real y mapeo validado antes de iniciar cambios funcionales.
- [ ] C01–C27 implementados, verificados y revisados con su evidencia de cierre.

**Resultado final exigido:** APOLLO puede demostrar cuándo conviene intervenir, ejecutar solo lo autorizado, explicar el resultado y recuperar su estado. Cuando no tiene evidencia suficiente, lo comunica y conserva una operación estable.
