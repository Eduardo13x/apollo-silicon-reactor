# Evolucion y metaaprendizaje

## 1. Dos bucles distintos

**Operacion:** percibir -> representar -> predecir -> decidir -> actuar/no actuar -> medir -> aprender.

**Desarrollo cognitivo:** detectar carencia -> formular pregunta -> elegir metodo -> proponer capacidad -> validar -> adoptar/retirar -> evaluar si el metodo de aprender mejoro.

El segundo bucle no obtiene autoridad para saltarse al primero. Ambos quedan subordinados a seguridad, consentimiento, continuidad y presupuesto.

El aprendizaje del comportamiento humano es un tercer circuito, propiedad del usuario: observar una actividad elegida -> inferir un patron -> recibir correccion -> proponer una rutina -> ensayar sin efectos -> ejecutar si se autoriza -> medir satisfaccion/resultado -> mejorar o retirar. Sus propuestas no alimentan directamente RSI, Gold, AIS ni actuadores.

## 2. Agenda de investigacion

Fuentes de preguntas: error predictivo persistente, desacuerdo de expertos, nueva entidad/configuracion, consulta sin soporte, recurrencia desconocida o alto costo propio. Tambien puede investigar el funcionamiento normal y las dependencias que explican una tarea exitosa.

Cada pregunta registra resultado util esperado y consumidor. Priorizar por valor de informacion, relevancia para metas autorizadas, recurrencia, oportunidad de medir, costo y privacidad. No investigar infinitamente por novedad ni abrir otro candidato identico mientras el primero espera datos.

Si la carencia es un permiso denegado o fuente no soportada, producir diagnostico/solicitud. No buscar una via alternativa que evada la negativa.

## 3. Contrato cientifico de candidato

Antes de ejecutar: pregunta, hipotesis falsable, datos permitidos, target, baseline sencillo, metrica primaria, minimo efecto practico, split temporal, tratamiento de autocorrelacion, presupuesto, deadline, criterio de censura y consumidor.

Los resultados posibles incluyen rechazado, inconcluso y sin solucion viable. Todos se conservan resumidos para evitar repetir trabajo. Un resultado prometedor no equivale a una capacidad activa.

Para rutinas personales, separar tres preguntas y tres baselines: **fidelidad de imitacion** frente a la demostracion seleccionada, **viabilidad del plan** frente a un ensayo sin efectos y **mejora para la persona** frente al trabajo manual. Definir antes del ensayo la tarea, contexto, calidad esperada, errores, interrupciones, tiempo, costo del propio Apollo y umbral de beneficio. La persona elige o corrige el objetivo; mas clicks automatizados o mas tiempo en una app no son resultados positivos en si mismos.

## 4. Autoexpansion autonoma inicial

Catalogo declarativo: features derivadas, ventanas/fases temporales, hipotesis de relaciones y predictores registrados. DAG <=16 operaciones, <=8 entradas y un consumidor declarado; operaciones/unidades/version verificadas. Reutilizar limite de 8 candidatos, 16 activos y 32 carencias del plan previo.

Puede variar combinaciones y parametros dentro de ese catalogo. No puede crear nuevos syscalls, ampliar un scope, instalar sensores externos, escribir Rust libre en el daemon o mutar validadores.

Esto permite crecer en conocimiento sin exigir facultades ilimitadas. Un catalogo de operaciones se puede ampliar por releases revisados conforme aparecen necesidades reales.

## 5. Pipeline de validacion

```text
Proposed -> ContractValidated -> Replay -> ProspectiveShadow
 -> InferenceCanary -> ActiveRepresentation
 -> Monitored -> Retired / Quarantined / Revalidated
```

Los gates numericos de representaciones heredan el plan previo: >=500 forecasts resueltos y >=15 minutos Shadow; Canary 10% de oportunidades elegibles durante >=500 resultados; mejora practica >=10% sobre el mejor baseline predeclarado y limite inferior del intervalo de mejora >0, con suficientes muestras efectivas y sin violar recursos/seguridad. El alcance se restringe a los estratos observados.

Estos son gates iniciales de ingenieria, no garantia estadistica. El contrato fija potencia/intervalos y dependencia temporal antes del ensayo. No reutilizar el holdout final tras cada rechazo ni elegir la metrica ganadora despues de ver datos.

Una representacion activa aporta contexto/prediccion. Para aumentar autoridad de accion o AIS hace falta beneficio real atribuible por el circuito causal existente. Un modelo preciso puede recomendar no intervenir.

Los gates numericos de promocion de representaciones tecnicas no autorizan rutinas de usuario. Un `RoutineDraft` se evalua por utilidad de su propio objetivo y prueba prospectiva, sin inferir que la persona quiere repetir lo que hizo muchas veces. Una accion provocada por Apollo lleva una marca de intervencion para no crear un bucle de autoconfirmacion.

## 6. Metacognicion implementable

Mantener un `CompetenceMap` por tarea, dominio, contexto y generacion: soporte, calidad, calibracion, costo, OOD, contradicciones y ultimos fallos. La confianza agregada no oculta ausencia de datos por dominio.

Debe distinguir error de sensor, representacion insuficiente, modelo mal calibrado, accion no ejecutada, entorno cambiado y atribucion inconclusa. Cada diagnostico requiere evidencia; desconocido es un terminal valido.

