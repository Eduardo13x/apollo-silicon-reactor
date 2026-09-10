# Apollo Learning Integrity: auditoria y especificacion

Estado: PROPUESTA, no implementada por esta auditoria. Fecha: 2026-09-09.
Base revisada: `77a7faf73d3d` en `main`; comparacion desde `d51f5d2`.
Alcance: cambios de recuperacion Markov/Lab/Survival, sus consumidores,
persistencia, scheduler, Continuity y presentacion. No es una auditoria completa
de los mas de 200,000 renglones de Apollo.

## 1. Veredicto y evidencia

La implementacion avanzo, pero NO satisface todavia el contrato aprobado de
extremo a extremo. Hay correcciones reales, funciones parcialmente conectadas
y tests que comprueban presencia de texto sin demostrar comportamiento.
No hace falta otro motor de IA: hacen falta identidad historica separada,
evidencia tipada, vida completa de trabajos y un camino critico acotado.

Observacion de produccion, solo lectura, durante esta revision:

| Dato | Valor |
|---|---|
| build_commit | 77a7faf73d3d, coincide con el codigo revisado |
| cycles / p95_cycle_ms | 1373 / 38 ms |
| Continuity | protected / media-active |
| canary_enabled / canary_intent | false / unset |
| Markov pasivo | 16 resueltos, 4 hits, 5 wrong-app, 7 timeout, 4 late hits |
| Markov actuacion | 0 aplicados; contexto conserva 437 trials y reliability 0.16875 |
| Survival | 64 episodios, 0 estrategias, 0 simulaciones enviadas |
| Survival estado | recovering, pending=true |

La captura prueba la version instalada y el bloqueo actual, NO que todos los
ceros de produccion provengan de un solo bug. Continuity esta bloqueando trabajo
opcional legitimamente en esa muestra. No se desactivo ninguna proteccion.

Correcciones que si se conservan: el predicado cache-only ya se consulta antes de
la oferta, el runtime compara la key antes de gastar el permiso, los tombstones
se recorren cada ciclo y estan acotados a 32, la severidad de stutter usa los
umbrales del detector, y los cambios de tests de latencia no ampliaron el gate
de produccion. No se propone deshacer estos avances.

Verificacion ejecutada:

```text
protection_contract:       9 passed; 0 failed
survival_evolution_contract: 60 passed; 0 failed
adversarial audit probes:   0 passed; 7 failed
```

Las siete pruebas fallidas son contraejemplos nuevos del contrato pedido, no
fallos de los 69 tests existentes. Codigo reproducible: [probes](../../reviews/2026-09-09-learning-recovery-probes.rs).
Se ejecutaron con `rustc --test`, enlazando la biblioteca compilada, sin editar
fuentes de produccion. Cargo recompilo y ejecuto los 69 tests enfocados; no se
corrio toda la suite ni se compilo/desplego otro release durante esta revision.

Graphify: se consulto el grafo existente (9715 nodos), que tenia lineas antiguas.
Para estas rutas se extrajo AST actual de 14 archivos: 1389 nodos, 4602 aristas.
Las aristas sugieren rutas; cada hallazgo se contrasto con codigo real. El grafo
no demuestra por si solo ausencia de llamadas Rust indirectas. La extraccion
temporal esta en `/tmp/apollo-audit-20260909/current-ast.json`.

## 2. Hallazgos priorizados

P1 significa integridad/funcionalidad importante; no implica crash del sistema.
P2 significa correccion, diagnostico o costo que debe cerrarse antes de promover.
Los hallazgos distinguen regresion, omision del plan y deuda previa.

### R1 - P1: backlog restaurado invisible al scheduler

