# Comprension, aprendizaje y autoexpansion

## 1. Aprender la vida normal del equipo

El sistema debe aprender sin esperar una crisis: recurrencias, fases de tareas, duraciones, uso de recursos, configuraciones de dispositivos y cambios de entorno. Un episodio representa una secuencia coherente de hechos y contexto, con inicio/fin, disponibilidad y cambios propios de Apollo.

Ejemplos de episodios: iniciar sesion; abrir un proyecto; navegar; reproducir medios; compilar/indexar; conectar un monitor; cambiar de red; mover archivos; inactividad; sleep/wake. Son clases extensibles, no perfiles rigidos por chip o por nombre de aplicacion.

El objetivo no es retener cada evento. Guardar resumen, soporte, excepciones y referencias de procedencia; muestrear tambien episodios sanos para no aprender un mundo compuesto solo de fallos.

## 2. Reparto entre capacidades existentes

| Pieza | Aporta | No puede hacer |
|---|---|---|
| World Model | Transiciones y futuros multirrecurso | Convertir prediccion en hecho |
| JEPA | Representaciones y novedad | Dar significado causal a un embedding por si solo |
| Markov | Recurrencia y orden temporal de actividades | Confundir acierto pasivo con efecto de prewarm |
| NARS | Hipotesis/contradicciones sobre afirmaciones tipadas | Inventar medicion o reautorizar una accion rechazada |
| MPC/secuencias | Horizontes y consecuencias entre candidatos existentes | Crear actuadores o sortear Continuity |
| CompanionGraph | Asociaciones de workflow | Afirmar dependencia verificada por coactividad |
| Survival Evolution | Episodios adversos y preparacion prudente | Ser la unica memoria de experiencia |
| DREAM/Foundry/RSI | Priorizar investigacion, evaluar y versionar mejoras | Convertir score de replay en Gold o mutar StableCore |
| Medallones/Ledger | Evidencia con procedencia y cierre | Contar una simulacion como efecto real |

El nuevo runtime integra resultados en el mismo estado; no ejecuta cada experto en cada ciclo. Ademas de errores, evalua desacuerdos, contexto nuevo y deriva de habitos.

## 3. Escala de afirmaciones

1. Observado: sensor/receipt valido con instante, unidad y alcance.
2. Asociado: relacion estadistica local; puede ayudar a ordenar investigacion.
3. Predicho: forecast registrado antes del resultado, con horizonte y rango de incertidumbre.
4. Simulado: alternativa producida por un modelo; mantiene marca sintetica.
5. Causal validado: efecto local con comparacion y atribucion aceptadas por el validador existente.

No existe promocion automatica entre categorias por volumen. Una dependencia estructural documentada tampoco demuestra que una intervencion sobre ella mejore rendimiento.

## 4. Detectar lo que no entiende

Emitir `CoverageGap` cuando hay inconsistencia persistente, error predictivo fuera de distribucion, pregunta sin soporte, contradiccion o superficie desconocida. No producir un candidato por cada muestra.

Prioridad propuesta: valor de informacion esperado para una tarea registrada, multiplicado por recurrencia y relevancia, menos costo estimado y riesgo de privacidad. No es recompensa de actuacion ni AIS. El catalogo mantiene maximo 32 carencias y 8 candidatos; una sola investigacion simultanea.

Si falta permiso o fuente, mostrarlo. Si hay datos pero mala representacion, investigar. El sistema no debe interpretar una negativa de privacidad como un problema que deba resolver explorando otra via.

## 5. Expansion que si puede ser autonoma

El primer motor admite cuatro familias declarativas:

- Features derivadas: diferencias, tasas, ventanas y cruces seleccionados entre hechos compatibles.
- Vistas temporales: separar fases y ajustar horizontes sin cambiar sensores.
- Relaciones hipoteticas: asociaciones condicionadas por contexto, siempre etiquetadas como tales.
- Predictores: elegir/calibrar modelos del catalogo existente con entradas/salidas declaradas.

Cada candidato es un DAG de <=16 operaciones y <=8 entradas. Operaciones iniciales: clamp, delta, tasa, EMA, agregacion temporal, comparacion, conjuncion y predictor registrado. Validar unidades, disponibilidad, ausencia de ciclos y privacidad; no `eval`, shell, FFI, codigo descargado ni ensamblador generado.

