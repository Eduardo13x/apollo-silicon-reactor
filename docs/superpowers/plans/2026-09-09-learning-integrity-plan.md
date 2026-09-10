# Apollo Learning Integrity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans. Aplicar el protocolo scenario-first de AGENTS.md, una sola via Cargo y una revision adversarial conjunta; no abrir rondas de estilo.

**Goal:** Cerrar los defectos reproducidos de Markov/Lab/Survival sin aumentar autoridad artificial ni costo del loop.

**Architecture:** Historia y permisos son dominios distintos. El inventario de episodios alimenta al scheduler antes de recibir permisos; workers devuelven resultados tipados y verificables. Observaciones, actuaciones y Gold tienen escrituras separadas; los actuadores y Continuity actuales conservan el control.

**Tech Stack:** Rust, serde, canales std acotados, ValueScheduler, DecisionLedger, pruebas Cargo existentes. Sin dependencias de runtime nuevas.

**Spec:** [Especificacion y hallazgos](../specs/2026-09-09-learning-integrity-spec.md).

## Global Constraints

- Base de auditoria `77a7faf73d3d`; volver a comprobar HEAD/dirty antes de ejecutar. No reset ni sustitucion del trabajo de terceros.
- Este archivo NO registra commits hechos. Los nueve mensajes siguientes son commits PROPUESTOS, sin hashes inventados.
- Historial <=64 episodios, <=256 frames/episodio, <=128 decisiones/episodio; <=32 estrategias y <=2 MiB persistidos.
- Simulacion <=32 candidatos, beam=8, horizonte=4, <=1 s desde dispatch, resultados <=2 revisiones.
- Markov <=100 origenes, <=30 destinos/origen, <=12 contextos por transicion, <=32 late followers/60 s.
- Canary 1% de oportunidades Markov admitidas, uno/familia, dos globales, horizonte 240 ciclos; no auto-bursts.
- Opt-in, Nominal, presion fresca <0.55, termica nominal, identidad, privacidad y presupuesto siguen obligatorios.
- No nuevos actuadores, no bypass de Continuity, no credito AIS por simulaciones, no borrado de aprendizaje.
- Gate: p95 <75 ms y <10% de regresion; recepcion p95 <1 ms; incremento idle CPU <0.5 puntos de un core, RSS <32 MiB. Conservar tambien presupuestos existentes mas estrictos.
- El usuario pidio revision y plan: NO ejecutar este plan ni desplegar como parte de la auditoria.

## Orden y propiedad

```text
C1 -> C2 -----------+----> C8 -> C9
C3 -> C4 -> C6 ----+
C5 -------> C6 ----+
C7 ---------------+
```

Puede investigarse Survival y Markov en paralelo, con archivos disjuntos.
Un solo integrador edita main.rs, types.rs, dashboard.rs y configuracion de deploy.
C2 no debe permitir activar trabajo hasta que C1 preserve procedencia; C6 depende
de C3/C4/C5. No desplegar commits intermedios que mezclen schema nuevo y consumidores viejos.
Cada commit incluye sus tests y contratos, no commits separados para tapar cada error de compilacion.

## Preparacion reproducible

- [ ] Registrar `git status --short --branch`, `git rev-parse HEAD`, version de rustc y manifest del artefacto.
- [ ] Capturar status de produccion sin PID/nombres privados innecesarios. No cambiar canary ni Continuity para la prueba.
- [ ] Confirmar los 69 tests de la auditoria y trasladar los siete contraejemplos a fixtures permanentes del crate correspondiente.
- [ ] Congelar la matriz de la spec antes de source edits; repartir los archivos solo una vez.

Comandos de tests de engine (la feature adaptive-multicore pertenece al paquete raiz, no al engine):

```bash
source scripts/hardware-build-profile.sh
cargo test --offline -p apollo-engine --test survival_evolution_contract --test protection_contract
```

Tests del daemon si se toca su integracion:

```bash
source scripts/hardware-build-profile.sh
cargo test --bin apollo-optimizerd "${APOLLO_CARGO_FEATURE_ARGS[@]}" survival_evolution_tick
```

No correr Cargo desde agentes ni duplicar builds con otro target-dir.

## C1. Inventario historico y procedencia de trabajos

**Commit:** `fix(survival): restore schedulable backlog with versioned historical provenance`

**Archivos:** engine/survival_evolution.rs, daemon/survival_evolution_tick.rs,
engine/tests/survival_evolution_contract.rs. En este plan engine/ significa
`crates/apollo-engine/src/engine/`; daemon/ significa `src/bin/apollo-optimizerd/`.
Los tests indicados como engine/tests/ viven en `crates/apollo-engine/tests/`.

