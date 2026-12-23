# Modelo del entorno, memoria y automodelo

## 1. Representacion integrada

Un modelo unico no exige una sola red neuronal. El To-Be combina una estructura explicita consultable con representaciones aprendidas, dinamica temporal y evidencia. Todos usan identidad, schemas, objetivos y linaje compatibles; los expertos no mantienen versiones contradictorias del mundo sin hacer visible el desacuerdo.

Conservar el contrato de hechos/unidades del [plan previo](../2026-11-08-machine-understanding/03-contracts.md). La nueva capa de producto no sustituye valores desconocidos por ceros para que la conversacion parezca completa.

## 2. Ontologia inicial

| Entidad | Hechos/relaciones relevantes |
|---|---|
| Host y sesion | Capacidades, origen, usuario activo, energia y revisiones |
| Aplicacion/proceso/servicio | Instancia, parentesco observable, actividad, recursos y pertenencia hipotetica |
| Recurso | CPU, memoria, almacenamiento, GPU/ML, red y restricciones observadas |
| Dispositivo | Conexion, ruta, configuracion disponible y capacidades |
| Workflow/tarea | Fases, metas, aplicaciones implicadas y contexto autorizado |
| Documento/proyecto | Identidad de fuente, cambios, relaciones semanticas y permisos; solo plano personal |
| Capacidad de Apollo | Instalado/compilado/disponible/activo, costo y pruebas |
| Hipotesis/experimento | Pregunta, prediccion, tratamiento/control, evidencia y terminal |
| Conocimiento/candidato | Dominio, procedencia, generacion, soporte y caducidad |
| Episodio de actividad personal | UID, workflow elegido, origen, permiso/revision, observacion frente a accion inducida por Apollo, sensibilidad y disponibilidad |
| Preferencia/patron | Expresada o inferida, contexto, evidencia, contradicciones, correcciones, confianza, vigencia y prohibicion de sugerencia |
| Rutina personal | Borrador, pasos tipados, version, simulacion, grants por accion, receipts de ejecucion, feedback y resultado |

No persistir PID como identidad. Proceso vivo requiere token de instancia y validacion al actuar. Dispositivos y proyectos usan IDs locales con clase de privacidad y politica de retencion, no identificadores compartidos entre hosts sin necesidad.

## 3. Relaciones

Separar estructura documentada, dependencia observada, asociacion estadistica, competencia por recurso, sucesion temporal y efecto causal. Las relaciones tienen origen, confianza, validez y contexto.

Ejemplo: que un helper este activo con el navegador puede demostrar coactividad. Para decir que es su servicio propietario se requiere evidencia estructural. Para decir que acelerarlo mejora una pagina se requiere medicion comparable. El modelo no salta esas etapas por consultar mas expertos.

## 4. Doble estado

**System World:** vive en el daemon; telemetria, recursos, instancias tecnicas y proyecciones permitidas. No contiene texto, URLs completas, titulos, imagenes, audio ni embeddings personales.

**Personal World:** vive en el usuario; metas expresadas, contexto autorizado, proyectos y conocimiento personal. El broker entrega hacia root clases/agregados/intents tipados, con revision y TTL. Los tokens opacos no pierden su sensibilidad por estar hasheados.

Ambos se unen en consultas de la persona autorizada con identidad temporal. No copiar todo Personal World al daemon para facilitar el razonamiento.

La `PersonalBehaviorModel` propuesta reside solo en el broker por UID. El daemon recibe, cuando se autoriza y es necesario, una proyeccion `SystemGoal` acotada, sin nombres de documentos, teclas, pantalla, vectores ni preferencias identificables. No combinar patrones entre cuentas, sesiones o hosts por similaridad de embedding.

## 5. Memorias

| Memoria | Funcion | Aprendizaje permitido |
|---|---|---|
| Trabajo | Snapshot vivo y contexto inmediato | Actualizar hechos validos y expirar por fuente |
| Episodica | Secuencias sanas/adversas resumidas | Recurrencia, fases y duraciones |
| Semantica | Relaciones y afirmaciones con soporte | Asociaciones/explicaciones, no autoridad por volumen |
| Predictiva | Forecasts y calibracion por horizonte | Error fuera de muestra y deriva |
| Causal | Efectos locales con comparacion/receipts | Autoridad acotada al contexto validado |
| Procedimental | Estrategias declarativas y metodos de investigacion | Uso tras evaluacion y bajo gates |
| Propia | Capacidades, errores, costo y cambios del propio Apollo | Saber cuando observar, abstenerse o reducir su trabajo |
| Preferencias personales | Declaraciones de la persona separadas de inferencias probabilisticas | Corregir o vetar propuestas, sin convertir una repeticion en deseo |
| Procedimental personal | Rutinas demostradas y aprobadas, version y compensaciones por paso | Ensayar y recomendar; ejecutar solo con grants de actuacion |

La recuperacion busca primero por tipo/origen/permiso/tiempo y despues por relevancia. Un indice semantico local es opcional, no la fuente de autoridad ni requisito para todas las consultas.

## 6. Episodios normales y adversos

El segmentador de episodios observa transiciones de actividad, no solo alarmas: arranque, iniciar proyecto, navegar, reproduccion, llamada, compilacion, indexacion, transferencias, perifericos y reposo. Las clases desconocidas permanecen como contexto no clasificado con rasgos medidos.

Guardar resumen, hitos, disponibilidad y acciones propias. No registrar cada frame o llamada del kernel indefinidamente. Survival sigue siendo propietario de cicatrices de crisis; los episodios normales no duplican esas crisis ni sustituyen su detector.

## 7. Pronosticos y contrafactuales

