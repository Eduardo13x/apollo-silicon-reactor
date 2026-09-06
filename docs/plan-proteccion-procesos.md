# Identidad de proceso, protección y aceleración — plan de ejecución

Destinatario: quien continúe esto en Cursor. Está escrito para ejecutarse sin
haber vivido la investigación: cada fase trae la evidencia que la justifica, el
archivo y la línea donde vive, el test que la cierra y la trampa concreta con la
que ya me tropecé ahí.

Estado a 2026-09-05: **F0–F4a y D3 están hechos.** Falta F4b (0 marcas humanas).
F0 cierra `freeze_is_permitted` como chokepoint de SIGSTOP (thermal, turbo,
chromium renderer, QuarantineDaemon, `require_not_protected` en `mediate`).

---

## 0. Disciplina no negociable

Esto sale de `CLAUDE.md` y de haberlo violado. No es ceremonia.

### Compilar

```bash
source scripts/hardware-build-profile.sh
cargo build --workspace --bins --release "${APOLLO_CARGO_FEATURE_ARGS[@]}"
```

Un `cargo build --release` pelado produce un binario **secuencial**. Desplegado,
`parallel_expected_profile != parallel_compiled_profile`, y Apollo observa pero
se niega a actuar: Value scheduler, Reflex y WebFlow quedan bloqueados con
`expected-profile-mismatch`. No da error; da un sistema mudo. Los binarios
salen en `$APOLLO_RELEASE_DIR`, **no** en `target/release`.

`export PATH="$HOME/.cargo/bin:$PATH"` primero — cargo no está en el PATH por
defecto de este entorno.

### Probar

```bash
source scripts/hardware-build-profile.sh
cargo test --workspace "${APOLLO_CARGO_FEATURE_ARGS[@]}"
cargo clippy --workspace --all-targets "${APOLLO_CARGO_FEATURE_ARGS[@]}"
cargo fmt --all
```

Línea base al escribir esto: **4475 tests, 0 fallos, 0 errores de clippy**. Si
tu número es menor, perdiste tests; averigua cuáles antes de seguir.

### Desplegar

**Lo hace el operador, no el agente.** `sudo` pide contraseña y el ticket no
cruza a la shell del agente. El comando es:

```bash
./scripts/apollo-deploy-gate.sh
```

Ese script hace `source` del perfil por su cuenta, exige los 4 binarios y firma
cada candidato con `codesign --force --sign -`. **Por eso el binario instalado
nunca tiene el mismo hash que el compilado** — no lo uses como verificación; si
quieres comparar, compara `build_commit` en `runtime_metrics.json`.

`scripts/apollo-deploy` es una primitiva de bajo nivel que necesita SHAs como
argumento. No es el camino.

### Orden dentro de cada fase

RED antes que verde, con la salida cruda pegada. No es preferencia de estilo:
en este repo escribí tres afirmaciones estructurales falsas en una semana
porque las medí sin la evidencia delante. El test que falla *primero* es lo que
distingue "arreglé algo" de "creo que arreglé algo".

Un commit por fase. Y **verifica que el commit compila solo**, no sólo que el
árbol compila:

```bash
git worktree add -q --detach /tmp/head-check HEAD
cd /tmp/head-check && source scripts/hardware-build-profile.sh
cargo test --workspace "${APOLLO_CARGO_FEATURE_ARGS[@]}"
```

Esto no es paranoia. El árbol trae ~5.700 líneas de trabajo previo sin
commitear, entrelazado línea a línea con el trabajo nuevo. Al hacer `git add`
por hunks, un hunk mío arrastró un test vecino de otra campaña y dejó `HEAD`
sin compilar; sólo lo vi porque hice esta comprobación. Si vas a commitear
parcialmente un archivo, reconstruye la versión desde la base
(`git show <base>:<archivo>`) y aplica sólo tus ediciones.

---

## 1. Qué está hecho

### F1 — la lista dura documentada (`e83209a`)