`survival_evolution_tick.rs:760` informa pendiente solo si la seleccion en memoria
existe. `value_scheduler_tick.rs:923` exige ese pendiente para conceder permiso.
`survival_evolution.rs:2633` reconstruye la seleccion exclusivamente desde
`take_simulation_request_for_identity`, DESPUES del permiso. Tras restart se
restauran episodios, pero no la seleccion: dependencia circular.
Tambien ocurre tras agotar una seleccion sin dejar el siguiente episodio visible.
Reproduccion: `adversarial_restored_backlog_is_visible_before_a_permit` falla.
El test actual de restart llama directamente a `take_simulation_request`, saltando
precisamente la condicion que usa el daemon. Omision de `e4a00bb`.

### R2 - P1: una demora normal vuelve a apagar la seleccion

`survival_evolution.rs:2708` limita a dos revisiones la identidad HISTORICA de
la cicatriz. Si Continuity demora el permiso, `take()` descarta esa seleccion.
La historia sigue en disco, pero el scheduler vuelve al bloqueo de R1.
Reproduccion: revision de cierre 40, permiso fresco 60, mismo contexto: rechazo.
El test `a_stale_permit_beyond_the_freshness_window_is_still_refused` codifica una
regla distinta del plan: confunde edad del archivo con edad del permiso.

### R3 - P1: el consejo historico desaparece en N+1

`survival_evolution.rs:3544` exige advice.identity == request.identity y la misma
generacion. La solicitud nueva usa identidad actual, pero copia consejos de la
cicatriz. En N+1 el simulador ignora los consejos y devuelve available_mask=0;
el receptor compara ese mask con el solicitado y puede rechazar todo el resultado.
Reproduccion: advice World+causal valido en el episodio, permiso en revision
siguiente: consumed_mask=0. Los tests positivos mantienen artificialmente la
misma revision para captura, cierre y dispatch. Omision al arreglar N+1.

### R4 - P1: terminar a tiempo no evita el rechazo; se recalcula en el loop

`survival_evolution_tick.rs:1162` sigue pasando la hora de RECEPCION a
`accept_simulation_result`; `survival_evolution.rs:2759` la compara contra el
deadline de 1 segundo. `completed_mono_ms` solo corrige el contador de costo.
La marca del worker suma duracion a captured_mono_ms, omitiendo espera en cola.
Ademas `survival_evolution.rs:2777` vuelve a ejecutar `simulate_request` completo
en el hilo principal, con beam search y ablaciones. Esto viola el objetivo de
recepcion acotada aun si hoy el p95 general es bajo.
Reproduccion: busqueda <1 s, recepcion 1500 ms despues en revision compatible:
rechazo. El timestamp de finalizacion quedo parcialmente conectado en `00fac34`.

### R5 - P1: la calibracion pasiva sigue escribiendo autoridad de actuacion

`daemon_markov_tick.rs:613-621` omite timeouts, pero hits y wrong-target PASIVOS
siguen llamando `record_prewarm_outcome_with_context`. Ese metodo escribe los
mismos trials/reliability usados por `prewarm_admission`. No existe todavia una
separacion efectiva destino/timing/resultado aplicado.
La ruta real crea una lease aun con members vacios (`:1294`); su posterior
resolucion tambien puede alimentar calibracion sin una mutacion aplicada.
La cuarentena ya no se extiende en cada miss mientras sigue dentro del plazo,
pero un fallo pasivo al expirar puede volver a entrar sin una prueba real.
Confirmado por flujo de llamadas, no por forzar acciones en produccion.

### R6 - P1: la migracion nueva no se aplica a la version que sustituye

`focus_markov.rs:45` conserva PREWARM_CALIBRATION_SCHEMA=2, igual que d51f5d2.
El archivo ya escrito con schema=2 evade el bloque de democion en `:882`.
Reproduccion: fixture schema=2 con 500 hits mezclados carga como Ready, no Probe.
La prueba nueva usa schema-1, por eso pasa sin probar el upgrade real.
Es una omision de la migracion de `d76d822`, no motivo para borrar transiciones.

### R7 - P2: la adaptacion por recencia solo existe en el nombre del test

