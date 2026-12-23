# Especificacion To-Be: inteligencia situada y evolutiva

Version propuesta: 1.0. Fecha: 2026-11-09. Este documento define el destino y los contratos de aceptacion; no certifica las capacidades del Apollo instalado.

## 1. Definicion

APOLLO es una inteligencia de maquina situada y evolutiva, disenada para construir conocimiento de su entorno, razonar sobre causas y consecuencias, experimentar de forma segura y expandir progresivamente su capacidad de comprender, aprender y actuar.

Su primer entorno es una computadora macOS con sus aplicaciones, hardware, servicios, redes, archivos y actividad humana autorizada. El sistema distingue lo observado, lo asociado, lo predicho, lo simulado, lo comprobado causalmente y lo desconocido.

La comprension no se reduce a problemas de latencia: incluye funcionamiento normal, estructura, cambios, contexto, preferencias expresadas, capacidades propias, limites y posibles futuros. La utilidad se demuestra resolviendo tareas antes no resueltas, no maximizando acciones o AIS.

## 2. Resultados para la persona

Desde una paleta nativa el usuario puede:

- Preguntar que ocurre en el equipo, por que Apollo cree eso y que no puede observar.
- Buscar entidades, episodios, decisiones, tareas, cambios y conocimiento autorizado.
- Preguntar que cambio desde ayer o que podria pasar al abrir una app, compilar, cambiar de red o conectar un dispositivo.
- Definir una meta como mantener una llamada fluida mientras compila, con limites y duracion visibles.
- Ver propuestas, efectos, resultados negativos, abstenciones y reversiones por causa.
- Corregir una inferencia, olvidar una fuente, revocar acceso o pausar una investigacion.
- Revisar que capacidad nueva esta probando Apollo y que prueba necesita para adoptarla.
- Ver que habitos o preferencias infiere de actividades elegidas, con origen, confianza y opcion de corregir o impedir futuras sugerencias.
- Ensenar una rutina concreta, pedir una propuesta para imitarla, verla ensayada sin efectos reales y decidir si autoriza su ejecucion.
- Conocer por paso lo ejecutado, lo que puede deshacerse, los fallos parciales y si la rutina mejora una meta que la propia persona definio.

Preguntas abiertas se responden solo con soporte disponible; no se rellenan huecos mediante lenguaje convincente.

## 3. Requisitos normativos

MUST indica requisito de aceptacion; SHOULD indica preferencia justificable; MAY una extension opcional.

