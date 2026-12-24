# Evidencia del Goal

## Baseline C0: ba4958b253ebe9b4a00df21ef977f83ee60f2975

La revision padre `e8e131e9ec79083164b1421b0db48a011d6d7f05` y el checkpoint
comparten el arbol `2f14a8e32e6afbbcc4510e0be96a02714a28f1be`.
`git status --porcelain=v1 --untracked-files=all --ignore-submodules=none` y
`git submodule status --recursive` devolvieron vacio antes del checkpoint.
La revision de nombres encontro cuatro resultados CoreMark ya rastreados;
no se agregaron logs, datos locales ni artefactos. Un escaneo por patrones
de claves/tokens no encontro coincidencias en los archivos de texto revisados;
no es una certificacion de ausencia de secretos.

### Compilacion local

Perfil `adaptive-multicore`, objetivo portatil `apple-a14`, rustc
`1.88.0 (6b00bc388 2025-06-23)`. Una sola lane con el lock de Apollo.
Sin dependencias nuevas, datos de produccion, sudo ni instalacion.

```bash
source scripts/hardware-build-profile.sh
cargo build --offline --locked --workspace --bins -j 2 "${APOLLO_CARGO_FEATURE_ARGS[@]}"
```

```text
Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 10s
exit 0
```

### Pruebas focales de baseline

Fixtures deterministas existentes, sin semilla aleatoria, un hilo por
binario. Se usaron `cargo test --offline --locked -j 2`, el directorio del
perfil anterior y el runner de artefactos local, revisado antes de ejecutar.
Se aplica `--features adaptive-multicore` solo a los binarios del paquete
`apollo-optimizer`; el primer intento de pasarlo a `-p apollo-engine`
fue rechazado por Cargo antes de ejecutar pruebas.

| Seleccion de pruebas | Salida del ejecutor |
| --- | --- |
| `-p apollo-engine --lib -- effect_ledger::tests::pass21_ --test-threads=1` | `test result: FAILED. 19 passed; 2 failed; 0 ignored` en sandbox. |
| Binario de engine, dos fallos exactos, sin sandbox ni root | `kern.boottime available`; `test result: ok. 2 passed; 0 failed; 0 ignored`. |
| Binario de engine, filtros `unified_cognitive_heads::ux_expansion_tests:: execute_actions::pass21_native_prewrite_contract_tests:: --test-threads=1` | `test result: ok. 7 passed; 0 failed; 0 ignored`. |
| `-p apollo-engine --test cognitive_core_unique_producer --test level3_mediator_disallowed_methods -- --test-threads=1` | `test result: ok. 18 passed; 0 failed` y `test result: ok. 4 passed; 0 failed`. |
| `--features adaptive-multicore --bin apollo-optimizerd -- daemon_feature_gates::tests:: --test-threads=1` | `test result: ok. 5 passed; 0 failed; 0 ignored`. |
| `--features adaptive-multicore --bin apollo-optimizerctl -- evaluate::tests:: --test-threads=1` | `test result: ok. 5 passed; 0 failed; 0 ignored`. |

Los dos fallos fueron `pass21_legacy_effect_record_must_not_erase_a_foreign_birth_undo`
y `pass21_recycled_pid_cannot_replace_checkpointed_nice_mach_or_task_undo`.
En sandbox, `/usr/sbin/sysctl -n kern.boottime` devolvio
`Operation not permitted`. El mismo ejecutable
`debug/deps/apollo_engine-f158e2e974a1214e` corrio con `--exact` y los
dos nombres plenamente calificados, en una sesion sin root que pudo consultar
el dato. No se modificaron pruebas ni se acepto identidad desconocida.

Total: 60 pruebas distintas con resultado positivo en ese alcance. No se
ejecuto el workspace completo, replay integral, Shadow, ni gate C0.

### Inspeccion estatica: no equivale a un gate aprobado

