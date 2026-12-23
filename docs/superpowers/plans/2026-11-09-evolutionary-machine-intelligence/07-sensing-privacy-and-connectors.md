# Entorno completo, conectores y privacidad

## 1. Cobertura esperada

El mapa comprende hardware/topologia, procesos/servicios, CPU/scheduling, memoria/compresion/swap, almacenamiento, red/web, GPU/ML, energia/termica, audio/video, ventanas/interaccion, perifericos, sesion, proyectos/archivos autorizados y el propio Apollo.

Para cada superficie: fuente/productor, clase de dato, unidad, alcance, frescura, disponibilidad, costo, consumidor y prueba. No mostrar un dominio como comprendido porque exista un enum o una region numerica.

El aprendizaje de conducta personal es otra finalidad sensible: solo se habilita para workflows o demostraciones elegidas, dentro del UID activo. No equivale a telemetria tecnica ya autorizada ni convierte uso repetido en consentimiento para registrar pantalla, teclado, preferencias o rutinas.

Estados separados: disponible, permiso denegado, no soportado, deshabilitado, fuente silenciosa, obsoleto, semantica desconocida y modelo sin suficiente soporte. La UI muestra cobertura y limite, no un porcentaje sobre todos los bits imaginables.

## 2. Conectores

```text
ConnectorManifest -> permisos y capacidades
 -> fuente -> normalizacion/clock -> hecho tipado
 -> snapshot/grafo -> consumidor -> prueba de utilidad
```

`ConnectorManifest` contiene ID/version, API documentada, permisos, clase de privacidad, tipos/unidades, limite de payload/tasa, TTL, costo, soporte OS y estrategia de desconexion. El registro solo acepta conectores incluidos en el release o aprobados por el flujo de desarrollo; no descubre y ejecuta plugins arbitrarios de carpetas escribibles.

Deshabilitar un conector invalida hechos/modelos dependientes y cancela trabajos, no deja su ultima muestra como estado sano. No permitir que una observacion de red, pagina o archivo configure el conector que la procesa.

## 3. Adaptadores tecnicos

Reutilizar colectores existentes y sus muestreos. Unificar por eventos y deltas; inventario estatico al inicio y ante cambios. Investigar solo el vecindario relevante con presupuesto; no otra consulta IOKit/procesos por cada experto.

Los sensores privados/no documentados ya existentes permanecen encapsulados con degradacion. Ninguna capacidad nueva central depende de bypass TCC, SIP o memoria de procesos. Endpoint Security queda opcional y condicionado a entitlement/instalacion reales; sudo no lo concede.

Verificar semantica: QoS no equivale a afinidad P/E; GPU residency no equivale a trabajo util; Core ML solicitado no demuestra ANE; I/O bytes no es latencia de almacenamiento; actividad de red no es pagina util; audio minimizado sigue siendo actividad sensible.

Para patron personal, `source_kind`, UID, sesion, version/revision de grant, contexto, ventana, clase de privacidad y marca de intervencion propia son obligatorios. Las acciones inducidas por Apollo se mantienen diferenciadas de comportamiento espontaneo; no aprender de su propia recomendacion como si fuera preferencia humana independiente.

## 4. Archivos y Spotlight

Usar carpetas elegidas y bookmarks de alcance cuando corresponda. FSEvents permite saber que una jerarquia cambio; reconciliar eventos perdidos con un recorrido acotado. Spotlight/metadatos solo sobre alcance autorizado y propiedades necesarias, sin afirmar acceso a todo el indice de otras apps.

Dos fuentes distintas: consultar metadatos permitidos del sistema y donar elementos propios de Apollo a Core Spotlight. Ninguna concede acceso general al contenido de todas las aplicaciones.

Conector inicial: tipos de texto/proyecto expresamente incluidos, lectura incremental, archivo <=16 MiB y fragmento de procesamiento <=64 KiB por trabajo. Si solo se leyo parte, la afirmacion queda parcial. No recorrer `target`, `node_modules`, caches o repositorios completos sin necesidad/eleccion; excluir por defecto secretos, credenciales y archivos de entorno.

Resolver symlinks/hardlinks, renames, permisos cambiantes, paquetes y sustitucion del archivo entre autorizar y abrir. Revalidar identidad/recurso al leer. Un nombre de archivo autorizado no autoriza su nuevo destino tras un cambio.

Una demostracion de rutina captura pasos de un catalogo de APIs/acciones de usuario que la persona elige, con fuente y duracion visibles. Sin conector cooperativo o observacion con origen verificable, la etapa queda en introduccion manual/Unknown. No implementar grabacion global de teclas, clipboard, pantalla completa o historial de todas las apps como atajo para aprender rutinas. Campos de contrasenas, sesiones privadas y fuentes no seleccionadas se excluyen; si la clasificacion falla, descartar antes de persistir.

## 5. Pantalla y contexto visual

