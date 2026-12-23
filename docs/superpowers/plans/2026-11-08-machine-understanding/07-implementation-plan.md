# Apollo Machine Understanding Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox syntax for tracking. This document is a plan, not approval to implement or deploy.

**Goal:** Integrar comprension estructural, temporal, contextual y propia del equipo, con autoexpansion verificable, dentro del Core actual.

**Architecture:** Un runtime sin actuadores mantiene un grafo y snapshots tipados, alimenta al Unified Core y expone consultas al Companion. La investigacion corre por el scheduler existente y las promociones por generaciones RSI, sin crear otra autoridad sistemica.

**Tech Stack:** Rust del workspace existente, serde versionado, colecciones acotadas, IPC local y adaptadores macOS actuales; Node/Python solo para contratos y herramientas existentes. Sin nueva dependencia de LLM o servicio remoto.

**Spec:** [02-architecture.md](02-architecture.md), [03-contracts.md](03-contracts.md), [04-perception-and-privacy.md](04-perception-and-privacy.md), [05-understanding-and-expansion.md](05-understanding-and-expansion.md), [06-efficiency-and-state.md](06-efficiency-and-state.md).

## Global Constraints

- Una sola autoridad de decision sistemica: el Unified Core existente con sus gates.
- No se reinicia aprendizaje, no se inflan AIS/Gold y no se reactivan gates deliberadamente cerrados.
- Contenido personal y modificacion de codigo permanecen off por defecto.
- No se desactiva SIP, no se parchea el kernel y no se instalan kexts.
- RSS incremental: `min(64 MiB, max(16 MiB, RAM_fisica / 256))`, limitado ademas por Continuity y disponibilidad fresca.
- Nodos 2,048; relaciones 8,192 y <=16 salientes/nodo; hechos 8,192; descriptores 128; episodios 256; carencias 32; candidatos 8; activos 16.
- Una investigacion en ejecucion y una pendiente latest-wins. DAG <=16 operaciones y <=8 entradas.
- Ciclo total p95 <75 ms y regresion <=10%; ingreso/proyeccion adicionales p95 <0.5 ms y p99 <1 ms.
- No deploy/restart/config de produccion sin mostrar comando y obtener aprobacion explicita.
- Preservar todo cambio del CURRENT tree; commits selectivos, sin `git add .`, reset ni limpieza de target.

## Review Focus

1. Una revision de contexto nunca debe confundirse con `CapabilityGraph.revision`; probar en T2/T4.
2. Una observacion duplicada, proxy o simulada no obtiene autoridad por cruzar otro motor; probar T2/T5/T8.
3. Revocar contenido debe invalidar tambien modelos/candidatos derivados; probar T11.
4. Un resultado viejo o permiso agotado no completa un trabajo nuevo; probar T6/T7.
5. El Core debe seguir operando si falta toda la capa nueva; probar T4/T9 y corte A/B.

## Estructura y propiedad

Directorio nuevo: `crates/apollo-engine/src/engine/machine_understanding/`.

| Archivo propuesto | Responsabilidad |
|---|---|
| `mod.rs`, `types.rs`, `registry.rs` | Contratos, schemas, descriptores y API |
| `ingest.rs` | Validacion, reloj, secuencia, frescura y permisos |
| `graph.rs` | Entidades, aristas, indices y vencimiento |
| `episodes.rs` | Memoria normal y adversa resumida |
| `self_model.rs` | Costo, facultades, receipts y limites propios |
| `query.rs` | Consultas y claims con soporte |
| `expansion.rs` | Carencias, DAG y ciclo de candidatos |
| `evaluation.rs` | Holdout, costo y promocion de representaciones |
| `persistence.rs` | Checkpoints y recuperacion |
| `runtime.rs` | Propietario unico de esas piezas y proyeccion |

Integracion daemon nueva: `src/bin/apollo-optimizerd/machine_understanding_tick.rs`. Cambios en `main.rs` limitados a construir, llamar y transferir resultados; no anadir otra seccion monolitica de razonamiento.

Los expertos existentes no se mueven de archivo. No crear un binario nuevo para este runtime. `assistant_api.rs` consulta al propietario mediante vista publicada; no duplica el estado tecnico.

## Verificacion comun de tareas

Ejecutar Cargo con `scripts/hardware-build-profile.sh`, su lock y el runner Darwin existente cuando aplique. Una sola via Cargo; agentes revisores no compilan. Los comandos siguientes indican seleccion exacta de tests, no autorizan compilaciones paralelas ni omitir el perfil.