`CLAUDE.md` lista bajo *Key Safety Constraints*: `kernel_task`, `launchd`,
`WindowServer`, `Spotlight (mds)`, `configd`, `Antigravity`, `Claude`,
`Brave/Chromium*`, `rustc`/`cargo` durante compilaciones activas. Nada lo
comprobaba. Medido contra el clasificador real, cuatro entradas estaban
desprotegidas:

```
Antigravity -> Unprotected      Claude -> Unprotected
rustc       -> Unprotected      cargo  -> Unprotected
```

La semilla llevaba `claude.exe` — un binario de Windows en una política de
macOS — y no llevaba `Antigravity`. Y "durante compilaciones activas" existía
sólo como prosa: `ProcessInterventionClass::BuildTool` tenía exactamente las
mismas siete capacidades que `Normal`.

Lo que cambió:

- `crates/apollo-engine/policy_clean.json`: fuera `claude.exe`, dentro `Claude`
  y `Antigravity`. El tier de política matchea *case-insensitive*
  (`build_policy_protected_ac`, `safety.rs:735`), así que una entrada cubre el
  CLI `claude` y la app `Claude`.
- `safety::is_build_toolchain` nombra el toolchain, y `build_tracker::tick`
  ahora **cuenta a través de ese mismo predicado** antes de publicar
  `build_active` en `shadow_signals`. Lo que dice "hay build" y lo que dice
  "este proceso es el build" ya no pueden divergir.
- `InterventionPolicy::for_name` retira `allow_freeze` al toolchain mientras la
  bandera está arriba. Sólo *quita* capacidad, así que una bandera obsoleta
  sobre-protege — la dirección segura.
- El chokepoint de `execute_actions` pregunta `can_freeze`. Antes preguntaba
  `classify_protection_canonical`, que responde otra cosa: la regla de IPC de
  Chromium y la del toolchain viven en `InterventionPolicy`, y sólo
  `decide_actions` la consultaba.

Test: `crates/apollo-engine/tests/protection_contract.rs`, 5 tests.

### D3 — una sola lista para el boost de display (`0369c2c`)

`decide_actions` emitía boosts para cinco servicios cuando el swap crece, y el
reflex broker autorizaba otros tres. Dos listas a mano, ya divergidas:

```
emite    Dock, coreaudiod, mediaserverd, SystemUIServer, ControlCenter
permitía WindowServer, Dock, SystemUIServer
```

`coreaudiod`, `mediaserverd` y `ControlCenter` se emiten cada vez que el swap
crece 0.5 MB/s y el broker los habría tratado como target protegido. No mordía
porque `reflex_decision_allows_actuation` devuelve `true` sin mirar la decisión
mientras el broker está en Shadow (≥500 ciclos). **Era un temporizador, no un
bug latente.**

Ahora ambos extremos leen `safety::display_pipeline_boost_targets()`.

### F0 — mediación de SIGSTOP (este ciclo)

`freeze_is_permitted` combina `can_freeze` y `classify_protection_canonical`
(policy case-insensitive). Thermal, turbo, `freeze_renderer`, el tick de
chromium y `QuarantineDaemon` preguntan antes de `libc::kill`.
`mediate()` honra `require_not_protected` en `Effect::SigStop`. Los skips
siguen locales: no alimentan el cooldown Structural de 3600 ciclos.

Test: `crates/apollo-engine/tests/freeze_mediation_contract.rs`.

### F2 — linaje por bundle (este ciclo)

`protection_lineage::freeze_forbidden_pids` hereda freeze-forbidden hacia
arriba siempre y hacia abajo sólo dentro de un `.app` de usuario (primer
`.app` de la ruta). Helium/Arc/Edge/Code ya no dependen de
`FAMILY_ROOT_PATTERNS`. `is_foreground_family` se rellena en el clon por
candidato de freeze.

Test: `crates/apollo-engine/tests/protection_lineage_contract.rs`.

### F3 — daño vs aceleración (este ciclo)