Cada forecast lleva ID, emision previa al resultado, snapshot, horizonte, target/unidad, intervalo, alcance y modelo/generacion. Se resuelve una sola vez o se censura. Llegada tardia, target incorrecto y falta de observacion son terminales distintos.

Comparar no actuar, esperar y acciones ya disponibles. El World Model aprende dinamica real solo de observaciones admitidas; rollouts alimentan investigacion/planificacion y conservan marca sintetica. No entrenar calibracion observada usando las propias simulaciones.

No afirmar simulacion fiel de todo el SO. Publicar por eje la disponibilidad, soporte, error y OOD. Un forecast parcial puede ser util sin inventar su resto.

### Absorcion de expertos

Cada capacidad absorbida declara entradas/salidas, tarea, oracle/base anterior y criterio de equivalencia o mejora. Un experto puede ensenar representaciones/consejos al modelo unificado, pero no emitir acciones por otra ruta. No retirar su fallback hasta demostrar paridad/calidad en contextos retenidos y canary, con ablation que mida su aporte. Varios expertos derivados del mismo episodio cuentan como una procedencia correlacionada, no como votos independientes que fabriquen confianza.

## 8. Automodelo operacional

Debe responder que puedo observar, que modelos funcionan, que he intentado, que cambio, cuanto costo y que evidencia contradice mi creencia. Fuentes: manifest activo, capabilities, workers, receipts, outcomes y costo medido.

Distinguir:

- Backend solicitado frente a ejecutado y atribucion de hardware realmente comprobable.
- Propuesta, admision, materializacion, efecto real, no-op, fallo y reversibilidad.
- Reversion normal por TTL frente a regresion, error de rollback o intervencion manual.
- Cobertura del sensor frente a calibracion del predictor y beneficio de la decision.
- Disponibilidad de memoria frente a presion, swap ocupado y flujo adverso.

La explicacion del modelo sobre si mismo no reemplaza esas fuentes.

## 9. Consolidacion y olvido

Decaer asociaciones, retirar fuentes obsoletas, conservar evidencia negativa y limitar indices. Modelos sin consumidor o con costo mayor que su aporte pierden prioridad y se retiran. No mezclar evidencia local con importaciones sin recalibracion.

Revocacion/eliminacion invalida hechos, indices, episodios y candidatos dependientes. Un modelo entrenado con contenido revocado se retira hasta reconstruirlo desde fuentes permitidas; borrar una fila no garantiza desentrenamiento perfecto.

La correccion de una inferencia invalida tambien recomendaciones, forecasts y borradores cuya justificacion dependa de ella. El feedback explicito es fuente tipada de preferencia; no cuenta como observacion tecnica ni prueba causal. Un veto como «no vuelvas a sugerir esto» persiste como politica local de supresion dentro de su retencion y alcance, incluso si se borran las muestras de entrenamiento, y nunca genera privilegios.

## 10. Tiempo y revisiones

Reloj host monotonic validado dentro del boot; timestamps historicos de otro boot son descriptivos, no instantes vivos. Mantener errores de conversion y no refrescar una etapa vieja con el tiempo de cierre del episodio.

`CapabilityGraph.revision` no se mezcla aritmeticamente con contexto. Snapshot, topologia, permiso y generacion tienen revisiones separadas. Un episodio historico puede investigarse con un permiso nuevo; una inferencia vieja no puede actuar sobre procesos nuevos.

## 11. Aprendizaje e imitacion de comportamiento personal (To-Be)

La inferencia necesita `BehaviorEvidence` con `source_handle`, `grant_id` y revision, UID/sesion, tiempo de observacion original, generacion de fuente, clase de privacidad, contexto y linaje. Una accion de Apollo se marca como inducida por Apollo para impedir que el modelo aprenda la propia recomendacion como preferencia espontanea. Coactividad solo sugiere patron, no intencion, propiedad de aplicacion, instruccion ni causalidad.

Guardar `PreferenceClaim` separando `Explicit`, `Inferred` y `Corrected`; las correcciones/negativas expresas prevalecen sobre inferencias y modelos derivados. Explicar soporte, ausencias, contexto, incertidumbre y caducidad, permitiendo «esto es falso», «prefiero otra opcion» y «no vuelvas a sugerirlo» sin requerir una captura nueva.

`RoutineDraft` declara objetivo humano, <=8 pasos del catalogo, precondiciones, grants necesarios, target y revision, riesgos, compensaciones realmente posibles y criterio de exito. Estados propuestos: `Draft -> Rehearsed -> Recommended -> Previewed -> Approved -> Running -> Completed/Partial/Failed/Cancelled -> Evaluated/Retired`. Las ramas `Rejected` y `Stale` son terminales explicitos. `Rehearsed` usa un simulador sin actuadores y nunca genera receipt real/Gold. Una rutina bien imitada se conserva como sugerencia hasta que la persona autorice ejecucion; la mejora se mide aparte.

`CorrectClaim`, `SuppressSuggestion`, `StopRoutine`, `UndoRoutine` y `ForgetSource` tienen terminales separados. `Undo` solo ejecuta compensaciones previamente autorizadas y comprobables; nunca promete recuperar un correo enviado, pago realizado, archivo borrado sin copia o accion externa irreversible. `Forget` recorre fuente, resumen, indice, embedding, modelo mezclado, rutina y candidatos derivados; usa tombstone/epoch para impedir reconstruccion tardia. Para modelos mezclados, retirar y reentrenar desde fuentes restantes; reportar los almacenes/control y limites de backups externos. El recibo de borrado contiene IDs opacos y resultado, nunca el contenido eliminado.