Patron de shell para una invocacion enfocada:

```bash
(
  source scripts/hardware-build-profile.sh
  apollo_acquire_build_lock
  trap apollo_release_build_lock EXIT
  cargo test -p apollo-engine --test machine_understanding_contract
)
```

Sustituir solo el comando Cargo por el de la tarea. Para binarios root, usar `"${APOLLO_CARGO_FEATURE_ARGS[@]}"`. No mantener el lock al lanzar `build-release.sh`, que obtiene el suyo.

Cada tarea: escenarios congelados -> prueba RED -> implementacion coherente -> prueba GREEN -> diff/revision -> commit selectivo. Ejecutar las suites amplias por corte desplegable, no despues de cada pequeno cambio.

## T0. Baseline y cobertura real

**Files:** crear `scripts/analysis/understanding_baseline.py`, `scripts/analysis/tests/test_understanding_baseline.py` y fixtures sinteticos; documentar contrato/progreso en `.superpowers/sdd/2026-11-08-machine-understanding/`.

**Interfaces:** `build_baseline(metrics: dict, inventory: dict) -> dict`; salida versionada con build/hash, origen, timestamps, calidad y disponibilidad por dominio, costo y limites actuales. Solo lee archivos expresamente entregados o metricas ya autorizadas.

- [ ] RED: `test_missing_source_is_unknown_not_zero`, `test_compiled_sensor_without_heartbeat_is_not_verified`, `test_baseline_rejects_mixed_epochs`; fixtures sin contenido personal.
- [ ] Ejecutar `python3 -m unittest discover -s scripts/analysis/tests -p test_understanding_baseline.py`; comprobar fallos del contrato nuevo.
- [ ] Implementar captura de baseline reproducible, inventario productor/consumidor y manifest del CURRENT tree; congelar escenarios de [08-verification-and-release.md](08-verification-and-release.md).
- [ ] Repetir pruebas; guardar un reporte sintetico y dejar explicito que baseline vivo requiere lectura autorizada y ventana suficiente.
- [ ] Commit propuesto: `test(understanding): freeze coverage and self-cost baseline`.

## T1. Contratos y registro tipado

**Files:** crear `machine_understanding/{mod,types,registry}.rs`, modificar `engine/mod.rs`; crear `crates/apollo-engine/tests/machine_understanding_contract.rs`.

**Interfaces:** tipos de [03-contracts.md](03-contracts.md), `FactRegistry::register(FactDescriptor) -> Result<DescriptorId, UnderstandingError>` y `FactRegistry::validate(&MachineFact) -> Result<(), UnderstandingError>`. Definir `DomainId`, `RelationKind`, `ScenarioId`, `ClaimId`, origen y configuracion como enums/newtypes versionados, no strings de ejecucion.

- [ ] RED: `units_reject_fraction_percent_confusion`, `unavailable_requires_no_value`, `oversized_descriptors_fail_before_allocation`, `duplicate_id_cannot_change_semantics`, `nan_and_clock_overflow_are_rejected`.
- [ ] Ejecutar `cargo test -p apollo-engine --test machine_understanding_contract`; registrar fallos concretos.
- [ ] Implementar constructores y deserializacion acotada; mantener separados IDs de capacidades, Experience y hechos.
- [ ] Repetir suite; fixtures de schema antiguo, futuro y malformed deben conservar sus terminales.
- [ ] Commit: `feat(understanding): add versioned facts and descriptor registry`.

## T2. Ingreso y adaptadores sobre las fuentes existentes

**Files:** crear `machine_understanding/ingest.rs`, `src/bin/apollo-optimizerd/machine_understanding_tick.rs`; modificar `event_mesh.rs`, `value_scheduler_tick.rs` solo para handoff necesario y `main.rs` para modulo; crear `machine_understanding_ingest.rs` en tests de engine y contrato daemon en `tests/machine_understanding_daemon_contract.rs`.

**Interfaces:** `MachineFactIngress::ingest(fact, current: UnderstandingIdentity, now_ns: u64) -> IngestDisposition`; adaptadores `facts_from_snapshot(&WorldStateSnapshot, &CapabilityGraph) -> BoundedFactBatch`. `BoundedFactBatch` <=32 hechos; no nuevo escaneo de procesos.