`DamageCapability` sólo puede retirar freeze; `AccelerationEligibility` sólo
puede habilitar boost. `acceleration_permitted` cubre WindowServer y el
display pipeline; `damage_forbidden` es el oráculo único de
`target_protected`. `coreaudiod`/`mediaserverd` son `MediaCritical`.

Test: `crates/apollo-engine/tests/acceleration_capability_contract.rs`.

### F4a — daño observacional (este ciclo)

`ExperienceRecord` guarda `fluidity_delta` y `stall_fraction_delta` con
`#[serde(default)]`. `effective` sigue siendo «la presión bajó ≥ umbral».
El learning tick llama `observe_perceptual` cada ciclo; el cierre de
outcome rellena los deltas. Ningún gate ni `decide_actions` los lee.

Test: `crates/apollo-engine/tests/experience_damage_contract.rs`.

---

## 2. F0 — cerrar la mediación (va primero)

**Por qué primero:** cualquier inteligencia que instales en el chokepoint es
esquivable por tres caminos que no pasan por él. F2 y F3 construyen sobre la
mediación; si no está cerrada, construyes sobre una puerta abierta.

### El hallazgo

`classify_protection_canonical` media el 100% de `RootAction::FreezeProcess`.
Pero tres caminos mandan `SIGSTOP` sin pasar por ahí:

| archivo | línea | estado |
|---|---|---|
| `src/bin/apollo-optimizerd/daemon_thermal_freeze.rs` | 209 | vivo |
| `src/bin/apollo-optimizerd/daemon_turbo_manager.rs` | 179 | vivo |
| `crates/apollo-engine/src/engine/chromium_manager.rs` | 1511 | hoy inalcanzable |

Los dos vivos se guardan con `is_protected_name` más un
`policy_protected.contains` **case-sensitive**, mientras el canónico es
case-**in**sensitive. Un patrón aprendido como `"Slack"` protege en un camino y
no en el otro.

Cuarta puerta: `execute_actions.rs`, brazo `QuarantineDaemon` →
`killall_by_name(daemon, SIGSTOP)`. Está *dentro* de `execute_actions` pero
nunca toca `classify_protection_canonical`.

Y `mediator::PreCondition::require_not_protected` es **inerte**. Se pone en
`true` en tres sitios (`daemon_chromium_tick.rs:476`, `:658`,
`daemon_resource_interrupt_tick.rs:236`) pero `mediate()`
(`mediator.rs:1059`) sólo evalúa `pid_identity`. Tres llamadores creen que le
piden un veto de protección al mediador y no lo reciben.

### Qué hacer

1. **Test RED primero.** Un test que, para cada uno de los tres caminos,
   construya el estado que dispara el `SIGSTOP` con un nombre protegido y
   observe que el proceso se congela. Si no puedes disparar el camino real en
   test, extrae la decisión a una función pura y testea esa — pero entonces el
   test tiene que demostrar que el `SIGSTOP` está *aguas abajo* de ella, o no
   prueba nada (ver `extracted-shared-code-needs-a-seam-test`).

2. Los tres `libc::kill` pasan por `safety::can_freeze` +
   `classify_protection_canonical`, o desaparecen en favor del broker. Mi
   recomendación: una sola función en `safety.rs`,
   `pub fn freeze_is_permitted(name, policy, ac) -> Result<(), BlockReason>`,
   y que los tres la llamen. Una función, no tres copias con distinta
   sensibilidad a mayúsculas.

3. `require_not_protected` se evalúa de verdad en `mediate()` o **se borra**.
   Un campo de precondición que nadie lee es peor que no tenerlo: los tres
   llamadores están escribiendo una intención que el sistema descarta.

4. `QuarantineDaemon` pasa por el mismo chequeo.

### Trampa conocida

