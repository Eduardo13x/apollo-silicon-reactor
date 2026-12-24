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
