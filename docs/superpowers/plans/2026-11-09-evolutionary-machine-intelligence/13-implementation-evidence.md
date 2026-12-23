# Evidencia local: primer Behavioral Twin (2026-11-09)

> Este archivo es el registro **historico del primer corte**. Las implementaciones y verificaciones posteriores (broker unprivilegiado, memoria conjunta E16, replay sintético E17 y la proyeccion `machine-evidence` E02/E04) estan descritas sin reatribuir las pruebas originales en [14-integrated-local-slice.md](14-integrated-local-slice.md). La ausencia de Command Center indicada abajo se refiere solo al corte 2026-11-09, no al arbol posterior; ninguna app ni daemon nuevos estan instalados automaticamente.

El To-Be completo sigue siendo un programa propuesto. Esta entrega deja un corte ejecutable de **aprendizaje descriptivo e imitacion asistida**; no habilita captura automatica, rutinas que actuen sobre apps, recopilacion de pantalla, Command Center, permisos TCC ni autonomizacion del daemon.

## Implementado en el repositorio

- `crates/apollo-engine/src/engine/personal_behavior.rs`: eventos tipados por tarea/contexto/estrategia/origen, grants de aprendizaje/recomendacion en memoria, contador de demostraciones, feedback explicito, correcciones que prevalecen, hipotesis de alternativa, olvido de fuente y restauracion sin grants. Constantes de libreria: 32 fuentes registradas, 512 eventos, 64 correcciones, 8 IDs de evidencia por consejo y 256 KiB de estado JSON. La futura implementacion del broker debe aplicar sus propios caps mas estrictos.
- `crates/apollo-engine/tests/personal_behavior_contract.rs`: B01-B11, incluyendo origen ApolloSuggested que no se computa como comportamiento espontaneo del usuario.
- `src/bin/apollo-behavior-lab.rs`: comando manual JSONL de stdin/stdout, con grants **solo de la ejecucion local actual**. Puede aceptar ejemplos voluntarios, aconsejar una imitacion, priorizar correccion, borrar, suspender y exportar/importar snapshot JSON sin reactivar grants. Sin argumentos no persiste; `--persist` habilita un archivo local de usuario y exige autorizar fuentes otra vez tras reiniciar. No llama al socket root ni ejecuta operaciones externas.
- `src/bin/apollo-behavior-lab/store.rs`: almacenamiento privado `~/Library/Application Support/Apollo/behavior-lab-v1.json` opt-in con escrituras atomicas, permisos restrictivos, rechazo de symlinks/hardlinks y validacion del estado. No constituye aun el broker autenticado del producto.
- `.superpowers/sdd/2026-11-09-evolutionary-machine-intelligence/{contract,behavior-lab-contract,behavior-store-contract,progress}.md`: contratos y gates congelados del corte.

## Pruebas ejecutadas

En la raiz del repositorio y con `PATH=/Users/edcrtz/.cargo/bin:$PATH`, `source scripts/hardware-build-profile.sh`:

```text
$ cargo test -p apollo-engine --test personal_behavior_contract --locked
running 11 tests
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
exit code: 0

$ cargo test -p apollo-engine --locked
running 3678 tests  [suite lib]
test result: ok. 3676 passed; 0 failed; 2 ignored
... integration test targets completed with exit code 0 ...
Doc-tests apollo_engine
test result: ok. 7 passed; 0 failed; 10 ignored
exit code: 0

$ cargo test -p apollo-optimizer --bin apollo-behavior-lab --locked
running 13 tests
test result: ok. 13 passed; 0 failed; 0 ignored
exit code: 0

$ cargo fmt --all -- --check
exit code: 0

$ git diff --check
exit code: 0
```

Estos comandos probaron codigo y fixtures locales. No se midio beneficio humano, no se recolectaron datos personales y no hubo deploy. La suite del crate refleja el arbol local con modificaciones anteriores; no prueba el daemon instalado.

**Prueba de procesos separados con almacenamiento opcional:** compilado `cargo build -p apollo-optimizer --bin apollo-behavior-lab --locked` (exit 0) y ejecutado `--persist` cinco veces desde un `HOME` temporal creado para el ensayo (exit 0). Se comprobó autorización y aprendizaje, abstencion tras reiniciar sin nuevo grant, disponibilidad del consejo tras reautorizar, olvido persistido y ausencia de memoria al volver a iniciar. Archivo generado con modo `0600`. Salida:

```text
PERSIST-E2E PASS: authorized learning; restore denies advice; reauthorize retrieves; forget persists; next process stays empty; state mode 0600
fresh_without_grant= True after_forget= True
```

**P1 de concurrencia detectado y corregido:** dos instancias persistentes podian sobrescribir su snapshot y revivir datos olvidados. Se incorporo `flock` exclusivo durante toda la sesion en un archivo lock estable, de propietario validado y modo 0600. Revalidado con dos pruebas adicionales (13/13) y un ensayo multiproceso:

```text
CONCURRENT FORGET PASS: second live writer denied; active writer forgot; new process sees no old event; lock mode 0600
```

El segundo escritor ya no puede cargar ni guardar un snapshot mientras el primero administra la memoria. El archivo de lock permanece en la carpeta privada para preservar un unico inode entre sesiones. Esta es una garantia del laboratorio local y no sustituye el control transaccional requerido en el broker final.

Esta prueba no usa datos personales, no modifica el `HOME` real ni verifica la integracion con el daemon. Los once tests del CLI incluyen el aislamiento de rutas enlazadas, permisos y estado corrupto. La persistencia opcional no crea un permiso continuo entre procesos.

## Reproducir el ensayo desde terminal

```bash
export PATH=/Users/edcrtz/.cargo/bin:$PATH
source scripts/hardware-build-profile.sh
cargo run --quiet -p apollo-optimizer --bin apollo-behavior-lab --locked
# Para conservar estado entre ejecuciones con permiso explicito:
cargo run --quiet -p apollo-optimizer --bin apollo-behavior-lab --locked -- --persist
```

Enviar una linea JSON por instruccion:

```json
{"command":"authorize-source","source_id":"manual","source_revision":1,"learn":true,"recommend":true}
{"command":"learn","example":{"event_id":1,"source_id":"manual","source_revision":1,"source_sequence":1,"task":"debug","context":"ambiguous","strategy":"gather-evidence","origin":"user-demonstration","feedback":"helpful"}}
{"command":"advise","task":"debug","context":"ambiguous"}
{"command":"forget-source","source_id":"manual"}
{"command":"advise","task":"debug","context":"ambiguous"}
```

Resultado real de la ejecucion local de estas cinco ordenes:

```json
{"ok":true,"result":{"authorized":true}}
{"ok":true,"result":{"event_count":1}}
{"ok":true,"result":{"context":"ambiguous","experiment":null,"imitation":{"basis":"demonstrated","demonstrations":1,"evidence_ids":[1],"helpful_feedback":1,"strategy":"gather-evidence","unhelpful_feedback":0},"insufficient_evidence":false,"task":"debug"}}
{"ok":true,"result":{"forgot_source":true}}
{"ok":true,"result":{"context":"ambiguous","experiment":null,"imitation":null,"insufficient_evidence":true,"task":"debug"}}
```

La imitacion describe la estrategia demostrada. Las sugerencias de prueba se rotulan `hypothesis_only`; `helpful_feedback` es declaracion humana, no estimacion de efecto causal. Un consejo nunca genera una accion. En otra ejecucion los grants siempre vuelven vacios; el estado tambien vuelve vacio por defecto, salvo importacion deliberada del snapshot o uso previo de `--persist`. Ambos casos exigen reautorizar fuentes.

## Estado de los gates y siguiente corte

| Gate | Estado | Falta para cerrarlo |
|---|---|---|
| Biblioteca conductual local | **Code-tested** | Evaluacion sobre demostraciones independientes de tareas reales |
| CLI de demostracion y almacen local opt-in | **Code-tested / Smoke-tested entre procesos efimeros y persistentes** | Diseñar interfaz nativa y autenticar caller |
| E16 P0 | **Pending** | Broker por UID, consent real, supresion/recibos y UI de correccion |
| E16 P1 | **Pending** | Seleccion de fuente, capturas por conector, TTL/revocacion transaccional, privacy tests |
| E17 P2 | **Pending** | Rutinas tipadas <=8 pasos, motor de ensayo sin efectos y evaluacion retenida |
| E18 P3 | **Pending** | Preview/nonce, grants de ExecuteRoutine, receipts por paso, parada/undo |
| E18 P4 | **Pending** | Comparacion prospectiva manual vs consejo vs ejecucion con objetivo humano predeclarado |
| E00-E15 del programa total | **Pendientes de evidencia individual** | Reusar lo ya implementado en machine-understanding, revisar CURRENT wiring y gates por fase |
| Instalacion / daemon en produccion | **Sin cambios en esta entrega** | Verificacion de release y autorizacion separada de despliegue |

El `CompanionState` preexistente se serializa con el estado del daemon. Antes de integrarlo con fuentes personales hay que preservar frontera de UID y corregir el ciclo de vida de grants antiguo: en el arbol inspeccionado no se encontro consumo de `uses`, y la persistencia actual de grants no equivale a autorizacion durable tras cambio de boot/sesion. El nuevo prototipo evita ese camino por completo.

Este reporte no es cierre de E16-E18 ni demostracion de mejora en productividad. Separa explicitamente codigo probado, producto instalado, consentimiento habilitado, uso observado y beneficio demostrado.