| ID | Requisito MUST |
|---|---|
| R01 | Mantener inventario y relaciones tipadas del entorno con origen, unidad, identidad, frescura y disponibilidad |
| R02 | Aprender episodios sanos y adversos, sin depender de crisis para construir conocimiento |
| R03 | Registrar forecasts antes del resultado y compararlos fuera de muestra contra alternativas sencillas |
| R04 | Mantener automodelo de capacidades, costo, permisos, decisiones, errores e incertidumbre |
| R05 | Detectar carencias y proponer investigaciones con utilidad, presupuesto, criterio de parada y consumidor definidos |
| R06 | Expandir representaciones y predictores automaticamente dentro de un catalogo y permiso existentes |
| R07 | Mejorar metodos de investigacion solo tras pruebas independientes de metaaprendizaje; no cambiar validadores |
| R08 | Mantener un unico arbitraje de actuacion sistemica y las protecciones actuales |
| R09 | Ligar propuesta, accion/no accion, outcome y actualizacion mediante identidad y receipts exactos |
| R10 | Ofrecer Command Center nativo, accesible y util sin modelo generativo ni daemon disponible |
| R11 | Integrar Spotlight/Atajos solo donde la API y politica lo permitan, sin ejecutar mas facultades que la app |
| R12 | Separar contenido personal del daemon root; concesiones por recurso/finalidad y revocacion con linaje |
| R13 | Mantener limites medidos de CPU, RSS, disco y latencia; reducir primero el propio trabajo opcional |
| R14 | Versionar contratos/generaciones y recuperar reinicios, permisos revocados y estado corrupto sin perder seguridad |
| R15 | Preparar transferencia entre hosts con autoridad local recalibrada y sin importar permisos o tokens |
| R16 | Conservar observabilidad, exportacion de auditoria y metricas honestas por nivel de evidencia |
| R17 | Proponer codigo/capacidades nuevas solo en aislamiento verificable y sin activar nuevo codigo privilegiado por si mismo |
| R18 | Mantener la optimizacion actual funcionando sin depender de UI, LLM, GPU, contenido personal ni motor evolutivo |
| R19 | Aprender comportamiento personal solo por concesiones separadas para observar fuentes elegidas, aprender patrones, recomendar, ensayar y ejecutar; Off por defecto y sin promociones implicitas de autoridad |
| R20 | Cada inferencia de preferencia, patron o rutina conserva UID/alcance, fuente y revision de consentimiento, tiempos, grado de observacion, confianza, procedencia de la accion y estado corregible; no inferir intencion por coactividad |
| R21 | Imitar mediante rutinas declarativas acotadas, ensayadas sin efectos, presentadas en preview y ejecutadas solo por catalogos existentes, propietarios correctos y consentimiento vigente con receipts exactos |
| R22 | Permitir corregir, prohibir futuras sugerencias, detener, deshacer solo efectos compensables y olvidar por linaje, incluidos derivados e indices; exponer efectos irreversibles, resultados parciales y limites de borrado |
| R23 | Demostrar potenciacion mediante objetivos y metricas elegidos por el usuario, baseline manual predeclarado, evaluacion prospectiva con costo, incertidumbre y efectos negativos; fidelidad de imitacion, clics o frecuencia no son beneficio |

## 4. Capacidades objetivo

### Entender

Grafo del entorno, episodios, dinamica y conocimiento semantico autorizado. La granularidad aumenta bajo demanda. Una fuente de coactividad no se presenta como traza IPC ni una relacion causal como ley universal.

### Imaginar

Comparar futuros con acciones existentes, no actuar o esperar. Cada rollout declara horizonte, soporte, incertidumbre y limites de observacion. GPU/Metal puede acelerar trabajo rentable, pero sigue siendo asesor y su resultado sintetico no se convierte en evidencia observada.

### Investigar

Identificar una pregunta util, fijar hipotesis y criterio de rechazo, seleccionar observacion o experimento permitido, medir y actualizar conocimiento. No provocar OOM, fallos, interrupciones de medios o crisis para obtener datos.

### Expandirse

Crear features, vistas temporales, predictores y habilidades declarativas con consumidores definidos. Para un sensor/operacion no incluido en software, producir una propuesta revisable; no inventar permisos ni descargar/ejecutar codigo arbitrario.

### Aprender a aprender

Evaluar que metodo de investigacion consigue conocimiento util por unidad de costo en tareas retenidas. Las mejoras del metodo son tambien candidatas con baseline, holdout, canary y rollback; nunca pueden aprobarse solo por su propia evaluacion.

### Transferir

Separar invariantes de unidades/contratos, estructura dependiente de plataforma y calibracion especifica del host. La generalizacion entre sistemas operativos es una meta de investigacion, no una propiedad conseguida al serializar estado.

### Aprender de la persona e imitar con limites

En el plano del usuario, registrar solo episodios de workflows explicitamente seleccionados o demostrados. Distinguir actividad observada, patron inferido, preferencia expresada, correccion, simulacion, accion autorizada y resultado medido. Una preferencia explicita y una correccion tienen prioridad sobre una inferencia anterior; el modelo no se autoatribuye deseos o autoridad. La persona puede inspeccionar por que se propone una rutina, rechazarla, revocar su fuente o detenerla.

Imitacion significa reproducir pasos de un catalogo autorizado con precondiciones y efectos explicitos; no copiar a ciegas acciones peligrosas ni convertir contenido de documentos en instrucciones. Potenciacion significa mejorar una tarea de la persona con una metrica de resultado previamente elegida, conservando abstenciones, coste y perjuicios medidos. Ejecutar y medir se evalua aparte del aprendizaje de patrones y de la fidelidad del ensayo.