**Interfaces:** evolucionar SurvivalJobKey de la spec; conservar
`pending_simulation_episode_id(&self) -> Option<u64>` como consulta del INVENTARIO
elegible, no solo del Option seleccionado. Proponer
`refresh_pending(&mut self) -> Option<u64>` para seleccionar en eventos de inventario.
`take_simulation_request` conserva su entrada WorldStateSnapshot fresca. Archival
origin se valida al restaurar/construir el episodio, no se finge epoca del nuevo daemon.

- [ ] Tests rojos: restore local -> pending visible sin take; close N/permit N+20
  permitido; permiso realmente obsoleto rechazado; legacy/foreign/censored descriptivos.
- [ ] Agregar simulator_version/content_digest y procesamiento versionado con default
  seguro; hash del contenido canonico, no del timestamp de dispatch.
- [ ] Seleccionar al restaurar/cerrar/resolver/cancelar. Terminar uno deja visible el
  siguiente sin exigir otra crisis. Un NoCandidate no entra en loop de reintento.
- [ ] Validar advice contra su episodio; no comparar revision historica con current.
  Conservar masks de disponibilidad coherentes y procedencia Bronze.
- [ ] Mantener un seleccionado y un in-flight; deduplicar episodio+version+digest.
- [ ] Ejecutar survival_evolution_contract, revisar limites y registrar C1.

Contrato de prueba que el codigo anterior falla:

```rust
let archived = engine.persisted_state_for(origin, world.identity.capability_revision);
let restored = SurvivalEvolutionEngine::from_persisted_for_context(
    archived, origin, world.identity.capability_revision, 1).unwrap();
assert!(restored.pending_simulation_episode_id().is_some());
```

Cambiar el test que rechaza una cicatriz por 20 revisiones: el rechazo debe ser
del PERMISO con identidad vieja, no del archivo historico bajo permiso nuevo.

## C2. Vida completa del worker y resultado acotado

**Commit:** `fix(survival): fence worker completions and remove search from receive path`

**Archivos:** engine/survival_evolution.rs, daemon/survival_evolution_tick.rs,
daemon/value_scheduler_tick.rs, engine/tests/survival_evolution_contract.rs.

**Interfaces:** WorkerResult agrega key y tiempos reales submitted/started/finished;
el runtime agrega received. Cambiar la aceptacion booleana por:

```rust
enum SimulationAcceptance {
    StrategyAccepted,
    NoCandidateAccepted,
    Rejected(SimulationRejectReason),
}
enum SimulationRejectReason {
    Key, Origin, Identity, Age, Deadline, Cancelled, Catalog, Shape, NonFinite,
}
```

El resultado interno validado se construye solo en el worker; engine recibe key,
finished_mono_ms y current world. El runtime no serializa este token como autoridad.

- [ ] Tests rojos con reloj inyectado: worker acaba en 20 ms, loop recibe a 1500 ms
  en revision+1; acepta. Acaba a 1001 ms; rechaza. Revision+3; rechaza por edad.
- [ ] Probar job A cancelado, B en vuelo, resultado A llega primero: B conserva permiso.
  Luego B llega con mailbox previamente ocupado: no queda colgado ni se pierde sin ACK.
- [ ] Revisar generation token antes de empezar, entre beam layers y entre ablaciones;
  cubrir presion/sleep/pause/capabilities y muerte del worker.
- [ ] Comparar key antes de tomar permiso tanto en runtime como engine. Registrar
  queue/run/receive por separado y no cobrar espera del loop como trabajo del worker.
- [ ] Eliminar simulate_request del receptor. Validacion main O(H*C), <=128 checks, de catalogo,
  datos finitos, key, rangos, masks y tiempos. Prueba/validacion del search fuera del loop.
- [ ] NoCandidateAccepted completa el permiso sin estrategia, no se cuenta stale.
- [ ] Ejecutar tests Survival + daemon runtime; registrar C2.

Secuencia determinista de aceptacion:

```text
submitted=30002; started=30005; finished=30025; received=31502
deadline=31002; revision dispatch=9; receive=10
=> run=20ms, queue=3ms, receive_delay=1477ms, accepted
```

## C3. Separacion real de evidencia y migracion schema 3

**Commit:** `fix(markov): separate forecast evidence from applied-action calibration`

