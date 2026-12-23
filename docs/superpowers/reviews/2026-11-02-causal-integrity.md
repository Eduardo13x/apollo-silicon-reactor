# Apollo: integridad cognitiva y causal

Fecha: 2026-11-02. Rama inspeccionada: `cursor/gold-distill-daemon-worker`.
Base: `8710c9b` mas el arbol de trabajo preexistente, conservado sin reset.
Este informe describe cambios de codigo; no una mejora demostrada en produccion.

## Alcance y evidencia viva

Solo se consultaron `metrics`, `capabilities` y `version` mediante IPC de lectura.
No hubo sudo, cambio de permisos/configuracion, reinicio, deploy ni promocion RSI.
Las pruebas de integracion usan instancias dry-run y sockets temporales.

Baseline: epoca `1793656314764606505`, ciclo 4667, p95 48 ms,
cero fallos de ciclo. Actuacion: 79 aplicaciones, 77 reversiones TTL,
28 fallos clasificados QoS/permiso/no reintentables. El ultimo identifica
`chromium_ecore`, errno 1 y `task_for_pid: kern_return=5` sobre un renderer.
Root y `can_taskpolicy=true` no garantizan un task port sobre cada proceso.

No fue posible reconstruir individualmente los 27 fallos del snapshot antiguo:
el journal requiere permisos no disponibles. La clasificacion agregada actual
es evidencia suficiente de una restriccion presente, no de la causa de cada
evento historico. No se eludieron SIP, TCC, sandbox ni task-port restrictions.

RLCD no esta completamente detenido: baseline con 4 registros, 1 maduro,
16 observaciones Gold y 83 matches maduros. Los matches repetidos no son
registros independientes. Ultima evidencia: `boost:cloudd`, Gold/observed,
sin autoridad, expected ausente. Saved: 0 Wh.

## Mapa del pipeline real

```text
Sensores existentes / context agent / WebFlow
  -> process snapshot + RuntimeMetrics + SignalIntelligence
  -> ValueSchedulerTick: calidad, Event Mesh, features, WorldStateSnapshot
  -> main: UnifiedState (regiones + disponibilidad + identidad)
       |-> targeting / teachers -> nominaciones existentes
       |-> JEPA: adaptador separado desde RuntimeMetrics -> forecast asesor
       |-> WM / causal / Markov / MPC / NARS: apoyo con autoridad propia
  -> CognitiveRuntime / heads -> decision y materializacion
  -> Continuity + safety + identidad + admission + presupuesto + cooldown
  -> action queue / dispatch / actuadores existentes
  -> receipt -> EffectLedger (TTL/rollback) + DecisionLedger (DecisionId)
  -> TelemetryMedallion: ventanas y cambios medidos
       |-> observacion no identificada: Silver, sin autoridad causal
       |-> Lab: brazos comparables -> PairGold, ruta separada
  -> aprendizaje autorizado / calibracion / RLCD / WM
  -> EvidencePromotionStore vigente -> guardas RSI -> MutationAuthority
```

No es cierto que todos los expertos consuman ya una unica representacion:
JEPA recibe RuntimeMetrics y main combina varias fuentes. El grafo Graphify
existente ayudo a localizar relaciones; sus aristas se verificaron contra el
codigo porque el indice no representa necesariamente el ultimo arbol sucio.
Los heads actuales usan identidad/frescura del estado; esto no demuestra que
hayan absorbido y utilicen todos los valores latentes aprendidos por JEPA.

## Defectos confirmados y correcciones

| Defecto | Evidencia / antes | Comportamiento corregido |
| --- | --- | --- |
| Boost de compositor por carga absoluta | WindowServer CPU >20% producia nominacion sin backlog observado | Eliminada solo esa regla; permanecen foreground, wait graph y soporte de pantalla ante swap |
| Integracion energetica con tiempo invalido | dt negativo se convertia en una ventana minima positiva | Validacion del dt original; canales no finitos no borran energia acumulada |
| Ahorro ficticiamente atribuible | watts estimados previos a actuar se acreditaban durante 30 s | Eliminado el caller productivo; no se inventa un contrafactual |
| Refuerzo por coincidencia | descenso de potencia del paquete mas outcome de presion generaba reward | Eliminada esa inyeccion causal no identificada |
| Gold antes/despues sin control | calidad de extremos y EMA de deriva bastaban | Maximo Silver para esta ruta; cambios brutos conservados, sin autoridad/CalGold/RLCD causal |
| Ventanas contaminadas | una accion anterior aun abierta no contaminaba la siguiente | Solapamiento marcado en ambas direcciones; muestra interior invalida queda latcheada |
| Medicion tardia | extremo favorable posterior podia cerrar el horizonte | Censura explicita por DecisionId, no retemporizacion; tambien ante evento anticipado tras interior invalido |
| Restauracion de autoridad no consumida | pending distill/outboxes podian reproducir Gold observacional | Degradacion a Silver conservando medicion y join; sin nueva calibracion ni replay de autoridad |
| Presion stale reinterpretada fresh | feature numerica finita se republicaba como reciente | Calidad original conservada hacia Event Mesh, features y regiones Unified |
| Ausencia confundida con cero | OOM ausente, RAM total cero o WindowServer ausente | Unavailable/None; cero observado sigue siendo un dato diferente |
| JEPA describia proxies como sensores | exito de imaginacion como GPU; p95 del controlador como latencia humana; TTL acumulado como QoS | GPU fisica disponible, latencia de usuario separada, estado QoS vivo; entradas invalidas producen abstencion |
| Reinicio temporal JEPA | ciclo previo persistido hacia una epoca nueva | Reset explicito de relojes/ventanas/forecast, no de pesos ni historial cerrado; warmup de muestras de la nueva epoca |
| Forecast retenido tras perder sensores | el ultimo forecast permanecia consultable | Invalidacion en Core y WM al censurar el gap; no entrenar con rellenos |
| RSI por contador historico | accepted_total mayor que consumido no prueba vigencia | Seleccion por evidencia vigente y secuencia concreta; consumo tras commit exitoso |
| Renumeracion al restaurar RSI | filtrar un registro corrupto podia renumerar otro ya consumido | Secuencias preservadas; desconocidas/duplicadas quedan descriptivas sin autoridad |
| Promocion legitima no publicada | el cache WorldModel esperaba el siguiente bloque de muestras pasivas | Cambio de confianza publica nueva revision inmediatamente; batching observacional intacto |