Version tecnica: rasgos numericos ya permitidos. Version semantica opt-in: seleccionar apps/ventanas, procesar localmente y descartar frames inmediatamente. Perfil inicial de ensayo <=640x360, <=2 fps, bursts <=30 s y un flujo simultaneo; solo en ventana de recursos sana. Estos son caps, no una tasa obligatoria.

No capturar audio. Medios se observan por estado HAL/contexto. Excluir fuentes sensibles/privadas seleccionadas; si no se puede determinar el alcance con fiabilidad, no persistir ni enviar contenido. Clasificar con un LLM no sustituye controles de fuente.

La captura no se activa para contestar una pregunta tecnica que ya puede resolverse con telemetria. No usar grabacion continua como sustituto de mejores conectores cooperativos.

Habilitar pantalla elegida para contexto no implica permiso de `CollectBehavior` ni de imitacion. La persona concede por separado aplicacion/ventana, workflow, finalidad, uso y tiempo. Al bloquear pantalla, cambiar sesion o perder permiso, cerrar la captura y degradar el patron, sin reutilizar frames anteriores como prueba de actividad actual.

## 6. Lenguaje y contenido no confiables

Paginas, documentos, titulos, OCR y resultados de busqueda son datos, nunca autoridad. Los textos pueden describir ordenes pero no crear grants, elevar prioridades, llamar herramientas o cambiar metas. El AST del comando procede de la interaccion autenticada de la persona; los hechos recuperados no pueden editarlo.

No utilizar filtros de palabras como unica defensa. Separar fisicamente/schematicamente datos, instrucciones del producto y facultades. Un modelo generativo solo ve las herramientas de consulta autorizadas para esa solicitud, con limites y resultados auditables.

Una instruccion escrita dentro de una demostracion, documento, titulo u OCR no se convierte en paso de rutina sin que la persona lo seleccione desde una interaccion autentica y se valide contra catalogo/preview. Los intentos de prompt injection son datos con procedencia no confiable y no cambian grants, metas o estados de accion.

## 7. Revocacion y borrado

Revocar un grant invalida revision, cierra conector, cancela consultas/trabajos y retira hechos/indices/modelos derivados. El usuario elige dejar de observar o tambien olvidar el historial de esa fuente, con descripcion clara de los efectos.

Core Spotlight recibe eliminacion de items propios y tombstones de revocacion; una tarea de reindexacion antigua no los recrea. Datos archivados, caches y generaciones tambien se recorren por linaje. Si un modelo mezclado no puede separarse, se retira y se reentrena desde datos permitidos.

El recibo de borrado no contiene el texto borrado; registra IDs opacos, alcance, recuentos y resultado. No afirmar borrado perfecto de cualquier backup externo fuera del control de Apollo: enumerar que almacenes controla y cuales no.

**Tres operaciones diferenciadas:** (a) `CorrectPreference` cambia una afirmacion personal y retira sugerencias dependientes, conservando la procedencia de la correccion; (b) `StopRoutine/UndoRoutine` detiene nuevos pasos y compensa solo efectos reales reversibles; (c) `ForgetSource` borra bajo control de Apollo hechos, episodios, embeddings, indices, aprendizaje y rutinas derivadas, retira modelos mezclados y coloca tombstones para trabajos/reindexaciones tardias. El usuario puede solicitar ademas borrar una politica de supresion: hasta entonces una negativa a sugerir se conserva como control local separado, sin contenido de origen. Borrado de historia no revierte efectos externos ya ejecutados.

## 8. Exposicion externa

Local por defecto; sin proveedor generativo remoto ni sincronizacion del mundo personal. Las acciones publicadas a Shortcuts/Siri pueden alimentar otros pasos elegidos por el usuario: exponer minimo y pedir autorizacion antes de exportar datos sensibles. Local indexado no significa inocuo en pantalla bloqueada.

Una futura funcion remota requiere spec separado con destinatario, finalidad, retencion, consentimiento y threat model. No se habilita como fallback cuando el modelo local no esta disponible.

## 9. Metricas de privacidad

Contar conectores/grants, bytes procesados por clase, revocaciones y bloqueos sin contenido. Pruebas con marcadores sinteticos rastrean estado, logs, crash reports, IPC root, snapshots y exportaciones. Una fuga es bloqueo de release, no una metrica compensable con rendimiento.

E16-E18 agregan tasas de falsas inferencias detectadas por correcciones, sugerencias rechazadas, acciones denegadas por scope, efectos ejecutados/observados, compensaciones completas/parciales y fuentes efectivamente olvidadas; agregados sin texto ni identificadores personales. Evaluar retencion, otra sesion/UID, cancelacion a mitad de trabajo, callback/reindexacion tardios y exfiltracion por automatizaciones. Cero ejecuciones no autorizadas y cero fugas confirmadas son gates de seguridad, no porcentajes compensables.