Esto mantiene abierta la variedad de conocimiento, pero cerrada la autoridad de ejecucion. Agregar una nueva operacion o sensor exige un cambio de software revisado; no fingir que un catalogo finito equivale a inteligencia ilimitada.

## 6. Ciclo de promocion

```text
Carencia -> propuesta con contrato de evaluacion
 -> replay separado temporalmente -> shadow prospectivo
 -> canary de inferencia -> active como consejo al Core
 -> vigilancia de deriva -> retirada/reentrenamiento
```

- Replay: entrenamiento y holdout por episodios completos, sin mezclar muestras del mismo episodio entre ambos.
- Shadow: al menos 500 predicciones resueltas y 15 minutos, en >=3 estratos presentes; si no hay tres contextos, el alcance queda restringido a los observados.
- Canary de inferencia: 10% de oportunidades elegibles, al menos 500 resultados. El candidato no abre permisos de actuacion.
- Precision: loss definida antes del ensayo; mejora practica inicial >=10% frente al mejor baseline simple, limite inferior del intervalo de confianza de mejora >0 y sin violar costo/seguridad. Si faltan muestras efectivas independientes, permanece pendiente.
- Multiples candidatos: holdout final reservado y presupuesto de pruebas; no reutilizarlo tras cada fracaso. Registrar intentos rechazados, no solo el ganador.
- Conjunto de aceptacion: reportar efectos por contexto; una mejora media no tapa una regresion en llamadas, juegos o equipos de poca RAM.
- Activacion: generacion firmada/autenticada por el mecanismo local existente; comparar parent/schema/alcance, activar y conservar la generacion anterior.
- Deriva: degradar influencia fuera de distribucion, recalibrar con datos nuevos y retirar cuando pierde utilidad o fuente. Cantidad de modelos no es una metrica de exito.

Los numeros anteriores son gates de ingenieria propuestos, no prueba estadistica universal. El contrato de cada tarea define dependencia temporal, minimo efecto detectable y potencia antes de recopilar resultados.

## 7. Del conocimiento a una decision real

Una expansion activa puede aportar contexto, forecast, prioridad o incertidumbre a la entrada tipada del Core. Toda nominacion conserva la procedencia y pasa por las politicas actuales. Ningun grafo, consulta, experto, GPU o generacion RSI actua directamente.

Las acciones existentes incluyen prewarm, QoS/I/O y optimizaciones de sistema que realmente soporte el host; no se reduce la arquitectura a boosts. Sysctl, memorystatus, purge, freeze y throttle mantienen restricciones actuales, consentimiento y rollback. Saber mas no otorga mas permisos.

La ruta causal exige reserva de experimento -> brazo -> DecisionId -> ejecucion/no ejecucion autentica -> ventana medida -> cierre y actualizacion. Sin ese circuito, un pronostico puede evaluarse como pronostico, pero no acreditarse como mejora causada por Apollo.

Cerrar receipts del Lab es una tarea especifica del plan de implementacion, no cambiar un booleano. La promocion de representaciones puede avanzar antes; la autoridad nueva de actuacion y Gold esperan a su gate.

## 8. Automodelo sin autoengano

Apollo debe comparar lo que cree de si mismo con receipts y costo observado. Distinguir instalado, compilado, disponible, solicitado, ejecutado y efectivo. Guardar tanto aciertos como abstenciones, fallos, reversiones por TTL y reversiones por dano.

Debe poder reconocer: este sensor esta mudo; este experto no cambia decisiones; mi simulacion no esta calibrada; mi overhead supera su valor; esta accion fue aceptada por el SO pero no produjo cambio; este efecto es desconocido. Estas conclusiones tambien son aprendizaje util aunque AIS no suba.

## 9. Modificacion de codigo, fase posterior

No habilitar reescritura del daemon en el programa inicial. Disenar una via posterior: propuesta -> diff aislado -> analisis de superficies -> pruebas/replay -> revision -> build oficial con hash -> despliegue autorizado -> seguimiento -> rollback de generacion.

El generador de codigo, si existe, corre sin root, sin secretos, sin red por defecto y sin escritura en el repo de produccion. No carga bibliotecas generadas en el daemon. StableCore, evidencia, consentimiento, rollback, mediador y limites permanecen fuera de mutacion. Ampliar sensores/operaciones sigue requiriendo revision aunque el autor del diff sea Apollo.

El uso de un modelo generativo local para proponer o explicar es opcional. El motor determinista debe conservar las funciones sistemicas y de seguridad sin ese modelo.