No se cambiaron floors, TTL, perfiles, permisos ni umbrales de seguridad para
obtener mas actuaciones. No se anadio ningun actuador, servicio o dependencia.

## Unidades, signos y autoridad

| Dato | Unidad / orientacion | Lo que no demuestra |
| --- | --- | --- |
| Potencia fisica del paquete | W; energia integrada W*s/3600 = Wh | Consumo exclusivo de Apollo ni ahorro causado por una accion |
| CPU de WindowServer | porcentaje, puede superar 100 segun contabilidad | Desperdicio o necesidad de boost |
| Presion | fraccion [0,1], con frescura explicita | Que menos siempre sea mejor o que swap usado sea crisis |
| GPU JEPA | porcentaje IOReport /100 | Probabilidad de exito de una simulacion |
| Latencia de usuario JEPA | ms medidos /1000, acotado | p95 del ciclo de control |
| p95 de control JEPA | ms /200, feature separada | Latencia de una pagina o fotograma |
| Delta de estado | after-before; recursos positivos empeoran, fluidity positiva mejora | Efecto atribuible sin control |
| Score de objetivo | combinacion normalizada; mayor es mejor | Porcentaje fisico ni porcentaje de ahorro |
| S/H/AU | utilidad normalizada con costo de accion; positivo mejora el proxy | Beneficio causal o Wh reales por si solos |
| MAE/cobertura | dependen de modelo, objetivo y horizonte | Confianza estadistica suficiente con n=2 |

`raw_utility_delta` sigue siendo cambio observado; `net_utility_delta` resta
una EMA historica descriptiva. Por compatibilidad esos nombres siguen presentes:
ni la resta ni `UtilityDecomposition` identifican el efecto causal. La autoridad
se controla aparte. Expected ausente permanece ausente; no equivale a cero.
La utilidad conserva la penalizacion existente por degradacion UX; no se hizo
una reponderacion especulativa de watts contra porcentajes.

Predicted Benefit: salida previa del modelo con objetivo/horizonte.
Observed Change: medicion del estado, aun si favorable o negativa.
Attributable Benefit: requiere control comparable y atribucion valida.
Net Benefit: ademas requiere costos medidos/alineados, no solo proxies.
Confidence: calidad e incertidumbre; no sustituye los requisitos anteriores.
En esta entrega no se acredita ahorro neto cuando esos requisitos faltan.

## Elegibilidad de actuacion

| Objetivo / via | Requisito | Si falta |
| --- | --- | --- |
| Cualquier proceso | identidad viva, autorizacion, safety, Continuity y budget | bloquear, no retarget ni fabricar exito |
| Proceso protegido / foreground / multimedia | restricciones especificas de familia | ningun boost autoriza freeze o throttle por implicacion |
| WindowServer | oportunidad contextual valida, no CPU alta aislada | no nominacion load-only |
| QoS de tarea/hilo | task port y policy admitidos realmente por macOS | primer error nativo conservado; bloqueo conocido por identidad |
| Renderer con task port denegado | evidencia de capacidad por objetivo | no asumir que root permite la operacion; no bypass |
| PID reciclado / exec / exit | identidad de proceso coherente | invalidar cache/actuacion anterior |
| Freeze/purge/sysctl/memorystatus | rutas deliberativas y autoridades actuales | no acceso adicional desde JEPA/Survival/RSI |

La cache acotada de permisos y las reversiones tipadas pertenecen al trabajo
preexistente, preservado y cubierto por la verificacion de esta entrega.
TTL programado no es fallo ni prueba de beneficio. El baseline muestra 77 TTL;
no demuestra oscilacion perjudicial. La taxonomia actual conserva Unknown para
historial sin causa y no inventa detalle retroactivo para todos los rollbacks.

