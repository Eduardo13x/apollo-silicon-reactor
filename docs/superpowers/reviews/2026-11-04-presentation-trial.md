# Verificacion de presentacion: primer ensayo aislado

## Que se verifica

Una solicitud sintetica desencadena trabajo CPU fijo y un fotograma Metal
en una ventana desechable. El control usa Dispatch QoS default; el tratamiento
usa user-initiated. El propio hilo confirma el QoS efectivo con
`qos_class_self()`. El identificador de cada solicitud une la asignacion,
el checksum del trabajo, ambos timestamps y el resultado.

El final es [MTLDrawable.presentedTime](https://developer.apple.com/documentation/metal/mtldrawable/presentedtime),
no el final del callback, GPU completion ni p95 de Apollo. Un cero no
cuenta como latencia: indica que el drawable no se presento. Es una medida
desde una solicitud sintetica hasta la presentacion que reporta macOS;
no mide un clic humano ni el tiempo fisico hasta el foton.

Se aleatoriza el orden dentro de cada uno de 12 pares. Cada brazo tiene
6 frames, se drena antes del siguiente y se separa por 300 ms. Cada par
usa exactamente el mismo trabajo. El analisis toma una mediana por ventana,
una diferencia por par y enumera las 4096 asignaciones para una prueba
bilateral de la hipotesis nula sin efecto. El criterio de candidato es
p <= 0.05 y una diferencia observada de al menos 8 ms en magnitud; no es
una prueba de que el efecto verdadero exceda 8 ms. El piloto no cuantifica
por si solo carryover residual, potencia ni beneficio en otras apps.
Referencia: [Design and Analysis of Switchback Experiments](https://arxiv.org/abs/2009.00148).

La ventana no intercepta clics y solo existe durante la prueba. La
prioridad se limita a sus work items. No se modifica el daemon, no se
escribe Gold, no se tocan otros procesos ni permisos. Si un fotograma
analizado falla, se conserva el recibo y el ensayo queda sin medicion
completa; no se repite el brazo favorable ni se descartan fallos para
recalcular el efecto. Solo el calentamiento puede reintentar un drawable.

## Reproducir

```sh
python3 scripts/analysis/presentation_trial.py --run --out /tmp/apollo-trial.json
python3 scripts/analysis/presentation_trial.py --analyze /tmp/apollo-trial.json
python3 -m unittest discover -s scripts/analysis/tests -p test_presentation_trial.py
```

`--analyze` no abre ventanas. La captura conserva seed, orden, datos de
cada solicitud y resultado. Un ensayo inconcluso es medible, no un error.
Un ensayo que no produjo datos comparables devuelve estado unmeasurable y
exit 2. Todas las salidas mantienen production_credit=false.

## Relacion con Apollo en vivo

El ensayo verifica solicitud -> aplicacion de QoS del hilo propio ->
presentacion -> comparacion -> veredicto. **No prueba la ruta del broker
de Apollo.** Dispatch QoS no equivale al ajuste Mach de un proceso externo.
No se traduce un resultado de este piloto en un PairGoldRecord.

### Segunda variante: actuador Mach de Apollo

La variante `--apollo-actuator` conserva la misma cola Dispatch default
en ambos brazos. El tratamiento usa `MachQoSManager::acquire_task_policy_lease`
y `set_latency_and_throughput_with_lease`, las mismas operaciones que usa
la ruta de aceleracion del daemon. El destino es el PID del propio proceso
desechable: el puente no acepta un PID del operador y rechaza root. No
activa el broker instalado.

El puente comprueba con `task_policy_get` el override solicitado (no es
una medicion de residencia en cores). Exige baseline sin override antes
de cada brazo, los tiers Interactive/High durante cada fotograma del
tratamiento y la restauracion al baseline con el mismo task port.
Si no se puede confirmar un paso, el analizador no emite efecto.
Los IDs de decision son locales al archivo y enlazan cada fotograma
con el recibo de cierre de su brazo, no son IDs del journal productivo.
ABI: [XNU task_policy.c](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/task_policy.c).

```bash
source scripts/hardware-build-profile.sh
cargo build -p apollo-engine --example presentation_qos
python3 scripts/analysis/presentation_trial.py --run \
  --apollo-actuator "$CARGO_TARGET_DIR/debug/examples/libpresentation_qos.dylib" \
  --out /tmp/apollo-native-qos.json
```

Captura aprobada: `/tmp/apollo-native-qos-1793852689.json`. El binario
cerro 12 pares, 144 frames y 24 brazos, con 12 restauraciones de tratamiento
confirmadas. El replay reprodujo +0.223 ms de control menos tratamiento,
p=0.61328125, inconcluso, sin credito productivo. Las cinco pruebas del
analizador pasaron, incluida la censura por restauracion o enlace invalido.
El daemon conservo su epoca y su Lab permanecio en shadow.

### Tercera variante: diagnostico nativo por etapas

Agregar `--deep-trace --contenders 4` registra los relojes por etapa,
el tiempo efectivo de CPU del hilo y la prioridad instantanea que devuelve
macOS con `proc_pidinfo` del propio proceso. Registra tambien duracion
GPU de Metal cuando esta disponible. La espera entre encolar y ejecutar
incluye Dispatch y no se presenta como tiempo runnable del scheduler.
El tramo de envio a presentacion incluye cola GPU, ejecucion, composicion
y sincronizacion de pantalla; no se presenta como costo exclusivo de GPU.

Los contendientes son procesos separados del task al que se aplica QoS:
hasta cuatro, con rafagas nominales de 3 ms y descanso de 7 ms, limite de
40 s y limpieza al terminar. Es carga ofrecida, no saturacion demostrada.
Las medianas de etapas son exploratorias. No se cambian el veredicto
primario ni el umbral de efecto. Una traza de Instruments permitiria
aislar el estado runnable y los cambios de prioridad a lo largo del
tiempo; no estaba disponible `xctrace` en este entorno.

Fuentes: [contabilidad de hilos en XNU](https://github.com/apple-oss-distributions/xnu/blob/main/doc/observability/recount.md)
y [tiempos de GPU de Metal](https://developer.apple.com/documentation/metal/mtlcommandbuffer/gpuendtime).

Captura: `/tmp/apollo-native-timing-1793852961.json`. El replay conserva
12 pares, 144 fotogramas, 24 cierres y las 12 restauraciones; Metal
reporto duracion GPU en los 144. Diferencia control menos tratamiento
0.736 ms, p=0.3389, inconcluso. La prioridad instantanea fue 31 en cada
muestra de ambos brazos. Medianas de ventanas, control/tratamiento:
encolado a worker 0.0116/0.0113 ms; CPU del trabajo 0.884/0.889 ms;
GPU 0.00509/0.00510 ms; envio a presentacion 13.84/13.06 ms. No se
puede descomponer este ultimo tramo hasta compositor o VSync con esta
captura ni atribuirle causalmente la diferencia.

La [ruta de politica en XNU](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/task_policy.c)
calcula latency/throughput y prioridad base por separado. El override
confirmado no obliga a que cambie el numero de prioridad del hilo;
la observacion de 31 es compatible con esa distincion. El siguiente
ensayo de mecanismo deberia introducir el tipo de espera que el ajuste
pretende reducir (p. ej. temporizadores bajo carga) o capturar una traza
de scheduling y display. No hace falta deducirlo de desensamblado general.

Swift typecheck, seis tests del analizador y git diff --check pasaron.
El daemon mantuvo su epoca y continuo en shadow.

### Cuarta variante: plazo del temporizador

Agregar `--timer-wakeup` al diagnostico nativo. El trabajo de cada frame
arranca mediante un [DispatchSourceTimer](https://developer.apple.com/documentation/dispatch/dispatchsourcetimer/schedule(deadline:repeating:leeway:))
de un solo disparo, plazo +8 ms y tolerancia 2 ms identicos en ambos
brazos. Guarda los ticks monotonic de armado, plazo y entrada al handler.
La medida primaria es el error absoluto respecto al plazo; un disparo
temprano no se acredita como una mejora. La diferencia de presentacion
se conserva como secundaria. El umbral de candidato del piloto de
temporizador es 0.5 ms, con el mismo test aleatorizado por pares.

Mide entrega del handler, que incluye Dispatch; no separa el instante
de disparo del kernel del despacho del hilo. Se conserva la misma
verificacion Mach y restauracion. No agrega codigo al daemon instalado.

```bash
source scripts/hardware-build-profile.sh
cargo build -p apollo-engine --example presentation_qos
python3 scripts/analysis/presentation_trial.py --run \
  --apollo-actuator "$CARGO_TARGET_DIR/debug/examples/libpresentation_qos.dylib" \
  --deep-trace --timer-wakeup --contenders 4 \
  --out "/tmp/apollo-timer-wakeup-$(date +%s).json"
```

Captura: `/tmp/apollo-timer-wakeup-1793853173.json`. Doce pares,
144 eventos y 24 cierres verificados. El replay dio una reduccion del
error de 0.313 ms (p=0.015625 bajo la hipotesis nula del piloto), por
debajo del umbral practico de 0.5 ms fijado antes de medir. Resultado
inconcluso para habilitar una politica. La presentacion fue 2.16 ms
menor como observacion secundaria, no como efecto confirmado.
Siete pruebas del analizador, Swift typecheck y diff check pasaron.
El ensayo queda listo para reproducir sin instalar nada. No hay
cambio en el daemon ni candidato de politica que desplegar.

Para un ensayo posterior del broker instalado: permitir solo el PID e identidad de
un proceso desechable, enlazar la asignacion y el recibo nativo a DecisionId,
confirmar el ajuste y su restauracion y esperar a que el medidor cierre
ambos brazos. Solo entonces evaluar atribucion y aplicar las guardas
existentes. La via de [Event Timing de W3C](https://www.w3.org/TR/event-timing/)
es util para Chromium, pero los agregados acumulativos por navegacion
de WebFlow no son muestras alineadas a un brazo. No se copian a
`user_interaction_p95_ms` ni se usaron como sustituto.

[REA](https://github.com/morluto/rea) ayuda a inspeccionar un actuador
opaco si su recibo y readback no concuerdan. El reloj de presentacion y
QoS del ensayo usan interfaces documentadas; no hizo falta introducir
una dependencia de ingenieria inversa.

## Resultado en esta Mac

Captura final: `/tmp/apollo-presentation-audited-1793852122.json`.
Doce pares, 144 fotogramas y los dos QoS confirmados. Reanalizar el JSON
produjo la misma diferencia control menos tratamiento: +0.651 ms,
p bilateral 0.0723, resultado inconcluso. El primer piloto dio -0.635 ms
y p=0.4043; no se mezclaron ni se eligio una direccion favorable. Una
ejecucion intermedia sin presentacion durante el calentamiento quedo
guardada como invalida, sin reemplazar observaciones de los brazos.

Las cuatro pruebas del analizador pasan. El descubrimiento general de
tests Python no pudo importar el test de replay preexistente sin pandas;
no se instalaron dependencias. `git diff --check` pasa. En el daemon,
el laboratorio seguia en shadow, con cero brazos y latencia de usuario
no publicada; esta prueba no cambio ese estado.