- [ ] RED: `duplicate_snapshot_adds_no_evidence`, `source_restart_resets_only_its_sequence`, `context_revision_does_not_rewrite_capabilities`, `stale_sample_keeps_original_time`, `denied_source_never_becomes_healthy`.
- [ ] Ejecutar suites `machine_understanding_ingest` y `machine_understanding_daemon_contract` en una via serial.
- [ ] Alimentar fuentes tecnicas ya existentes; extender Event Mesh de forma versionada solo si el handoff no cabe, sin duplicar sus eventos ni mezclar clocks relativos/host.
- [ ] Confirmar GREEN, overflow, dropped events y cadena productor -> consumidor; no marcar dominios meramente declarados como verificados.
- [ ] Commit: `feat(understanding): normalize authorized system observations`.

## T3. Grafo, episodios y almacenamiento

**Files:** crear `machine_understanding/{graph,episodes,persistence}.rs`; tests `machine_understanding_graph.rs`, `machine_understanding_restore.rs`.

**Interfaces:** `MachineGraph::apply(&MachineFact) -> GraphDisposition`, `EpisodeStore::advance(&UnderstandingCycleInput) -> EpisodeUpdate`, `UnderstandingStore::{load,save_atomic}` con origen/config y tipos acotados. Los endpoints de almacenamiento no consultan sensores.

- [ ] RED: `coactivity_is_not_dependency`, `recycled_pid_is_not_same_entity`, `ordinary_revision_keeps_history`, `caps_bound_graph_and_serialized_bytes`, `restart_drops_live_tokens`, `corrupt_component_does_not_reset_other_learning`.
- [ ] Ejecutar ambos targets; verificar fallos antes de implementar.
- [ ] Implementar indices locales, expiracion por cuotas, episodios normales/adversos, single writer y migracion independiente. Incluir revocacion por linaje desde ahora aunque contenido siga off.
- [ ] GREEN; probar kill entre staging/rename/manifiesto y fixture portable sin autoridad viva.
- [ ] Commit: `feat(understanding): retain bounded machine graph and episodes`.

## T4. Integracion en el unico Core, automodelo y consultas

**Files:** crear `machine_understanding/{runtime,self_model,query}.rs`; modificar `unified_cognitive_state.rs`, `cognitive_runtime.rs`, `assistant_api.rs`, `protocol.rs`, daemon tick y llamadas en `main.rs`; tests `machine_understanding_core.rs`, `machine_understanding_queries.rs` y contrato daemon.

**Interfaces:** runtime/API de [03-contracts.md](03-contracts.md), `UnderstandingProjection::from_snapshot(...)`, `answer(query, snapshot) -> UnderstandingAnswer`; anadir region opcional compatible, no cambiar el significado de slots previos. Assistant recibe una vista, no otro runtime tecnico.

- [ ] RED: `core_works_without_understanding`, `encode_reports_identity_failure`, `assistant_and_core_reference_same_watermark`, `self_model_uses_receipts_not_proposals`, `query_caps_hops_and_claims`, `normal_activity_is_described_without_incident`.
- [ ] Ejecutar targets enfocados de engine y tests daemon correspondientes, con perfil en binarios.
- [ ] Implementar proyeccion <=32 slots, mascaras y ocho definiciones iniciales; cobertura con denominador declarado, incertidumbre del forecast registrado, novedad calibrada y costo desde telemetria. Sin soporte, slot unavailable.
- [ ] GREEN; verificar que el modulo nuevo no importa actuadores/mediador ni construye RootAction. Consultas explican tambien inventario, cambios y funcionamiento normal.
- [ ] Commit: `feat(core): integrate machine understanding and self-model`.

**Corte A:** T0-T4 entrega mapa vivo consultable, sin autoexpansion ni autoridad nueva. Ejecutar gate integrado antes de instalarlo; no hace falta esperar fases personales.

## T5. Comprension temporal y evaluacion de predicciones

**Files:** modificar `machine_understanding/{episodes,runtime,query}.rs`, `prediction_ledger.rs` y adaptadores de resultados de expertos; tests `machine_understanding_prediction.rs`.

**Interfaces:** `UnderstandingForecast { id, issued_identity, horizon_s, target, predicted, interval, evidence, knowledge_class }`; registro antes de resultado y `resolve_forecast(id, measured_fact) -> ForecastDisposition` exactamente una vez.