`focus_markov.rs:476-483` sigue usando counts historicos para seleccionar destino.
Hay EWMA de dwell, pero no pesos de destino con semivida 32/prior 4.
El test agregado compara 32 viejos contra 48 nuevos; tambien pasa con puro count.
Reproduccion: 1000 historicos y 48 nuevas transiciones mantienen Terminal sobre
Browser. Hace falta una prueba que el algoritmo anterior NO pueda pasar.

### R8 - P2: confidence_within_ttl se publica pero no gobierna admision

`daemon_markov_tick.rs:945` calcula el TTL y `:989` publica confidence_within;
los gates continuan comparando pred.probability. El TTL aplicado puede reducirse
despues a 12 s (`:1264`), distinto al usado por la metrica y el estrato experimental.
Destino probable no significa llegada probable durante la lease. `df627b1` fue
telemetria, no el cambio de admision del plan.

### R9 - P1: los dos brazos pueden pertenecer a politicas diferentes

`micro_canary.rs:529` empareja familia/key/stratum, sin comprobar policy_version,
action_class, variante ni horizonte real. La version del primer brazo queda
registrada como si describiera ambos. Reproduccion: abrir con policy=1 y ofrecer
policy=2 devuelve el complemento del mismo experimento. Deuda previa no cerrada.
No se demostro contaminacion Gold en produccion; se demostro el fallo del contrato
de entrada que debe impedirla.

### R10 - P2: la intencion no es transaccional ni contiene familias

`socket_handler.rs:694` cambia el estado antes de persistir; si falla el disco
solo escribe warn y devuelve Ok. Un `off` puede perderse tras restart porque el
archivo viejo conserva On. `canary_intent.rs` no versiona ni limita lectura ni
persiste familias; `MicroCanary::enable` sigue habilitando Markov y QoS.
El despliegue actual no inicializo la eleccion Markov-only: prod dice unset.
`main.rs:6740` relee y parsea ese archivo cada ciclo dentro del lock de metricas.
La persistencia funciona en el caso feliz, pero no cumple la politica aprobada.

### R11 - P2: backpressure y observabilidad no cierran el contrato de costo

`survival_evolution_tick.rs:1230` clona el historial antes de saber si el writer
esta disponible. `daemon_helpers.rs:267` compacta/serializa ANTES de consultar
pending; el writer vuelve a compactar al escribir. Un archivo acotado no implica
un costo bajo por ciclo. No se atribuye el p95 actual a este camino sin medirlo.
NoViableCandidate devuelve false y se cuenta como stale/cancelled; completed solo
cuenta estrategias. Los nuevos campos tampoco tienen consumidores en dashboard
(busqueda directa de los nombres publicados). Falta separar terminado, valido,
sin candidato, obsoleto, rechazado y error.

### R12 - P1 condicional: proteccion de medios debilitada por evidencia negativa

`5e369be` hace que `continuity.rs:161` ignore device-running. Desde root la senal
directa suele no estar disponible; queda la heuristica coreaudiod CPU >=1%,
calibrada en una sola maquina. Audio real por debajo del umbral, CPU submuestreada
o proceso ausente no demuestran silencio. En ese caso el nuevo OR puede dejar
de proteger por medios tras la histeresis. NO se reprodujo una interrupcion real
en esta auditoria: es un riesgo de regresion que requiere matriz de dispositivos,
M1/M4, Bluetooth y permisos. No debe arreglarse ignorando mas gates para que Markov
avance. La solucion propuesta diferencia Quiet probado de Unknown.

## 3. Arquitectura recomendada

Conservar los motores y el unico arbitraje. No agregar otro scheduler, broker,
framework de agentes, actuador ni dependencia. Dos fronteras conceptuales:
HISTORIA para aprender; PERMISO ACTUAL para gastar recursos o actuar.