Tres de estos seis archivos tienen cambios sin commitear de la campaña de
memoria. `daemon_thermal_freeze.rs` (+46 −3) y `daemon_turbo_manager.rs`
(+46 −3) están sucios; `chromium_manager.rs`, `mediator.rs` y `safety.rs`
estaban limpios al escribir esto (`safety.rs` ya no lo está: F1 y D3 lo
tocaron, ambos commiteados). Revisa `git status` antes de empezar y aplica la
disciplina de commit parcial de la sección 0.

### Efecto lateral que hay que tener presente

`BlockReason::ProtectedProcess` se convierte en `RefusalKind::Structural`
(`learning_tick.rs:443`) y de ahí en **3600 ciclos de supresión de propuestas
por PID** (`throttle_refusal.rs:47`, `STRUCTURAL_COOLDOWN_CYCLES`). Un veto de protección en tiempo de
ejecución se vuelve una veda de ~1 hora aguas arriba. Si un camino nuevo empieza
a vetar seguido, no es sólo un skip: apaga al proponente.

---

## 3. F2 — herencia de linaje

### El hallazgo (D1)

Probado llamando a las funciones reales del engine:

```
raíz=CONGELABLE  hijo=protegido    Helium, Arc, Vivaldi, Opera,
                                   Microsoft Edge, Code   → 6 de 10
```

`Helium` corre en esta máquina con 17 hijos y 4.95 GB. Apollo protege los
renderers y deja congelable la raíz que, al morir, se los lleva a todos.

**Causa.** `match_engine::FAMILY_ROOT_PATTERNS` (`match_engine.rs:41`) mezcla
dos clases de patrón: uno genérico para hijos (`" Helper"`, convención
universal de embebedores Chromium) y una **allowlist de marcas** para raíces
(`Brave`, `Google Chrome`, `Chromium`, `Electron`, `Safari`, `Firefox`, más
`Discord`, `Slack`…). Todo fork fuera de la lista queda invertido. VS Code
entra por accidente, porque sus helpers se llaman `Code Helper`.

**Causa raíz.** `safety.rs` no referencia `ProcessTree` ni una vez. Cada proceso
se juzga aislado. `resolve_root_pid`, `cascade_pids`, `app_group` y
`children_of` ya existen y ya se usan en el camino de aceleración — la
protección simplemente nunca pregunta.

### Decisión de diseño ya tomada por el usuario

**Herencia hacia arriba: siempre.** Si cualquier miembro de un `AppGroup` está
protegido contra daño, la raíz lo hereda. Eso vuelve innecesaria la allowlist de
marcas: `Helium` queda protegido por lo que *es* — raíz de una familia con hijos
protegidos — y no por estar en una lista. Arc, Vivaldi, Opera, Edge y el próximo
fork se resuelven solos.

**Hacia abajo: sólo dentro de apps de usuario con GUI.** Nunca en árboles del
sistema ni de infraestructura. Sin ese límite, un helper protegido blindaría los
18 procesos de una familia y Apollo dejaría de poder actuar donde debe.

```
Helium (app usuario, GUI)   -> arriba y abajo
launchd (sistema)           -> sólo arriba
```

### El precedente ya existe — extiéndelo, no construyas otro

`decide_actions.rs:562-596` ya camina la cadena de padres
(`MAX_PARENT_DEPTH = 20`) y propaga protección hacia abajo. Su propio comentario
dice: *"Name-substring alone misses children whose names don't inherit the
parent's name."* Es exactamente la tesis de esta fase, ya implementada — pero
**sólo para raíces hard-protected / infra / ML, nunca para apps de usuario**, y
usando padres crudos de `sysinfo`, no `ProcessTree`.

### La clave de familia correcta no es el nombre: es la ruta del bundle

`Foo.app/Contents/MacOS/Foo` (raíz) y
`Foo.app/Contents/Frameworks/Foo Helper.app/Contents/MacOS/Foo Helper` (hijo)
comparten el prefijo `Foo.app`. Eso resuelve Helium, Arc, Vivaldi, Opera, Edge y
cualquier fork futuro **sin allowlist y sin depender de ppid**.