| Ruta | Evidencia y brecha |
| --- | --- |
| Estado del host a plan | `main.rs` deriva `HeadFactors` de memoria, termico y stutter y los pasa al runtime. Falta probar rutas y precedencia ante telemetria desconocida. |
| LCB a materializacion | `unified_cognitive_heads.rs` usa `B - C - R - kappa*sigma`, con `B = probability*confidence`. Es un puntaje conservador, no un intervalo con cobertura demostrada. El calculo precede al recorte de probabilidad por contexto y la certificacion posterior reporta la probabilidad recortada. `certificate()` solo tiene llamadas en tests; `materialize_unified_report_at` verifica ruta e identidad, no el certificado. |
| Escritura a restauracion | `arm_native_undo_prewrite_global` sincroniza el WAL de NICE/memlimit antes de escribir. `recover_native_undo_wal_global` se llama en bootstrap; `reconcile_global` comprueba nacimiento y conserva restauraciones pendientes. No demuestra cobertura de otras familias ni comportamiento ante caida fisica. |
| I/O y QoS | `ACCEL_NATIVE_TASK_AND_IO_WAL_READY` y las dos compuertas laterales de `daemon_feature_gates.rs` estan desactivadas. El `mediate` generico registra un log de intencion, no un WAL durable. Inventariar consumidores antes de atribuir seguridad por familia. |
| Sysctl | `execute_actions.rs` captura la preimagen y envia una transaccion a un worker con compensacion por timeout, pero esa compensacion en memoria no demuestra recuperacion si cae el daemon en medio de la escritura. Auditar la propiedad durable del intento antes de acreditar C0. |
| Identidad | `ProcessIdentity::probe_birth` obtiene el nacimiento; WAL nativo porta boot y nacimiento. Todavia no se ha verificado la frontera de sesion en cada ruta. |

El mapa `graphify-out/GRAPH_REPORT.md` se consulto como indice de rutas. Las
observaciones arriba se vinculan al codigo actual, no a la edad del grafo.

## C0.6: validacion local de proyeccion

Criterios congelados en `72737f8`. El commit que agrega esta seccion
contiene exactamente el codigo evaluado. Sin sudo, servicio, despliegue,
gates relajados, dependencias ni cambios de esquema persistido.

- La utilidad del certificado se calcula con la probabilidad despues del
  recorte contextual. Antes de emitir la proyeccion, se revalidan la identidad
  exacta de propuesta, pisos, prudencia, costos/riesgo y coherencia del puntaje.
  Un rechazo termina una sola vez, conservando `unsupported` o
  `invalid-precondition` cuando corresponde. Unfreeze conserva su excepcion
  de utilidad, sin eximir identidad, certificado ni autorizacion posterior.
- Markov ya no despacha desde una nominacion seleccionada. Deriva la solicitud
  lateral del contexto con proyeccion exitosa de ese plan; al consumirla
  vuelve a comprobar la propuesta y el nacimiento exacto del destino.

Una lane bajo el lock de Apollo. Rustc 1.88.0, perfil portable
`adaptive-multicore`; tests del engine sin features adicionales. Fixtures
deterministas, sin semilla, sin fuentes de produccion. Runner local de
artefactos `scripts/run-test-executable.sh`.

```bash
source scripts/hardware-build-profile.sh
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="/bin/bash $APOLLO_SOURCE_ROOT/scripts/run-test-executable.sh"
cargo test --offline --locked -j 2 -p apollo-engine --lib -- cognitive_model::tests:: unified_cognitive_heads::ux_expansion_tests:: execute_actions::pass21_native_prewrite_contract_tests:: freeze_saga_ numeric_sysctl_transaction --test-threads=1
cargo test --offline --locked -j 2 -p apollo-engine --test actuation_funnel_terminals --test cognitive_core_unique_producer --test level3_mediator_disallowed_methods -- --test-threads=1
cargo test --offline --locked -j 2 "${APOLLO_CARGO_FEATURE_ARGS[@]}" --bin apollo-optimizerd -- rejected_prewarm_keeps_the_decision_that_refused_it execution_rechecks_pressure_freshness_media_continuity_and_budget daemon_feature_gates::tests:: markov_member_rollback_requires_the_original_process_identity --test-threads=1
```

```text
test result: ok. 38 passed; 0 failed; 0 ignored
test result: ok. 31 passed; 0 failed; 0 ignored
test result: ok. 18 passed; 0 failed; 0 ignored
test result: ok. 4 passed; 0 failed; 0 ignored
test result: ok. 8 passed; 0 failed; 0 ignored
```