- [ ] RED: `forecast_is_registered_before_outcome`, `simulated_result_never_trains_observed`, `late_transition_is_not_wrong_application`, `normal_episode_can_improve_prediction`, `correlated_teachers_count_one_origin`, `heldout_error_detects_habit_change`.
- [ ] Ejecutar target `machine_understanding_prediction`.
- [ ] Reutilizar APIs de prediccion/representacion actuales; separar hechos, asociaciones y causalidad; ajustar horizonte por tarea sin cambiar protecciones.
- [ ] GREEN; evaluar contra persistencia del ultimo valor, media por contexto y Markov/regresor existente segun el target, no solo contra un baseline debil elegido despues.
- [ ] Commit: `feat(understanding): evaluate temporal machine predictions`.

## T6. Carencias y exploracion declarativa eficiente

**Files:** crear `machine_understanding/expansion.rs`; modificar `value_scheduler.rs`, tick del scheduler y tick nuevo; tests `machine_understanding_expansion.rs`.

**Interfaces:** `GapDetector::observe(&MachineUnderstandingSnapshot) -> Option<CoverageGap>`, `ExpansionPlanner::propose(gap, registry) -> Result<ExpansionCandidate, ExpansionError>`, `ExpansionWorker::submit(candidate, permit) -> SubmitDisposition`. Catalogo y limites en [05-understanding-and-expansion.md](05-understanding-and-expansion.md).

- [ ] RED: `denied_permission_is_not_auto_explorable`, `dag_cycle_and_unit_mismatch_rejected`, `bounded_crosses_avoid_pairwise_scan`, `protected_cancels_optional_work`, `old_result_cannot_consume_new_permit`, `one_running_one_pending_latest_wins`.
- [ ] Ejecutar `machine_understanding_expansion`.
- [ ] Implementar utilidad de informacion, descriptores derivados y worker utility del scheduler existente; una carencia no genera sensores/actuadores/codigo nuevos.
- [ ] GREEN; medir costos y contadores por terminal: proposed/admitted/running/completed/cancelled/rejected, sin confundir submit con trabajo terminado.
- [ ] Commit: `feat(understanding): investigate knowledge gaps with bounded jobs`.

## T7. Validacion, RSI y retirada de conocimiento

**Files:** crear `machine_understanding/evaluation.rs`; modificar `rsi.rs`, `cognitive_generation.rs`, `unified_cognitive_learning.rs`, persistencia nueva; tests `machine_understanding_promotion.rs` y `rsi_pipeline_contract.rs`.

**Interfaces:** `ExpansionEvaluator::evaluate(contract, heldout) -> EvaluationVerdict`, `ExpansionPromotionAdvice` sin permiso de actuacion; la generacion existente guarda descriptor/schema y referencias de evidencia. Activacion pasa por el propietario RSI actual.

- [ ] RED: `leaked_episode_invalidates_holdout`, `multiple_trials_do_not_reuse_final_holdout`, `proxy_gain_cannot_mint_gold`, `stale_parent_cannot_activate`, `retired_source_invalidates_dependent_model`, `crash_recovery_keeps_one_active_generation`.
- [ ] Ejecutar `machine_understanding_promotion` y contratos RSI afectados.
- [ ] Implementar gates shadow/canary/active y retiro de [05-understanding-and-expansion.md](05-understanding-and-expansion.md); separar precision de representacion, autoridad de actuacion y evidencia de beneficio.
- [ ] GREEN; probar importacion M1/M4/futuro solo como prior, sin reconstruir permisos o autoridad de origen.
- [ ] Commit: `feat(rsi): validate and retire understanding expansions`.

## T8. Cerrar receipts exactos del Lab antes de dar nuevo credito causal

**Files:** modificar `microexperiment_actions.rs`, `microexperiment_endpoints.rs`, `microexperiment_lab.rs`, `decision_ledger.rs`, `src/bin/apollo-optimizerd/microexperiment_tick.rs` y el dispatch propietario de las familias ensayadas; ampliar `microexperiment_endpoint_wiring.rs`, crear `machine_understanding_causal_receipts.rs` y contrato daemon.

**Interfaces:** reserva de un solo uso `PairId + arm + generation + scope -> ProbeCorrelation`; binding autentico a `DecisionId` y receipt de ejecucion/withhold; endpoint lleva la misma correlacion y ventana valida. Reutilizar tipos equivalentes si ya existen: no crear otro ledger.