Ya existe y ya se paga: `proc_taskinfo::is_app_bundle_path`
(`proc_taskinfo.rs:392`) / `is_user_app_bundle` (`:399`) — ~3 µs, un
`proc_pidpath` — cacheado por vida de proceso en
`CachedProcessIdentity.is_app_bundle` (`process_classifier.rs:81`). Extraer el
`.app` contenedor es una operación de cadena sobre un valor que el demonio ya
calculó.

Un bundle *identifier* real queda descartado: sólo se obtiene vía `lsappinfo`,
que es subproceso, ~5-10 ms, y **sólo para la app al frente**.

### Límites de `ProcessTree` que la implementación debe respetar

- Se reconstruye cada ciclo, pero la tabla de procesos se refresca de forma
  escalonada: hasta **~8 ciclos de retraso**.
- Los helpers XPC re-parentados a `launchd` **caen fuera** del árbol
  (`process_tree.rs:333`, condiciones de parada). `CoalitionTracker` sí los
  conserva, pero `family_of` cuesta **un syscall por PID** (~400 por llamada) y
  no tiene caché — inviable por ciclo.

### Hallazgo colateral a arreglar aquí

`ActionContext::is_foreground_family` está cableado a un veto real
(`action_policy.rs:735`: si `is_freeze_or_throttle(action) && ctx.is_foreground_family`)
pero en producción se pasa **hardcodeado `false`**: `decide_actions.rs:1408` y
`decide_actions.rs:1512`. Es una protección muerta que sólo los tests activan.

### Verificación

- **Matriz de familias**: para Helium, Arc, Vivaldi, Opera, Edge, Code, Brave,
  Discord, Slack y Spotify, raíz e hijos coinciden en protección contra daño.
- **Monotonía**: el conjunto protegido **nunca se reduce** al activar linaje.
  Comparación antes/después sobre la tabla de procesos real, no sobre fixtures.
- **Acotamiento**: la propagación hacia abajo no ocurre en árboles del sistema;
  `launchd` y familia no ganan miembros protegidos.

---

## 4. F3 — capacidad contra aceleración

### El hallazgo corregido (D3)

Mi afirmación original — *"Apollo no puede acelerar WindowServer"* — **era
falsa**, y conviene que lo sepas para no repetirla. Medí `can_boost`, que es un
solo carril. Hay dos:

- **Carril A** (`AccelerationLeaseBroker`, lease de `interaction_qos`) — sí
  consulta `can_boost`, en `daemon_cycle_tail.rs:1201/:1295/:1367`.
- **Carril B** (`RootAction::BoostProcess`) — el brazo de ejecución
  (`execute_actions.rs:741`, brazo `BoostProcess`) **no tiene ninguna guarda de
  protección**: sólo self-PID e identidad. `can_boost` no se consulta jamás en
  este carril. El comentario en `:747-750` lo dice explícito: *"display-critical daemons
  (coreaudiod, Dock, mediaserverd) are in protected_processes for
  freeze/throttle safety, but must be BOOSTABLE."*

Los dos carve-outs deliberados (`DecisionReason::DisplayPipeline` y
`CompositorPriority`) ya aceleran protegidos hoy. El problema conceptual ya
estaba resuelto en el código; el desajuste de listas era el defecto real, y ya
está cerrado en `0369c2c`.

### Qué queda por hacer

Separar `CapabilityMatrix` (freeze/throttle/ecore/purge — **pueden dañar**) de
`AccelerationEligibility` (boost / thread-QoS — **sólo pueden ayudar**).
`InterventionPolicy` ya tiene los siete booleanos; falta que los consumidores
pregunten por capacidad en vez de por el flag binario.

**Superficie muerta que esta fase debe limpiar o justificar** (auditado, sin
interpretación):

- `is_protected_with_confidence` — **cero llamadores**, incluidos tests.
- `can_ecore_demote`, `can_purge_hint` — **cero llamadores**.
  `allow_priority_demote`, `allow_memory_budget_pressure` — nunca se leen.