La primera pasada de integracion detecto un cambio en el motivo terminal
(`unsupported` se convertia en `policy-block`). Se corrigio el orden sin
retirar la verificacion previa a la emision. La segunda pasada termino exit 0.
`git diff --check` y `rustfmt --check` de los cuatro archivos Rust modificados
terminaron exit 0. `cargo fmt --all -- --check` sigue informando una diferencia
preexistente en la linea del match `Commands::Evaluate` del cliente; no se
modifico ese archivo.

La validacion local no prueba cobertura completa de WAL y restauracion,
inyeccion fisica de caidas ni beneficio. Los escenarios reservados y C0
completo no se ejecutaron.

## C0: WAL de sysctl numerico

Aprobacion separada de Eduardo para el archivo v1, solo codigo y pruebas
locales. Baseline de codigo `37072fb`; criterios congelados intactos.
El commit de esta evidencia incluye el codigo evaluado. Ver el
[contrato del WAL](C0-SYSCTL-WAL.md).

El worker serial conserva una reserva exclusiva del archivo durante su vida.
El prewrite sincronizado antecede a la mutacion; los vencimientos vuelven
a comprobarse despues de fsync. Al arrancar, el daemon encola las entradas
del mismo boot y las reintenta bajo el permiso normal del broker, sin
actuar en DryRun ni cuando hay llamada o captura. El worker comprueba
ancho/valor antes y despues de restaurar. No atribuye el resultado de
recuperacion a una nueva actuacion.

El primer fixture de fallo de WAL detecto que `HardPath` aceptaba enlaces
simbolicos colgantes. Ahora comprueba metadatos sin seguir el enlace; el
escritor transaccional no sigue enlaces al abrir el archivo de staging.
La prueba de regresion exige cero invocaciones del setter simulado en ese
escenario.

Una lane, rustc 1.88.0, fixtures deterministas con boot sintetico y archivos
temporales. Sin datos de produccion, sudo, ejecucion del daemon ni cambios
en sysctls reales:

```bash
source scripts/hardware-build-profile.sh
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="/bin/bash $APOLLO_SOURCE_ROOT/scripts/run-test-executable.sh"
cargo test --offline --locked -j 2 -p apollo-engine --lib -- sysctl_wal::tests:: sysctl_wal_worker_tests:: numeric_sysctl_transaction abandoned_numeric_sysctl_receipt uncertain_sysctl_compensation candidate_encodes_once_and_commits_identical_bytes --test-threads=1
cargo test --offline --locked -j 2 -p apollo-engine --test level3_mediator_disallowed_methods --test actuation_funnel_terminals -- --test-threads=1
cargo check --offline --locked -j 2 "${APOLLO_CARGO_FEATURE_ARGS[@]}" --bin apollo-optimizerd
```

```text
test result: ok. 13 passed; 0 failed; 0 ignored
test result: ok. 31 passed; 0 failed; 0 ignored
test result: ok. 4 passed; 0 failed; 0 ignored
Checking apollo-optimizer v1.0.0
Finished `dev` profile [unoptimized + debuginfo] target(s) in 17.83s
```

La lane completa, el formato de los archivos Rust tocados y
`git diff --check` terminaron exit 0. No se hizo una prueba fisica de
perdida de energia, una validacion reservada ni un despliegue. Sysctl
numerico queda verificado en este alcance, no toda la cobertura C0.

## C0.4: restauracion idempotente de PID (Nice, Jetsam, Memlimit)

Sobre la baseline `b7bcba9`. Sin sudo, servicio, despliegue ni escrituras
reales sobre procesos o sysctls.

- `effect_ledger::restore_pid_only_if_needed` consulta la preimagen en el
  nacimiento exacto del PID antes de escribir: si ya coincide y el nacimiento
  no cambio, devuelve `ReconcileDisposition::NoOp` sin invocar `mutate`; si
  difiere, delega a `verified_pid_only_restore_with_readback`; si el nacimiento
  o el readback no estan disponibles, devuelve `Blocked`.
- `effect_ledger::publish_settled_undo` retira el WAL durable de `Nice` y
  `Memlimit` tanto en `Reverted` como en `NoOp` verificado (conservando la
  obligacion si falla el retiro), pero solo incrementa `outcome.reverted` y el
  contador LSE cuando ocurrio una reversion fisica (`Reverted`).