- [ ] RED: `nearby_action_name_is_not_pair_binding`, `wrong_arm_or_episode_cannot_close`, `replayed_receipt_cannot_mint_second_gold`, `noop_or_contaminated_window_is_censored`, `negative_pair_is_not_positive_authority`, `qos_and_natural_shadow_do_not_complete_markov_pairs`.
- [ ] Ejecutar contratos de endpoint/causalidad y tests daemon de la ruta real.
- [ ] Cablear issuer -> dispatch -> outcome -> adapter -> cierre, incluyendo brazo control sin efecto verificado. Conservar false hasta pasar E2E real del codigo; habilitar solo familias cuyo camino completo exista.
- [ ] GREEN en escenarios sinteticos y adversariales; promocion de beneficio vivo sigue pendiente del ensayo de [08-verification-and-release.md](08-verification-and-release.md). No tocar el flag de rollback kernel Markov.
- [ ] Commit: `fix(lab): bind exact experiment receipts to measured outcomes`.

## T9. Consumir conocimiento sin duplicar autoridad

**Files:** modificar `unified_cognitive_heads.rs`, `cognitive_runtime.rs`, `unified_cognitive_learning.rs` y puentes de familias existentes cuando sea necesario; tests `machine_understanding_admission.rs`, `cognitive_core_unique_producer.rs` y contratos de embudo afectados.

**Interfaces:** consejo tipado con procedencia/contexto, asociado a la nominacion existente; receipt exacto al aprendizaje existente. No nueva API de syscalls.

- [ ] RED: `prewarm_and_sysctl_keep_own_gates`, `uncertain_context_is_neutral_for_safe_reflex`, `trusted_local_harm_can_demote_same_scope`, `no_action_wins_without_fake_gain`, `rollback_ttl_is_not_regression`, `understanding_failure_preserves_existing_fallback`.
- [ ] Ejecutar admision, productor unico y embudo; nunca suavizar asserts para aumentar actuaciones.
- [ ] Integrar contexto/forecast en ranking y riesgo de las familias soportadas, mantener rechazo asimetrico, autoridad y proteccion. Mostrar evidencia que cambio una decision, no solo evidencia consultada.
- [ ] GREEN; recorrer cada familia/bridge real enumerada en CURRENT tree, incluidos prewarm, QoS/I/O, red y acciones sistemicas existentes; unsupported queda explicito.
- [ ] Commit: `feat(core): consume grounded understanding under existing authority`.

## T10. Auditoria y dashboard comprensible

**Files:** modificar `daemon_state.rs`, `metrics_reporter.rs`, `protocol.rs`, `src/bin/apollo-optimizerctl/{dashboard,main}.rs`; ampliar `scripts/analysis/decision_audit.py` y sus tests, crear tests `machine_understanding_metrics.rs`.

**Interfaces:** status compatible: cobertura fresca/directa, dominios desconocidos, entidad/episodio actual, automodelo, carencias y lifecycle de candidatos; query JSON con claims y referencias.

- [ ] RED: `coverage_denominator_is_visible`, `pending_is_not_zero_quality`, `labels_are_unique_and_fit`, `activity_does_not_count_as_benefit`, `trace_has_one_lineage_for_every_terminal`.
- [ ] Ejecutar tests de metricas, dashboard y auditoria Python afectados.
- [ ] Mostrar tres conceptos separados: conocimiento del equipo, calidad predictiva y beneficio causal. Anadir reporte reproducible de 30-50 decisiones no seleccionadas por signo y consultas de actividad normal.
- [ ] GREEN; verificar truncamiento/ancho terminal, schema antiguo y modo no privilegiado. Las trazas no contienen contenido personal.
- [ ] Commit: `feat(observability): expose grounded understanding and expansion audit`.

**Corte B:** T5-T10 entrega aprendizaje expansible e influencia limitada por evidencia. Una integracion completa y un release por este corte, no un build release por tarea.

## T11. Contexto personal opcional, con permiso separado

**Files:** modificar `companion_plane.rs`, `context_agent.rs`, `src/bin/apollo-context-agent.rs`; crear `crates/apollo-engine/src/engine/personal_context/{mod,scope,projection,revocation}.rs`, tests `personal_context_scope.rs` y `personal_context_revocation.rs`.