- `ProcessInterventionClass::MediaCritical` — **inalcanzable**: ninguna rama de
  `for_name` la devuelve.
- De 7 booleanos, **3 están vivos**. (`BuildTool` dejó de ser idéntico a
  `Normal` en F1; los demás siguen igual.)
- **21 reimplementaciones** en línea de una protección que ya existe en
  `safety.rs`, con semánticas divergentes de mayúsculas.
- `ExplorationGates.target_protected` se llena desde **tres oráculos distintos**
  (`is_protected_name`, `is_boost_forbidden`, `hard_protected_contains`) para un
  solo consumidor.
- `jetsam_control::apply_apollo_policy` / `JetsamClass` — sin llamador.

Antes de borrar cualquiera de estos: `grep` no basta. Ya me equivoqué dos veces
declarando algo muerto porque busqué el nombre equivocado.

### Regla de asimetría (no negociable)

- Linaje y modelos sólo **añaden** protección de daño. Nunca la quitan.
- Sólo **habilitan** aceleración. Nunca la fuerzan.
- Las listas duras siguen siendo el piso: ninguna inferencia baja de ahí.

Misma forma que el proyecto ya aplica al scorer — *"puede BLOQUEAR un
gate-accept pero NUNCA anular un gate-reject"*. `shadow_evaluator::OverrideDecision`
no tiene variante `OverrideAccept`: la asimetría la impone el tipo, no la
disciplina. Haz lo mismo aquí.

### Resultado observable

`WindowServer` y `coreaudiod`: freeze bloqueado **y** aceleración permitida,
demostrado con un test, no con un razonamiento.

---

## 5. F4 — daño y protección aprendida

### El hallazgo corregido (D4)

Mi afirmación original — *"ningún modelo consume daño"* — **también era falsa**.
El world model sí mide daño, y bastante bien:

- `WorldStateDelta` (`telemetry_medallion.rs:412`) lleva `fluidity`,
  `latency` —con el comentario *"Positive means perceptual latency worsened"*— y
  `stall`, junto a presión/energía/CPU/térmica.
- `utility_score(Responsiveness)` (`telemetry_medallion.rs:4724`) es
  `0.30·fluidity + 0.20·latency_health + 0.15·stall_health + …`
- `net_utility_delta` es **con signo**: un boost que hunde la fluidez produce un
  delta negativo que alimenta `ActionModelStats.utility_ema`.
- `assess_utility → DoNothingDominates` **ya es un veto duro** sobre
  `BoostProcess` (`daemon_dispatch_tick.rs:347` y `:365`, que empujan el veto a `vetoes`).

Lo que sí es cierto, y es más preciso: **el daño se mide y luego se tira en dos
fronteras.**

1. `causal_graph::observe_actuator_outcome` recibe la evidencia completa y la
   proyecta a `pressure_drop = -evidence.net_state_delta.pressure`
   (`causal_graph.rs:738`). Fluidez, latencia y stall se descartan ahí mismo. El
   grafo causal es estructuralmente de presión.
2. `OutcomeTracker` **nunca ve un Boost**: `ActionKind` sólo tiene
   `Throttle | Freeze | Memorystatus` (`learning_pipeline.rs:102-107`), y
   `outcome_action_from_root_action` (`learning_tick.rs:71-90`) devuelve `None`
   para todo lo demás.

Techo de granularidad: `stable_model_target` colapsa siete clases conocidas, así
que `boost:chromium-renderer` no distingue *cuál* renderer hizo daño.
`boost:WindowServer` sí es clave propia porque cae en `"generic"`.

Y el veto es **de un solo disparo y sin estado**: bloquea un dispatch, pero nada
escribe un hecho durable *"este proceso ahora está protegido"*.

### F4a — observacional

`ExperienceRecord` gana un término de daño: delta de `fluidity` y
`stall_fraction` en la ventana posterior a la acción, junto al `pressure_drop`
que ya guarda. `effective` deja de ser un booleano de una dimensión — una acción
que baja presión 0.05 y hunde la fluidez 0.30 es un intercambio malo, no un
éxito.