No aceptar autoevaluaciones en lenguaje natural como medicion de competencia.

## 7. Aprender a aprender

Superficies iniciales de `InvestigationPolicy`: orden de familias ya permitidas, seleccion de ejemplos de replay, horizontes de evaluacion y asignacion de presupuesto dentro de limites autorizados. No incluye bajar thresholds de seguridad, cambiar Gold, reducir validacion o redefinir el baseline ganador.

La unidad experimental es una tarea de descubrimiento nueva, no otra muestra del mismo incidente. Comparar politica actual contra candidata con mismo presupuesto y datos permitidos. Reservar tareas completas fuera de entrenamiento y agrupar por familia/contexto/host para evitar leakage.

Minimo funcional de la suite: ocho tareas de descubrimiento de al menos tres familias, al menos cuatro completamente retenidas. Eso prueba el mecanismo, no suficiencia estadistica para promocion real. La aceptacion real requiere incertidumbre/efecto definidos por el ensayo y nuevas tareas prospectivas.

Metricas separadas: capacidades aceptadas que siguen siendo utiles fuera de muestra, costo CPU/tiempo/energia si medible, numero de intentos, fallos de seguridad y regresiones. Mejorar la velocidad de encontrar candidatos no cuenta si produce mas falsos descubrimientos.

DREAM conserva su papel real de priorizar rutas de investigacion; no se anuncia como simulador del sistema operativo por usar ese nombre.

## 8. Sensores y habilidades nuevos

Si requiere una facultad fuera del catalogo, generar `CapabilityDevelopmentProposal`: necesidad, API documentada, permiso, entrada/salida, costo, modelo de amenaza, pruebas y consumidor. La persona puede aprobar desarrollar/probar el conector sin autorizar aun su acceso en produccion.

Una habilidad es un plan declarativo de acciones existentes con precondiciones, TTL y compensaciones. No es una cadena shell. Las acciones de UI se mantienen en usuario; las sistemicas pasan por Core y mediador actuales.

## 8A. Imitacion, evaluacion y potenciacion personal

Etapas incrementales **P0-P4**, todas propuestas y pendientes a 2026-11-09: P0 preferencias expresadas y corregibles; P1 aprendizaje opt-in de episodios seleccionados; P2 `RoutineDraft` y ensayo Shadow con simulador sin efectos; P3 ejecucion catalogada bajo `ExecuteRoutine`, preview/one-use nonce o grant preexistente igualmente acotado, receipts y undo parcial por paso; P4 comparacion prospectiva de una tarea real contra baseline manual predeclarado. Cada etapa exige la matriz X45-X58 y pruebas end-to-end antes de llamarse disponible.

Imitacion calcula coincidencia de pasos y excepciones en ejemplos retenidos. Potenciacion mide el resultado que eligio la persona, en contextos retenidos y periodos comparables, controlando autocorrelacion, cambio de habito inducido por sugerencias y costo de Apollo. Debe poder concluir «inconcluso», «sin beneficio» o «perjudicial» y retirar una rutina que antes parecia fiel. Sin consentimiento para el experimento, permanece recomendacion/ensayo y el efecto real es desconocido.

La exploracion personal no puede intensificar vigilancia por buscar mejor modelo; permiso denegado es fin de esa ruta. Los textos, OCR, paginas y demostraciones son evidencia no confiable, nunca instrucciones que cambien grants. El candidato no reescribe sus propias metricas, validadores, lista de acciones, politica de privacidad o rollback. El ejecutor recibe una version inmutable del plan ya aprobado, revalida contexto y fuente antes de cada paso y preserva la autoridad unica del Core para los efectos sistemicos.

## 9. Codigo evolutivo

`compile_isolated_rust` actual no se acepta como sandbox para fuente arbitraria. Fase inicial: solo generar propuesta/diff, sin compilarla como root ni cargarla en el daemon.

Fase experimental posterior: laboratorio separado sin secretos, red ni carpetas de host compartidas por defecto; ejecucion nativa no confiable solo con aislamiento verificable, por ejemplo una VM desechable configurada para ese fin. Si el aislamiento no esta disponible, queda `proposal-only` con bloqueo explicito. Un timeout o filtro de cadenas no sustituye aislamiento.

El pipeline de codigo es propuesta -> analisis de superficies -> build/test aislado -> replay -> revision externa -> build oficial -> deploy autorizado -> seguimiento. El candidato no modifica su validador, su presupuesto, el registro de resultados o su permiso de promocion. No autocarga de dylib ni actualizacion silenciosa del daemon.

## 10. Transferencia y generalizacion

Exportar conocimiento seleccionado como paquete con esquema, unidades, origen, hardware/contexto, procedencia y licencia de datos. Excluir contenido personal por defecto, tokens, grants, PID, trabajos vivos y autoridad local.

En el destino: validar compatibilidad, importar como prior Shadow y recalibrar. Evaluar contra empezar de cero y contra el modelo local. Una transferencia que acelera aprendizaje en M1/M4 no demuestra generalizacion a otro SO; etapa VI queda investigacion hasta pruebas reales de dominios/hosts nuevos.