```mermaid
flowchart TD
    W[WorldStateSnapshot fresco] --> C[Continuity + privacidad + presupuesto]
    W --> O[Resolver observaciones Markov]
    O --> T[Destino y timing sin autoridad de actuacion]
    H[Cicatrices locales versionadas] --> P[Seleccion pendiente antes del scheduler]
    P --> V[ValueScheduler existente]
    C --> V
    V --> J[Permiso fresco + SurvivalJobKey]
    J --> S[Worker cancelable: busqueda y validacion]
    S --> R[Recepcion acotada; no re-simular]
    R --> B[Estrategia Bronze historica]
    T --> A[Propuesta cache-only con TTL final]
    B --> A
    C --> A
    A --> L[Canary: MatchKey exacta y 1% elegible]
    L --> X[Arbitraje y actuadores existentes]
    X --> D[DecisionLedger y receipts reales]
    D --> Q[Par comparable; cierre; Gold atribuible]
    Q --> WM[World Model + medallones + AIS]
```

### 3.1 Contratos de Survival

Evolucionar las estructuras existentes, no crear identidad paralela para cada
modelo. `SurvivalJobKey` serializable/versionada:

```rust
struct SurvivalJobKey {
    episode_id: u64,
    simulator_version: u32,
    content_digest: u64,
    execution_generation: u64,
}
enum SimulationProcessing {
    Pending,
    Generated { simulator_version: u32, content_digest: u64 },
    NoCandidate { simulator_version: u32, content_digest: u64 },
}
```

Digest determinista del contenido numerico normalizado, origen y consejo; no
DefaultHasher aleatorio ni PID/titulo/ruta. Canonicalizar orden antes de hash.
El digest detecta cambios, no es una firma criptografica de confianza.
Conservar metadata de origen (InstallationId y contexto de capacidades) separada
de WorldIdentity. Origen incompatible/censurado es descriptivo, no backlog elegible.
Legacy sin procedencia conserva historia, no autoridad ni elegibilidad inferida.

Preparar seleccion al restaurar, cerrar, cancelar, resolver y cambiar capacidades,
ANTES de publicar pending. Escaneo inverso de <=64 episodios; como maximo uno
seleccionado y uno en ejecucion. Elegir el mas reciente elegible no procesado para
esa version/digest. Nuevos ciclos NO envejecen el archivo; envejecen el permiso.
Las estrategias generadas se deduplican por version+digest+episodio, no por hora.

En dispatch, capturar identidad actual y permiso vigente. Conservar advice con
su identidad historica y validarlo contra la cicatriz que lo contiene. No reescribir
su origen como si fuera una observacion nueva; siempre Bronze. Cambiar el simulador
habilita reprocesar una vez bajo presupuesto; cambiar version sin cambio real no
es una estrategia de entrenamiento.

### 3.2 Worker y recepcion

Usar reloj monotono compartido/Instant local real para submitted, started,
finished y received. La duracion de ejecucion es finished-started, espera de cola
started-submitted y demora de recepcion received-finished. No fabricar finished
sumando ejecucion al instante de envio.

Deadline de trabajo: 1 s desde el dispatch, incluyendo cola; un worker que termino
dentro de ese plazo no falla porque el loop lo recogio despues. Frescura del
resultado: <=2 revisiones respecto al dispatch, ademas de coincidencia estricta
de epoca, sesion, capacidades y demas limites actuales. Registrar ambos relojes.

Un token de generacion se revisa antes de empezar y entre expansiones/ablaciones.
Presion, sleep, pause, revision incompatible o cancelacion invalidan el trabajo;
el episodio vuelve a Pending. Cancelar un permiso no significa que el hilo ya
termino: no perder el seguimiento del worker hasta su ACK/completion.
Una completion vieja nunca ocupa indefinidamente la ranura del resultado nuevo.
Mailbox acotado a uno con reemplazo por generacion vigente; nunca bloqueo del loop.