- `MemorystatusMemlimitProperties::matches_nonfatal_inactive_limit` exige
  `active == 0`, `inactive == inactive_mb` y ambos atributos en `0`.
- Conectado en `reconcile_global`, `daemon_cycle_tail::release_acceleration_lease`
  (slot exclusivo previo a verificar propiedad), `daemon_markov_tick::release_markov_prewarm`
  (slot exclusivo y re-verificacion de propiedad) y
  `daemon_memory_budget::verified_recovered_memlimit_clear` /
  `run_memory_budget_with_decisions` (manejo explicito de `NoOp` sin doble
  escritura ni credito `Reverted`).

```bash
source scripts/hardware-build-profile.sh
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="/bin/bash $APOLLO_SOURCE_ROOT/scripts/run-test-executable.sh"
cargo test --offline --locked -j 2 -p apollo-engine --lib -- effect_ledger::tests:: jetsam_control::tests:: --test-threads=1
cargo test --offline --locked -j 2 "${APOLLO_CARGO_FEATURE_ARGS[@]}" --bin apollo-optimizerd -- daemon_memory_budget::tests:: markov_member_rollback_requires_the_original_process_identity release_acceleration_lease --test-threads=1
```

```text
test result: ok. 71 passed; 0 failed; 0 ignored; 0 measured; 4033 filtered out; finished in 0.55s
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 712 filtered out; finished in 0.03s
```

`rustfmt --edition 2021 --check` y `git diff --check` terminaron exit 0
(`FMT_DIFF_OK`). No se ejecuto la validacion fisica ni el gate C0 completo;
C0 sigue abierto hasta completar la auditoria de las familias restantes.

## C0: cierre de auditoria local y bateria consolidada

Auditoria de las familias restantes del inventario C0 (sin sudo, despliegue ni
escrituras reales sobre procesos o sysctls):

| Familia | Ruta / mecanismo | Estado C0 local |
| --- | --- | --- |
| `Nice`, `Memlimit` | WAL prewrite fsync + `restore_pid_only_if_needed` + `publish_settled_undo` | Verificado localmente (retiro en `NoOp` sin reversión ficticia) |
| `JetsamPriority` | `restore_pid_only_if_needed` + readback `jetsam_control::get_priority` | Verificado localmente (idempotente, birth-guarded) |
| `sysctl` numérico | WAL v1 serial con lock exclusivo y preimagen sincronizada (`b7bcba9`) | Verificado localmente (sin escrituras reales) |
| `MachTier`, `TaskQoS`, `AppNap` | Readback XNU independiente (`mach_qos::native_*_for_birth`) + `publish_settled_undo` | Verificado localmente |
| `IoTier` | `io_tiering::apply_io_tier` devuelve `false` | Fail-closed (sin mutación de kernel posible sin task port) |
| `DarwinBg` | Productor en `daemon_resource_interrupt_tick.rs:450` pasa por `apply_io_tier` | Fail-closed (productor bloqueado) |
| `QuarantineDaemon` | `execute_actions.rs:2659` exige birth stamp | Fail-closed |
| `Spotlight` | `commands.submit_spotlight` (deshabilitado en `daemon_feature_gates.rs:325`) | Ruta asíncrona controlada; deshabilitado por defecto |
| Certificados y puente Markov | Revalidación de `DecisionCertificate` + proyección válida antes de prewarm (`37072fb`) | Verificado localmente |

Batería local consolidada C0 (`--offline --locked -j 2 --test-threads=1`):

```text
apollo-engine (lib):                                 119 passed; 0 failed
apollo-engine (actuation_funnel_terminals):           31 passed; 0 failed
apollo-engine (cognitive_core_unique_producer):       18 passed; 0 failed
apollo-engine (level3_mediator_disallowed_methods):    4 passed; 0 failed
apollo-optimizerd (C0 daemon filters):                31 passed; 0 failed
apollo-optimizerctl (evaluate::tests::):               5 passed; 0 failed
Total:                                               208 passed; 0 failed
```

Limites explicitos:
- Esta evidencia cierra la verificacion **local y simulada** de C0.1-C0.6.
- No acredita garantia fisica sobre XNU (no se ejecuto `sudo`, deploy ni
  pruebas de perdida de energia) ni los casos reservados del evaluador
  independiente.