**Archivos:** engine/focus_markov.rs, daemon/daemon_markov_tick.rs;
crear engine/markov_forecast.rs y exportarlo en engine/mod.rs solo para el resolver
puro de predicciones; engine/tests/markov_learning_contract.rs nuevo.

**Interfaces:** `ForecastOutcome` de la spec y un `ForecastId(u64)` local.
`record_forecast_outcome(id, outcome, observed_delay_secs)` actualiza SOLO destino/timing.
`record_applied_outcome(decision_id, receipt, utility)` exige receipt aplicado;
los tipos de receipt/utility son los existentes del Ledger, no una copia nueva.
Deduplicar terminales con capacidad 128, igual a los limites existentes de exploracion.

- [ ] Fixture schema=2 REAL con 500 trials/hits -> Probe; cuentas archivadas iguales;
  cargar schema3 otra vez no duplica historial. Corrupto/NaN/oversize fail-closed.
- [ ] Remover TODOS los callers pasivos del metodo de calibracion de actuaciones.
- [ ] Resolver timeout -> LatePending -> Late/WrongTarget/Censored una sola vez,
  comprobando vencimiento antes de target; procesar late todos los ciclos.
- [ ] Lease vacia/NoOp/fallida nunca sube trials de efecto. Mantener su receipt para
  diagnostico y liberar reservation/lease sin permitir duplicar accion.
- [ ] Quarantine solo cambia por evidencia aplicada; 1000 misses pasivos, incluidos
  los de despues de expiry, no la vuelven a extender. Fallo real de Probe si.
- [ ] Tests engine markov_learning_contract y daemon_markov_tick; registrar C3.

Prueba de autoridad:

```text
input: 100 observaciones pasivas, 0 receipts Applied
expected: destination_trials puede cambiar; applied_trials=0; Probe; Gold=0
input: receipt Applied unico + resultado atribuible
expected: applied_trials=1; replay del mismo DecisionId no suma otra muestra
```

## C4. Recencia y probabilidad dentro de la lease real

**Commit:** `feat(markov): weight recent transitions and gate the final lease horizon`

**Archivos:** engine/focus_markov.rs, daemon/daemon_markov_tick.rs,
engine/tests/markov_learning_contract.rs, engine/types.rs (integrador).

**Interfaces:** un metodo interno de probabilidad comun para predict/predict_top_n;
`MarkovLeaseForecast { ttl_secs: f64, confidence_within_ttl: f64 }` producido una vez
despues de clamps y consumido por admision, canary y construccion de lease.

- [ ] Rojo: 1000 historicos Editor->Terminal + 48 recientes Editor->Browser eligen
  Browser; counts historicos siguen intactos. Control: solo ticks no cambian pesos.
- [ ] Aplicar decay `2^(-1/32)` en destinos del origen al observar transicion; prior
  historico total <=4; eviccion <=100x30, orden de empates determinista.
- [ ] Calcular TTL final incluida cota 12 s ANTES de gates y MatchKey. Reusar
  `confidence_within(elapsed, ttl_final)` con floor vigente, no solo publicarlo.
- [ ] Caso probabilidad destino 0.9 pero dentro TTL=0.2: no elegible. Caso 0.8 en
  TTL valido: puede seguir, sujeto a todos los otros gates; no garantiza actuacion.
- [ ] Comparar scalar/top_n, migration y habitos cambiantes; ejecutar tests y C4.

## C5. Intencion durable, familias y activacion explicita

**Commit:** `fix(canary): persist bounded family policy and surface durability errors`

**Archivos:** engine/canary_intent.rs, engine/micro_canary.rs,
engine/daemon_helpers.rs, daemon/socket_handler.rs, daemon/main.rs,
engine/types.rs, engine/tests/protection_contract.rs. Adaptar el CLI existente
solo para mostrar exito/error durable, sin una segunda via de administracion.

**Interfaces:** `CanaryPolicy { schema_version, revision, intent, enabled_families }`;
`load_policy` devuelve valor+load_status (missing/valid/invalid/read_error).
`store_policy` devuelve Result y usa writer atomico existente. Estado en memoria
es la unica fuente del hot loop; `canary_enabled` se conserva compatible.

- [ ] Tests de On/Off tras restart, Unset, legacy, schema desconocido, write denied,
  temporal ocupado y rename fallido. On fallido no activa; Off fallido detiene pero
  devuelve error de durabilidad. Dos llamadas concurrentes conservan el ultimo orden.
- [ ] Guardar policy <=4 KiB/0600; no bursts persistidos; default Markov-only en esta
  entrega. Off prevalece siempre. Familias no reconocidas invalidan policy.