Comparar key antes de tomar permiso en runtime Y engine. Receptor comprueba
identidad, reloj, catalogo, <=4 pasos, <=32 candidatos, valores finitos, rangos,
mascaras y digest esperado. La busqueda y su validacion determinista viven en
worker/tests; recepcion no ejecuta beam ni JSON. Resultado tipado:
StrategyAccepted, NoCandidateAccepted, Rejected(reason). Los dos primeros completan
trabajo; solamente el primero aumenta estrategias. Simulacion no produce Gold.

### 3.3 Markov: tres estimadores, una procedencia por observacion

Extender schema 2 a 3. Transiciones y dwell se conservan. La calibracion mezclada
schema<=2 se archiva una vez; ninguna cuenta vieja inicia Ready. Repetir carga
schema3 es idempotente. Limitar tambien mapas legacy y validar NaN/rangos/tamanos.

Separar metodos y estados:

```rust
enum ForecastOutcome { OnTime, WrongTarget, Late, Censored }
// Destino/timing: solo observaciones, nunca toca actuation calibration.
// Actuacion: exige DecisionId + receipt aplicado + ventana atribuible.
// Gold: exige par real comparable, no solo que el usuario abrio una app.
```

Cada prediccion tiene ID local monotono y una sola resolucion terminal. Al vencer
el horizonte sin transicion queda LatePending, maximo 32 seguimientos/60 s.
Al llegar target dentro de gracia: Late; otra transicion: WrongTarget; expirar
gracia o perder sesion/frescura: Censored. El reloj se comprueba antes del target:
una llegada despues de la gracia no se convierte en Late. Eviccion se cuenta como
censura. Procesar en cada ciclo sin depender de una segunda lease activa.
Los contadores diagnosticos de timeout pueden incrementarse antes del cierre,
pero no duplican muestras terminales ni authority. Timing incorpora horizonte
incumplido; destino solo acierto/error cuando se observo una transicion interpretable.

Una lease sin efecto no alimenta actuacion; conserva evento NoOp/censura y libera
reservas. La actuacion real y su calidad se distinguen del acierto de destino.
Quarantine_until solo cambia al entrar por evidencia REAL suficiente o al fallar
un probe realmente admitido/aplicado. Passive/blocked/NoOp no lo prolongan.

Destino reciente: en cada transicion DEL origen, decaer sus <=30 pesos por
`2^(-1/32)` y sumar 1 al destino observado. Prior historico total <=4 observaciones
equivalentes distribuido por frecuencia historica. Normalizar ambas masas para
predict/predict_top_n. No decaer por tick, tiempo de CPU ni cambio de otra app.
Empates deterministas. Conservar counts como historial, no como peso dominante.

Resolver TTL final una vez (incluida reduccion a 12 s), calcular confidence_within
con ese TTL y usar el mismo valor en gate, intent, estrato, lease y status.
Conservar floors actuales [0.50,0.54], limites temporales y todos los resource gates.
No bajar probabilidad para completar pares.

### 3.4 Canary y pares comparables

Evolucionar `canary_intent.json` a schema1 con intent Unset/On/Off, familias
habilitadas (catalogo cerrado MarkovCacheOnly/InteractionQosProtocol) y revision.
No conservar bursts en disco. Archivo <=4 KiB, 0600, lectura solo al boot o cambio
explicito; default/corrupcion fail-closed. Migracion legacy conserva Off; On legacy
se restringe a Markov cache-only para esta entrega, sin sumar autoridad.

Un cambio On solo entra en memoria tras escritura transaccional confirmada;
Off deshabilita inmediatamente por seguridad e intenta persistir. Si falla devuelve
error explicito `disabled-in-memory-not-durable`, nunca Ok; no autorizar restart
desatendido de esta entrega sin verificar Off durable. Reutilizar writer atomico
existente con temporal exclusivo, rename, permisos y sync. Serializar actualizaciones;
no hacer I/O con el lock global de metricas ni lectura repetida en main.