**Nada cambia de decisión**: sólo se registra y se publica. Hecho: los
deltas viven en experience memory / learned_state; `effective` no los
pliega. F4b sigue aplazado.

### F4b — actuante

Protección aprendida desde daño observado. **No se implementa hasta que F4a haya
producido episodios reales con marca humana.** Cualquier umbral elegido antes de
eso sería adivinado, que es exactamente el error que ya cometí tres veces.

Estado del dato al escribir esto: la captura larga
(`~/.apollo-audit/memory-episode-largo-*.jsonl`) tiene **0 marcas humanas**.
F4b no tiene fecha; depende de que aparezcan episodios marcados, no de que
alguien termine de escribir código.

Cuando llegue: reutiliza `PolicyRollbackGuard` / `RestoreQualityMonitor` para
que una protección aprendida que resulte mala se revierta sola.

---

## 5-bis. Revisión adversarial de F0–F4a (2026-09-05)

Cursor implementó F0, F2, F3 y F4a en `0aefc45`, `7c57ea2`, `e5d71a5`,
`b5b128e`. Los seis commits compilan solos, la suite queda en 4502/0 y clippy
sin errores. Lo que el pase adversarial encontró, con la medición al lado:

**Corregido en `9e79505` y `db5cd9a`:**

- *El veto de boost se bifurcó.* `is_boost_forbidden` se documenta como única
  fuente de verdad y matchea la lista dura por **subcadena**;
  `acceleration_permitted` llegaba por `InterventionPolicy::for_name`, que
  matchea **exacto**. De 554 nombres distintos en esta máquina, **27** que el
  reflex broker trataba como protegidos pasaron a acelerables:
  `com.apple.DriverKit-AppleBCMWLAN`, `BTLEServerAgent`, `logd_helper`,
  `securityd_system`, `DockHelper`, `mDNSResponderHelper`…
- *El linaje minusculizaba la política entera por proceso.* Pasar `None` como
  autómata hace que `classify_protection_canonical` haga
  `p.to_ascii_lowercase()` por patrón y por nombre. Medido sobre 732 procesos y
  104 patrones: **6.077 ms contra 0.239 ms**, mismos 285 vetos. El bloque
  completo de linaje: **5.26 ms → 0.39 ms** en caliente. Térmico y turbo lo
  pagaban dos veces, justo cuando la máquina ya está apretada.
- *`require_not_protected` seguía sin significar nada.* F0 hizo que `mediate()`
  leyera la bandera, pero sólo dentro de `if let Effect::SigStop`, y **ningún
  llamador de producción combina las dos cosas**: los tres que ponen la bandera
  mandan `SetMachPolicy{Background}` o `PurgeHint`, y el único que construye un
  `SigStop` usa `..Default::default()`. `damaging_effect_veto` ahora pregunta,
  por efecto, la capacidad que de verdad hace falta — y de paso les da primer
  llamador a tres de los booleanos que D6 listaba como muertos.

**Abierto, con evidencia:**

- **El linaje no hereda de la política aprendida en su sitio de producción.**
  `decide_actions.rs:606` llama `freeze_forbidden_pids(&lineage_samples, &[])`
  porque `decide_actions` no recibe `protected_patterns` en su firma. Con la
  lista vacía, el tier de política se salta entero: los 104 patrones de la
  semilla —`Claude` y `Antigravity` incluidos— no pueden **sembrar** el linaje.
  La familia de una app protegida sólo por semilla no hereda nada en tiempo de
  decisión; el bloqueo llega en `execute_actions`, por nombre, y de paso
  dispara la veda estructural de 3600 ciclos.