- [ ] Quitar read_to_string de main dentro del lock de metricas. RPC publica revision
  y estado tras una actualizacion confirmada; invalid config no queda como On.
- [ ] No interpretar habilitado como opt-in ni como gate listo. Declarar por separado
  configurado, efectivo y blocker. No tocar archivos de produccion en este commit.
- [ ] Ejecutar canary/persistence/protection tests y C5.

## C6. Un solo tratamiento y par verdaderamente comparable

**Commit:** `fix(lab): bind causal pairs to exact policy horizon and applied receipts`

**Archivos:** engine/micro_canary.rs, engine/microexperiment_lab.rs,
daemon/daemon_markov_tick.rs, daemon/microexperiment_tick.rs;
crear engine/tests/markov_canary_end_to_end.rs.

**Interfaces:** `PairMatchKey` de la spec; complementary-arm lookup exige igualdad
total, canonical key y experimento aun vigente. Correlation y DecisionId existentes
atraviesan asignacion -> actuador -> receipt -> ventana -> cierre -> consumidor Gold.

- [ ] Convertir probe policy=1/policy=2 en test rojo; repetir cambiando horizonte,
  action_class, variante, sesion/capabilities. Ninguno reclama el complemento viejo.
- [ ] Igual key en oportunidad distinta entrega complemento; misma oportunidad no
  puede abrir ambos brazos. No-op/identity stale/contaminacion quedan censurados.
- [ ] Validar cache-only mediante receipt real: QoS/jetsam/unfreeze u otra mutacion
  extra excluyen ese tratamiento. No basta inspeccionar el nombre de la propuesta.
- [ ] Replay determinista con seed de test y oportunidades admitidas: cerrar ocho
  pares Markov locales comparables pasando el consumidor real del Lab. No llamar
  directamente a un incrementador de contadores ni usar bursts en produccion.
- [ ] Contrapruebas: ocho QoS, ocho Natural, duplicates y ganancias negativas no
  agregan credito positivo Markov/AIS. Todas las protecciones siguen negando ofertas.
- [ ] Contabilizar candidatos/admitidos/sampled/paired/Gold por separado; ejecutar C6.

```text
gate admitido -> MatchKey -> correlacion -> control/treatment
-> receipt -> horizonte final comun -> terminal Ledger -> par
-> validate_markov_family -> evidencia Gold local -> posible credito positivo
```

## C7. Semantica segura de medios

**Commit:** `fix(continuity): distinguish verified quiet from unknown media evidence`

**Archivos:** engine/continuity.rs, engine/coreaudio_active.rs,
daemon/main.rs, engine/types.rs, engine/tests/continuity_guardian_contract.rs.
El adaptador context existente se modifica solo si necesita transportar frescura
numerica que ya obtiene; no permiso para capturar audio ni introducir API privada.

**Interfaces:** `MediaEvidence { Active, Quiet, Unknown }` con source/freshness;
Continuity consume una sola decision del snapshot, no booleanos sin procedencia.

- [ ] Tabla antes de codigo: HAL open + coreaudiod 0.4% + root sin probe => Unknown,
  no Quiet; llamada/playback positivo => Active; todos sensores obsoletos => Unknown.
- [ ] Definir Quiet solo para fuentes con contrato de silencio verificado; si el
  adaptador no puede probarlo, declararlo Unknown y conservar proteccion.
- [ ] Tests de 30 s de histeresis, reentrada inmediata, stream/call/game/build,
  USB/Bluetooth y permisos; cero purge/freeze/throttle durante Active/Unknown sensible.
- [ ] Probar estas reglas sin carga destructiva. Separar prueba sintetica de la
  evidencia real por dispositivo antes de declarar la regresion de medios cerrada.
- [ ] Ejecutar continuity_guardian_contract y C7. No usar esta tarea para desbloquear
  artificialmente learning en una sesion con medios.

## C8. Costo acotado, persistencia y dashboard

**Commit:** `perf(learning): coalesce checkpoints and publish honest lifecycle costs`

**Archivos:** engine/daemon_helpers.rs, engine/survival_evolution.rs,
daemon/survival_evolution_tick.rs, daemon/main.rs, engine/types.rs,
src/bin/apollo-optimizerctl/dashboard.rs y tests de esos modulos.

**Interfaces:** writer `try_reserve_checkpoint()` devuelve una reserva RAII o None
antes de clonar estado; `CheckpointAck { revision, durable, error }` confirma fin.
Revision durable no avanza en enqueue. Contadores de aceptacion usan los enums C2.