Durante el despliegue aprobado inicializar Markov-only al 1% SOLO si intent=Unset;
Off persistido prevalece. Exigir tambien experiments.enable y gates completos:
Nominal, presion fisica fresca <0.55, termica nominal, identidad actual, privacidad
conocida, sin contexto sensible/medios y presupuesto. No auto burst.

```rust
struct PairMatchKey {
    context_hash: u64,
    policy_version: u32,
    action_class: ActionClass,
    family: ActuatorFamily,
    arm: ExplorationArm,
    horizon_ms: u64,
    capability_revision: u64,
    session_revision: u64,
}
```

Igualdad exacta en todos los campos y canonical action key; maximo uno por familia,
dos globales, horizonte actual 240 ciclos. La identidad del PID se revalida en cada
brazo; no requiere mismo PID entre dos oportunidades, si misma clase/contexto y
misma intervencion. Usar fingerprints locales, no guardar nombres o rutas nuevas.
Treatment necesita receipt cache-only realmente aplicado, sin QoS/unfreeze/otras
mutaciones. No-op, failure, periodo contaminado, rollback incompleto o conflicto:
Censored(reason). Control exige withholding confirmado. Ocho pares Markov causales
siguen siendo distintos de ocho QoS protocolo; Natural/Shadow no cuentan.
Una ganancia negativa puede informar seguridad/calibracion, no credito AIS positivo.

El 1% se aplica a oportunidades admitidas, no a todos los ciclos ni predicciones.
Mantener cooldowns existentes y publicar el denominador: no prometer ocho pares en
una tarde. No duplicar loterias o reservas experimentales; una oportunidad tiene
una sola correlacion, un propietario y un terminal en Ledger.

### 3.5 Continuidad y medios

No convertir device-open en playback, ni low CPU en silencio demostrado.
Usar MediaEvidence {Active, Quiet, Unknown} con fuente y frescura del snapshot.
CPU de coreaudiod puede aportar evidencia positiva; por debajo del umbral no
aporta evidencia negativa concluyente. Datos ausentes/obsoletos permanecen Unknown.
Antes de sustituir el OR actual, comprobar cobertura del adaptador de sesion en
Bluetooth, salida USB, browser pausado y reproduccion real sin leer audio.
Unknown bloquea acciones disruptivas y experimentos sensibles; nunca habilita
purge/freeze para obtener datos. Mantener histeresis de 30 s y gates de emergencia.
No capturar contenido de audio, ventanas ni texto como parte de esta correccion.

## 4. Eficiencia y sostenibilidad

1. Receptor Survival O(H*C), como maximo 128 comparaciones de catalogo con H<=4,
   C<=32, sin search/serializacion/sensores. No se promete complejidad subcuadratica
   de TODO Apollo: se acotan los costos concretos de estas rutas.
2. Backlog O(E), E<=64, solo en transiciones del inventario; no escaneo global
   de procesos por cicatriz. Un pendiente + un worker en vuelo.
3. Ranking worker: calcular score UNA vez por secuencia, conservar desempate total,
   seleccionar mejores B=8 por heap acotado O(H*B*C*log B) mas evaluacion; ablaciones
   <=6 fuentes. Sustituir ordenamiento completo solo tras equivalencia exacta del
   ganador y listas en tests; si cambia semantica, mantener sort en este release.
4. No mantener 2 MiB clonados por cada intento fallido. Reservar slot de checkpoint
   ANTES de crear snapshot, coalescer revisiones y mover compaccion/serializacion al
   writer utility. Receipt de seguridad conserva su persistencia separada.
5. Confirmar revision persistida con ACK durable, no con exito de enqueue. Fallo de
   disco conserva dirty, retry con backoff <=60 s; shutdown flush acotado 2 s.