- **La puerta de exploración de boost sigue anclada a un oráculo de daño.**
  `daemon_dispatch_tick.rs:1399/:1439` pasó de `is_protected_name` a
  `damage_forbidden`. Medido: **37 nombres más bloqueados, 0 desbloqueados** —
  helpers de Brave/Cursor/Helium, agentes de Safari, helpers de audio. Es más
  conservador, pero va en dirección contraria a la tesis de F3: no poder
  congelar algo no debería impedir *experimentar acelerándolo*. Y
  `target_apple_owned` sigue sin carve-out, así que WindowServer y `coreaudiod`
  siguen fuera de la exploración de boost pese a ser el resultado observable que
  F3 prometía.
- **`withdraw_freeze` y `permit_boost` no tienen ningún llamador de
  producción** — sólo el test de contrato. El tipo asimétrico está bien
  construido; nadie lo usa todavía. Es el patrón de D6 reproducido por el
  arreglo que venía a quitarlo.
- **`d7bb337` mezcla 54 archivos y 16.030 inserciones bajo un solo mensaje**,
  incluidos `continuity.rs` y `survival_evolution.rs` completos. Compila y pasa,
  pero no es revisable como unidad.
- **`freeze_forbidden_pids` mete el PID 0** en el conjunto (el ascendente lo
  inserta antes de comprobar el corte). Inocuo —nada congela el PID 0— pero
  devuelve PIDs que no están en la tabla que recibió.

## 6. Trampas de este repo, en concreto

Cada una me costó una retractación o una hora.

**Una máquina ociosa no es evidencia.** Afirmé tres cosas estructurales leyendo
métricas de un host recién arrancado y ocioso. Las tres eran falsas: *"esta
máquina no hace swap"* (llegó a 861 MB con 64.296 swapouts), *"el modelo de
hazard nunca entrena"*, *"`compressed_memory_ratio` siempre es 0"* (llegó a
6.29%). `CLAUDE.md` lo dice explícito: Apollo está diseñado para estar callado
en una máquina ociosa. Leer "el contador está en 0" ahí mide el diseño
funcionando. Antes de escribir *"esto nunca dispara"*, pregunta si la afirmación
es de capacidad/aritmética (se resuelve en frío) o de comportamiento (necesita
la máquina bajo carga).

**`grep` de un patrón no prueba ausencia.** Afirmé que `overflow_guard.history.
events` era ilimitado. Es un ring buffer de 20 con `remove(0)`. Busqué
`truncate`, `retain`, `pop_front`. Es el mismo fallo que ya había cometido con
`causal_graph` y que ya había escrito como trampa conocida en el plan anterior.

**Los logs abarcan dos meses y 261 reinicios.** Un análisis por quintiles leyó
una tendencia falsa. Dentro de una corrida, la p50 es plana. Filtra por corrida
antes de mirar una serie.

**PIDs de fixture chocan con procesos reales.** El pid 401 es `loginwindow` en
esta máquina. Usa PIDs por encima de `PID_MAX` de Darwin en los tests.

**Los tests de integración comparten proceso.** Cualquier test que mueva un
global (`shadow_signals`) tiene que serializarse con un `Mutex` estático — mira
`BUILD_FLAG` en `protection_contract.rs`. Precedente del repo: `45d8a30`.

**Sin `timeout(1)` en este entorno**, y el `sleep` en primer plano está
bloqueado. Para esperar por una condición, usa Monitor.

**NotebookLM no es un gate.** Parafrasea con confianza y no atrapa huecos de
lógica en tu diff. Un sprint declarado cerrado con su visto bueno tenía 5 bugs
reales. Úsalo para contexto y citas, nunca para validar.

---

## 7. Lo que este plan no promete

Los defectos son estructurales y verificados, pero **ninguno tiene daño
observado**: `freezes_applied = 0` y `throttles_applied = 0` en la corrida
actual. Son bombas sin detonar, no incendios.

Y todo esto toca la capa que `CLAUDE.md` marca como la que nunca se recorta —
*"Apollo's defensive guards are the carve-out, never the chopping block"*. Cada
fase se cierra con evidencia mecánica o no se cierra.