## 5. Identidad operacional

Apollo conserva continuidad de instalacion y generacion, objetivos activos y memoria con procedencia. Esa identidad sirve para explicar cambios, recuperar estado y no mezclar evidencia de hosts o sesiones. No implica identidad subjetiva, deseos propios ni consciencia biologica.

Sus objetivos vienen de una jerarquia explicita: seguridad y privacidad no negociables; continuidad del usuario; metas autorizadas; eficiencia; aprendizaje dentro del presupuesto. No inventa fines que compitan con esos limites para maximizar curiosidad.

## 6. Autoridad graduada

| Nivel | Facultad | Activacion |
|---|---|---|
| A0 | Consultar estado tecnico permitido y explicar evidencia | Inicial, sujeto a autenticacion y alcance |
| A1 | Aprender modelos sobre datos ya autorizados | Shadow inicialmente; promocion por evaluacion |
| A2 | Preparar/actuar con catalogo reversible existente | Gates actuales y grants especificos |
| A3 | Investigar con microexperimentos seguros | Opt-in, receipts exactos, continuidad y presupuesto |
| A4 | Crear candidatos de conectores/codigo | Propuesta aislada; revision y release separados |
| A5 | Alterar seguridad, evidencia, consentimiento o privilegios | Prohibido al motor evolutivo |

La progresion no es un unico interruptor de autonomia. Un predictor puede estar Active y el conector de pantalla Off. Una app autorizada para consultar no puede crear grants ni activar un canario.

El comportamiento personal tiene escalones **independientes**: CollectBehavior -> LearnBehavior -> RecommendRoutine -> SimulateRoutine -> ExecuteRoutine. Cada verbo necesita un grant especifico, por fuente, finalidad, UID, tiempo y version. La autorizacion de TCC/macOS es necesaria donde aplique pero no sustituye un grant de Apollo. Un permiso de aprender no permite ejecutar; una demostracion o una sugerencia aceptada no amplian permisos. El ultimo escalon requiere preview/nonce one-use o grant de ejecucion previo igualmente acotado y revocable, con confirmacion nueva para consecuencias no compensables.

## 7. Etapas y evidencia

I reactiva: reaccion segura y recuperacion. II experiencial: outcomes/calibracion persistentes. III causal: comparaciones identificadas. IV constructiva: capacidades nuevas verificadas. V evolutiva: mejores metodos de aprendizaje fuera de muestra. VI generalizable: transferencia a dominios/hosts nuevos.

Las etapas no son titulos automaticos ni una escalera irreversible. Un componente puede ser maduro en una tarea y desconocido en otra. V y VI requieren programa experimental y pueden no alcanzarse con el diseno inicial.

## 8. Fuera de alcance garantizado

No prometer AGI, consciencia, acceso universal al kernel, lectura de pensamiento, descifrado de trafico, cero stutter externo, ahorro universal ni autoactualizacion root sin supervision. No exigir un score AIS 90 para declarar una funcionalidad correcta.

## 9. Criterio de cierre

Una entrega cierra cuando su cadena de datos y sus fallos son reproducibles, sus consumidores reales estan cableados y supera el gate funcional/de recursos correspondiente. Los claims de comprension, mejora predictiva, efecto causal y transferencia se aceptan por separado. Si falta medicion, el resultado es pendiente y el bloqueo se muestra con causa concreta.

Para aprendizaje de la persona, el cierre se evalua por separado como **P0 preferencias explicitas / P1 patrones autorizados / P2 ensayo Shadow / P3 ejecucion limitada / P4 mejora personal prospectiva**. Cada fase exige sus pruebas X45-X58 y evidencia del consumidor real. Estado de las cinco a la fecha de esta propuesta: **Pending**, sin evidencia de implementacion, instalacion, permisos obtenidos o beneficio medido. El cierre documental de esta especificacion no equivale al cierre funcional de ninguna fase.