6. Recencia Markov O(destinos del origen), <=30; tombstones O(32). No nueva
   enumeracion, serializacion ni actualizacion de pesos en cada tick sin transicion.
7. Reutilizar buffers de candidatos/frames cuando la medicion lo justifique.
   No crear indices globales, caches sin limites, nuevos servicios ni GPU obligatoria.
8. Contadores numericos en runtime; dashboard formatea fuera del loop. Metricas
   existentes se preservan y campos nuevos usan serde(default).

Presupuesto de aceptacion incremental: receptor p95 <1 ms; p95 daemon <75 ms y
<10% de regresion contra baseline comparable; CPU idle delta <0.5 puntos de un core;
RSS adicional <32 MiB; historico <=64 episodios/32 estrategias/2 MiB. Ademas conservar
los presupuestos mas restrictivos del Continuity/Fabric existente. Idle absoluto
<1% sigue siendo meta del gate de continuidad, no se declara probado por una captura.
No atribuir mejoras a menor complejidad sin medir CPU, wall time y condiciones de carga.

## 5. Diagnostico y pruebas de aceptacion

Status: backlog elegible/descriptivo, selected/inflight, version/digest, submitted,
worker_finished, accepted_strategy, accepted_no_candidate, rechazados por key/edad/
deadline/origen/catalogo, queue_wait/run/receive/validation_us y ACK de persistencia.
Markov: destination trials/hits, timing ontime/late/censored, actual effects, no-op,
quarantine_until y causa; confianza dentro del TTL FINAL. Canary: configured intent,
effective enabled, familias, opt-in y blocker exacto. Dashboard compacto pero explicito;
no solo agregar campos sin consumidor ni contar cancelled como stale.

Matriz obligatoria: 8/16/32 GiB; reinicio; awake/sleep; pause/resume; permiso N+1/N+20;
cap/session/process revision; local/foreign/corrupt/legacy; 64 episodios y 32 estrategias;
worker lento/cancelado/muerto/resultado fuera de orden; mailbox saturado; NoCandidate;
pressure/media/stale sensor; PID reciclado; cache-only NoOp; canary Off y disco lleno;
ocho pares Markov buenos, QoS, Natural y pares negativos; comparabilidad de TTL/politica;
historia dominante con cambio de habitos; late tras grace; clocks controlados.

Se conservan los 69 tests existentes salvo los que fijan el contrato erroneo de edad
historica; sustituirlos por tests de permiso obsoleto y archivo historico valido.
Las siete reproducciones deben pasar, con fixture local explicitamente compatible
para las pruebas de backlog. Tests conductuales cruzan scheduler/runtime/engine;
include_str/contains son lint de conexiones, no prueba principal de integracion.

## 6. Entrega y no objetivos

Implementar mediante los commits del [plan](../plans/2026-09-09-learning-integrity-plan.md).
Una integracion final: suites enfocadas, review adversarial unico, workspace y
E2E, fmt/diff, build portable oficial y deploy guardado. No compilar/reinstalar
por cada microcambio. M1/M4 comparten arquitectura, no perfiles heuristicas por nombre.
El gate de build verifica manifest/hash/feature runtime; no reutilizar target/release.

Antes del deploy capturar baseline fresco; despues comprobar version, launchd,
socket, context-agent y 1000 ciclos con condiciones comparables. Si no hay ventana
elegible real, marcar validacion operacional pendiente; no forzar crisis o quitar
Continuity. Un replay de 1000 ciclos no sustituye 1000 ciclos de produccion.
AIS fresco no dispara rollback; crash, corrupcion, actuacion insegura o regresion
sostenida si. Guardar estados/versiones antes de migracion y probar rollback legible.

No objetivos: nuevo modelo neuronal, subir AIS artificialmente, forzar uso GPU,
nuevos actuadores privilegiados, borrar aprendizaje, reescribir main por completo,
limpiar los warnings historicos indiscriminadamente o prometer cero stutter externo.