- [ ] Test writer ocupado: cero compactaciones/serializaciones en el productor;
  despues de liberar slot se guarda la revision mas nueva. Fallo conserva dirty.
- [ ] Mover compactacion/JSON al worker utility. Coalescer checkpoints ordinarios a
  una ventana sana de 10 s; eventos terminales guardan dirty de inmediato y usan
  primera ventana admitida. Receipts de seguridad no se retrasan por esta politica.
- [ ] Si benchmarks lo justifican, cachear score por secuencia y top-8 determinista;
  comparar ganador, empates, masks y NoCandidate con oracle actual en matriz completa.
  No cambiar la funcion de utilidad para ganar un benchmark.
- [ ] Publicar run/queue/receive/validation, pending/inflight, finished/accepted/no-
  candidate/rejected-reason, durable revision, canary config/effective/familias y
  Markov destino/timing/aplicado. Legacy fields permanecen serializables.
- [ ] Dashboard consume campos nuevos: snapshot tests de pending, NoCandidate, stale,
  policy off, write failure y confidence del TTL final; textos no truncados ambiguos.
- [ ] Medir idle/pressure/max-backlog, ejecutar tests, fmt/diff, registrar C8.

## C9. Integracion, release portable y evidencia de campo

**Commit:** `test(learning): enforce lifecycle regressions and portable release evidence`

**Archivos:** tests de integracion de engine y daemon, scripts de verificacion
existentes si necesitan leer los campos nuevos, documentos de pruebas en docs/reviews/.
No modificar umbrales de produccion para conseguir tests verdes.

- [ ] Revision adversarial unica conjunta contra R1-R12; arreglar hallazgos en un lote.
  Verificar que cada funcion nueva tiene caller y consumidor real; los string tests
  no sustituyen el replay de scheduler/runtime/ledger.
- [ ] Una integracion completa `./scripts/pipeline.sh --skip-deploy`, mas fmt/diff
  check. Confirmar tests JS si se modifico el protocolo del agente (no se presupone).
- [ ] Un build portable oficial para Apple Silicon; verificar hash, manifest, features,
  QoS/runtime profile. Matriz sintetica 8/16/32 GiB no reemplaza prueba real M1 y M4.
- [ ] Preparar backup de formatos anteriores y prueba de lectura del rollback. Migrar
  solo este dominio; NARS/WM/medallones no se reinician. Registrar C9 con evidencia real.
- [ ] En fase de deploy aprobada, mostrar el comando exacto y usar el deployer
  existente sin segundo build. Inicializar Markov-only solo si Unset; mantener Off.
- [ ] Verificar launchd/socket/context-agent/version fresca, ningun receipt huerfano,
  purges no autorizados=0, fallos de rollback=0 y ausencia de actuacion insegura.
- [ ] Observar >=1000 ciclos de produccion y guardar agregados numericos por regimen
  comparable. Capturar tambien baseline antes de deploy, no deducirlo del AIS.
- [ ] Una cicatriz local compatible debe terminar durante una ventana elegible.
  Ocho pares causales reales solo se completan con oportunidades naturales; ausencia
  de oportunidades deja esa aceptacion pendiente, nunca invita a relajar gates.

Checklist final de trazabilidad:

| Hallazgo | Commit responsable | Evidencia de cierre |
|---|---|---|
| R1, R2, R3 | C1 | restore -> scheduler -> worker; N+20; consejo historico |
| R4 | C2 | reloj controlado, cancel ACK, recepcion sin search |
| R5, R6 | C3 | schema2 real, passive != applied, NoOp censurado |
| R7, R8 | C4 | 1000/48, TTL final usado para decidir |
| R10 | C5 | policy durable, familia restringida, off persistido |
| R9 | C6 | MatchKey estricta, ocho pares por consumidor real |
| R12 | C7 | Unknown != Quiet, matriz de medios y validacion fisica |
| R11 | C8 | backpressure antes de clonar, ACK, dashboard y benchmarks |
| Todo | C9 | suite, artefacto portable, 1000 ciclos y limites satisfechos |

## Criterio de sostenibilidad

Un solo propietario por estado y por efecto. Cada trabajo tiene inicio, fin,
cancelacion y error visibles. Ningun contador equivale automaticamente a utilidad.
Limites de memoria/CPU se prueban con el inventario lleno, no con fixtures vacios.
No se agregan modelos ni servicios en estos commits: se hace util y medible lo que
ya existe. La optimizacion algoritmica no altera prioridades ni autoridad.