**Interfaces:** `ScopedContextGrant` extiende el grant existente con recurso/finalidad/revision; `PersonalProjection` solo admite schema opaco; `revoke(grant_id) -> InvalidationReport` invalida hechos y generaciones dependientes. Contenido no cruza a root.

- [ ] RED: `observe_does_not_authorize_ui_action`, `symlink_cannot_escape_selected_scope`, `other_uid_is_refused`, `content_cannot_issue_consent`, `revocation_retires_derived_models`, `root_projection_rejects_text_and_embeddings`.
- [ ] Ejecutar scope/revocation y contrato context-agent; fixtures con secretos sinteticos.
- [ ] Implementar grants y un conector de archivos seleccionado; captura semantica de pantalla sigue off hasta autorizar su subalcance. No expandir Context v1 de 4 KiB para colar contenido.
- [ ] GREEN; pruebas de disco/log/IPC y revocacion en caliente. Un hash no se trata como anonimato.
- [ ] Commit: `feat(companion): add revocable scoped personal context`.

## T12. Evolucion de codigo opcional y separada

**Files:** ampliar `evolvable.rs` y herramientas de Foundry solo despues de aprobar esta fase; crear `scripts/analysis/expansion_candidate_report.py` y tests. No habilitar autocarga ni escritura del repo desde daemon.

**Interfaces:** `CodeExpansionProposal` describe diff, superficie, permisos, pruebas y procedencia; produce artefacto de revision, no paquete ejecutable autorizado.

- [ ] RED: `proposal_cannot_target_stable_core`, `candidate_cannot_write_production_tree`, `candidate_cannot_add_permission`, `generated_artifact_requires_official_build_manifest`.
- [ ] Ejecutar contratos del generador aislado y RSI.
- [ ] Implementar propuesta aislada sin root/red por defecto; la revision y el deploy siguen fuera de la autoridad del candidato.
- [ ] GREEN; prueba adversarial de escapes y dependencia de secretos. Si no existe aislamiento verificable, fase queda deshabilitada con motivo.
- [ ] Commit: `feat(foundry): prepare review-only code expansion proposals`.

## T13. Integracion y aceptacion por corte

**Files:** ampliar herramientas existentes de baseline/audit y tests de scripts; guardar reporte con manifest, comandos, resultados y bloqueos en `.superpowers/sdd/2026-11-08-machine-understanding/`.

**Interfaces:** reporte unico por release: build/source identity, matriz de escenarios, pruebas, CPU/RSS/latencias, datos de campo y decision de aceptacion. Cambios de codigo nuevos requieren volver a las pruebas afectadas antes de sellar manifest.

- [ ] Ejecutar una revision adversarial conjunta de [08-verification-and-release.md](08-verification-and-release.md); consolidar y corregir hallazgos mecanicos en una pasada.
- [ ] Ejecutar suites enfocadas pendientes, workspace completo, Node/Python afectados, fmt, Clippy y `git diff --check`, una sola via Cargo.
- [ ] Ejecutar `./scripts/build-release.sh` una vez por corte, verificar manifest/hashes/codesign/perfil; no reutilizar `target/release` ajeno al perfil.
- [ ] Con aprobacion y comando previo, desplegar por el gate oficial y comprobar daemon/agente/socket/metricas frescas. Sin aprobacion, dejar candidato listo e informar limitacion.
- [ ] Observar >=1,000 ciclos y soak >=24 h; separar aceptacion funcional de cualquier afirmacion causal. Datos insuficientes permanecen pendientes, no suben AIS.
- [ ] Commit: `test(understanding): verify portable integration and resource bounds`.

## Dependencias y paralelismo

`T0 -> T1 -> T2 -> T3 -> T4 -> T5 -> T6 -> T7 -> T9 -> T10 -> T13`.

T8 requiere T1/T2 y conocimiento del dispatch actual; puede auditarse mientras se implementa T5, pero comparte main/ledger: un solo propietario integra. T9 no da nuevo credito causal hasta terminar T8. T11 requiere T3/T4 y aprobacion de contenido; T12 requiere T7 y aprobacion de codigo. T13 se ejecuta en cada corte aprobado; no obliga a implementar T11/T12 para liberar A/B.

No crear agentes para dividir archivos compartidos. Usar agentes de solo lectura en auditorias disjuntas y reunir hallazgos antes de editar. Commits propuestos no autorizan incluir modificaciones previas de otros autores: revisar y separar hunks o documentar la imposibilidad antes de comitear.