## Modulos modificados en esta mision

- Engine: `cognitive_targeting`, `energy`, `jepa`, `assistant_api`,
  `prediction_ledger`, `world_model`, `decision_ledger`, `telemetry_medallion`,
  `evidence_promotion`, `causal_dynamics`, `types`.
- Daemon: `jepa_tick`, `value_scheduler_tick`, `local_policy_learning`,
  `learning_tick`, `metrics_reporter` y wiring de startup/estado/RSI en `main`;
  prueba de dispatch corregida para exigir preservacion de forecast sin
  inventar calibracion causal. Contrato paired closed-loop conservado.
- Documentacion: este informe y el ledger de fases bajo
  `.superpowers/sdd/2026-11-02-causal-integrity/`.
- Campos nuevos compatibles: censuras de prediccion y motivo
  `world_model_actuator_gold_fail_no_counterfactual`. No se elimina el estado
  aprendido ni se presenta su procedencia historica como verificada.

## Validacion

Los defectos principales se reprodujeron antes de corregirse: energia con dt
invalido/canal infinito, boost load-only, Gold sin control, solapamiento y
renumeracion RSI. Las pruebas adicionales cubren ausencia/no finitos, reinicio,
forecast retenido, ventanas tempranas/tardias y controles contaminados.
Los fixtures que asignan Gold explicitamente prueban persistencia/calibracion
de un registro ya admitido; no demuestran que el resolver observacional tenga
derecho a promoverlo. Esa distincion esta documentada en los propios tests.

Verificacion integrada final:

```bash
source scripts/hardware-build-profile.sh
CARGO_BUILD_JOBS=2 cargo test --workspace --no-fail-fast \
  "${APOLLO_CARGO_FEATURE_ARGS[@]}" -- --test-threads=1
```

Resultado agregado de 110 targets de prueba/doctest: **5463 passed; 0 failed;
12 ignored**, exit 0. Incluye 21 pruebas E2E dry-run, presion stale, los contratos
de permiso/TTL heredados, el paired closed-loop real y la regresion de publicacion
en todos los offsets de cadencia. Log: `/tmp/apollo-causal-integrity-workspace-final.log`.
La primera pasada completa permitio localizar dos fallos juntos; despues de
las correcciones se repitio la suite completa, sin omitir esos targets.

`git diff --check`: exit 0. Formato de los diez archivos aislables de esta
mision: `rustfmt --check` exit 0; hunks propios restantes formateados mediante
parche. `cargo fmt --all -- --check` detecta diferencias preexistentes en el
arbol sucio compartido; no se hizo reformateo global ni se declaro limpio.
Log de formato general: `/tmp/apollo-causal-integrity-fmt.log`.
Persiste un warning de `evaluate` no usado en el daemon; no se oculto.

Se compilaron los artefactos de prueba con el perfil de hardware y feature
`adaptive-multicore`. No se genero una nueva entrega release, ni se instalo.

## Limites y siguiente validacion

1. No existe aun un adaptador general que convierta PairGold escalar en un
   contrafactual vectorial/energetico comparable para todos los actuadores.
   Por eso el aprendizaje causal general puede recibir menos Gold, no mas.
2. El encoder JEPA requiere sus entradas finitas: sin IOReport GPU, latencia
   de usuario o denominador swap disponible, se abstiene. Un encoder parcial
   con mascara necesita versionado y evaluacion propia; no se improviso aqui.
3. Los pesos JEPA previos se conservan. Nuevas unidades pueden quedar OOD;
   no se descarta aprendizaje ni se garantiza transferencia de esos pesos.
4. Modelos/Gold historicos ya finalizados no se pueden reidentificar causalmente
   desde agregados. Se bloquea el replay pendiente; no se promete purga perfecta
   de todos los sesgos heredados ni reset global.
5. Algunas features legacy fuera de los adaptadores corregidos siguen siendo
   proxies. La unificacion total de percepcion no esta completada.
6. No se midio A/B de CPU, RSS, energia o stutter en produccion. Un test rapido
   no acredita menor p95; el baseline vivo pertenece al binario anterior.

Shadow autorizado permite observar disponibilidad, censuras, estados, hashes y
trazabilidad sin actuar. Un futuro canary requiere aprobacion aparte, ventanas
comparables de tratamiento/control, identidad estable, misma politica/workload,
horizontes alineados, ausencia de interferencias y potencia fisica con costo del
propio controlador. Validar primero al menos 500 oportunidades y reportar
distribuciones/intervalos, no solo medias positivas. Nunca provocar una crisis.

Conclusion verificable: las correcciones hacen mas estricta y comprobable la
distincion entre observar, ejecutar y aprender causalmente. No demuestran aun
que Apollo mejore consistentemente la maquina ni que ahorre energia. La ruta
segura se conserva y la evidencia insuficiente deja de convertirse en autoridad.
