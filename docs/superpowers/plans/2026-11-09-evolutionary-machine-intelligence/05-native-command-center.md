# Apollo Command Center: interfaz nativa

## 1. Producto

App de usuario nativa, ligera y local. Una paleta flotante para consultar, buscar, expresar metas y revisar evidencia, mas vistas de detalle para Equipo, Actividad, Aprendizaje, Evidencia y Permisos. No es una pagina de marketing ni un chat que controle root mediante texto libre.

Stack propuesto: AppKit para `NSPanel`/ciclo de ventana y `NSStatusItem`, SwiftUI para contenido mediante hosting, cliente IPC asincrono con DTO versionados. Sin Electron, Chromium o WebView como runtime obligatorio. Proyecto nuevo `apps/apollo-companion/ApolloCompanion.xcodeproj`; daemon y contexto siguen en Rust.

Baseline de producto macOS 13. Build de la app con Xcode/SDK 26 o posterior para las integraciones opcionales descritas, manteniendo deployment target 13. La construccion Rust/CLI no exige ese SDK nuevo si no se empaqueta la app. APIs modernas quedan detras de disponibilidad de SO y manifiesto de build.

## 2. Entrada y navegacion

- Abrir desde icono del menu o app; atajo global configurable, propuesta inicial Command+Option+Space si esta libre.
- No reemplazar Command+Space de Spotlight, ni otro atajo, sin eleccion explicita. Si el registro falla, mostrar conflicto y conservar entrada por menu.
- No instalar un keylogger ni monitor global de todo el teclado para abrir la paleta. Solo registro de atajo del sistema, encapsulado y probado por version.
- Escape cancela la consulta/cierra la paleta; devolver foco a la app anterior. No seguir ejecutando una accion peligrosa porque se cerro la ventana.
- Lista navegable, detalle por seleccion y retorno estable; soporte de IME, pegado, VoiceOver, tamano de texto y Reduce Motion.

La UI no roba foco por nuevos insights. Notificaciones solo para hechos relevantes, permisos solicitados por el usuario o resultados que cambien una decision.

Ventana y estado visual en `@MainActor`; transporte/decodificacion y consultas en un actor cliente fuera del hilo principal. NSPanel debe aceptar teclado solo al abrirlo por interaccion autorizada; no monitorizar texto escrito en otras apps. Cerrar/cancelar no deja callbacks atrasados actualizando otra consulta o plan.

## 3. Composicion visual

Ancho deseado 720 pt, minimo 360 pt y maximo disponible de pantalla menos margenes; alto maximo 70% del area util. Lista con dimensiones estables y hasta ocho resultados inmediatos, scroll para el resto. El detalle se expande sin tapar el campo de entrada ni controles de confirmacion.

Tipografia y materiales del sistema, colores semanticos y controles reconocibles; iconos SF Symbols con labels accesibles. Sin paneles decorativos anidados, heroes, graficos innecesarios o animacion continua. Dark/light mode y multiples monitores, Spaces/fullscreen y cambios de escala son casos de prueba.

## 4. Tipos de resultado

| Resultado | Presentacion/accion |
|---|---|
| Estado | Resumen actual con timestamp y dominios desconocidos |
| Entidad | App, dispositivo, recurso, tarea o proyecto autorizado |
| Cambio | Diferencia entre episodios/snapshots comparables |
| Explicacion | Claims con fuente; distinguir hipotesis y dato |
| Prediccion | Futuro, horizonte, incertidumbre y limite de alcance |
| Meta/plan | Pasos, costo/riesgo, permisos y preview |
| Aprendizaje | Capacidad probada, rechazo o generacion retirada |
| Permiso | Alcance, finalidad, duracion, revocar/olvidar |
| Patron personal | Observado/inferido/expresado, fuentes, vigencia, incertidumbre, corregir/suprimir |
| Rutina sugerida | Objetivo propio, pasos, procedencia, ensayo sin efectos y alcance de grants necesarios |
| Ejecucion y feedback | Preview, estado por paso, resultado observado vs solicitado, detener, deshacer si es posible y evaluar beneficio |

Los resultados llevan IDs estables y no se ejecutan al cambiar de seleccion. Enter sobre una consulta consulta; una accion modificadora muestra preview/confirmacion segun su clase.

Las tarjetas de habitos son explicaciones, no autorizaciones. Mostrar siempre la diferencia entre «me lo dijiste», «lo observe» e «infiero que lo prefieres». Acciones visibles: «incorrecto», «prefiero otra cosa», «no lo vuelvas a sugerir», «ensayar sin hacer cambios», «aprobar pasos», «detener» y «olvidar lo aprendido de esta fuente». El control de no sugerir se mantiene distinto de borrar observaciones.

## 5. Ejemplos de interaccion

- Que esta haciendo mi equipo ahora.
- Que cambio desde que conecte el monitor.
- Que sostiene esta llamada y que recursos comparte con el build.
- Que sabes del proyecto que autorice y que no estas leyendo.
- Que pasaria si abro esta app mientras termina la transferencia.
- Mantiene fluida la llamada durante veinte minutos; no cierres nada.
- Que aprendiste hoy y como lo verificaste.
- Por que no actuaste y que gate lo impidio.
- Deja de observar esta carpeta y olvida lo que dependa de ella.
- Te ensene como preparo mi entorno para trabajar; que patron viste y en que te basas.
- Eso que hiciste no significa que quiera repetirlo; corrigelo y no lo propongas otra vez.
- Muestrame como repetiras los pasos sin ejecutar nada.
- Ejecuta solo estos pasos durante esta sesion y dime cuales podrias deshacer.
- Me ayudo de verdad o solo hiciste mas cosas; comparalo contra hacerlo yo.

Estas frases ilustran metas de producto; no se afirma que el parser actual las soporte. Cada una tiene representacion tipada y una prueba de extremo a extremo antes de anunciarse disponible.

Un ensayo devuelve un `SimulationReport` separado de la bitacora de acciones; nunca muestra un cambio futuro como si hubiera ocurrido. Una rutina ejecutada muestra estado por paso, efectos verificados y los que siguen desconocidos. Tras detener o intentar deshacer, la UI muestra compensaciones fallidas, efectos externos no recuperables y el recibo de cada resultado.

## 6. Lenguaje natural sin dependencia generativa

Version inicial: comandos y consultas estructuradas buscables con sugerencias; formularios/tokens para horizonte, entidad, alcance y meta. Esto funciona sin LLM. Una frase no reconocida muestra opciones en vez de inventar un comando.

Capa opcional de lenguaje: Foundation Models on-device cuando realmente este disponible, o proveedor local aprobado en fase posterior. Solo interpreta a un AST tipado y redacta sobre `AnswerBundle`; nunca recibe funcion de shell/root ni puede emitir permisos. El resultado se valida y los detalles factuales conservan referencias.

Modelo no listo, dispositivo no elegible, Apple Intelligence apagado, idioma no soportado, presion o error: volver al modo estructurado. No cargar un modelo propio gigante ni usar nube silenciosamente. [Disponibilidad de SystemLanguageModel](https://developer.apple.com/documentation/foundationmodels/systemlanguagemodel).

## 7. Integracion con Spotlight real y Atajos

Dos integraciones distintas, no prometer un plugin universal:

1. **App Intents/App Shortcuts:** acciones concretas de Apollo disponibles a las superficies soportadas. En macOS con acciones de Spotlight, publicar inicialmente Abrir Apollo, Mostrar estado, Mostrar cobertura y Ver aprendizaje. El usuario puede abrir el detalle para metas o permisos.
2. **Core Spotlight:** indexar solo elementos de Apollo expresamente elegidos, con TTL y deep link opaco. No indexar todas las metricas ni duplicar archivos personales ya indexados por el SO.

Los intents usan el mismo Command Gateway y restricciones que la paleta. Una automatizacion no equivale a consentimiento humano actual. No exponer en una respuesta de intent contenido sensible a Siri, Shortcuts, otro modelo o una pantalla bloqueada sin autorizacion especifica.

La documentacion de Apple presenta App Intents como via para acciones en Spotlight del Mac; el OS controla descubrimiento y presentacion, no Apollo. [Apple: acciones para Spotlight y Atajos](https://developer.apple.com/videos/play/wwdc2025/260/).

Core Spotlight publica contenido permitido en un indice local, pero la privacidad local no elimina necesidad de consentimiento/revocacion. Indexar esta apagado por defecto; borrar fuente/grant elimina items y tombstones impiden reindexacion tardia. [Apple: interfaz de busqueda](https://developer.apple.com/documentation/corespotlight/building-a-search-interface-for-your-app).

## 8. Respuesta y evidencia

Respuesta inmediata de cache valida o estado consultando en <=100 ms de UI; resultados parciales etiquetados y actualizados sin saltos de seleccion. Objetivo p95 <300 ms para consultas estructuradas calientes, <2 s para consultas de grafo acotadas. Generacion local opcional tiene deadline propio y no condiciona el resultado estructurado.

Detalle de evidencia: observado/inferido/predicho/simulado/causal, edad, calidad, referencias y faltantes. Aprendizaje muestra queued/running/pending-data/rejected/active/retired, no un porcentaje ficticio de consciencia.

Para rutinas personales, agregar identificacion de concesiones, revisiones de alcance, correcciones, origen espontaneo o inducido por Apollo, resultados medidos y baselines manuales. En la vista de Permisos, Collect/Learn/Recommend/Simulate/Execute se habilitan por separado y comienzan Off. Mostrar **P0-P4 Pending** hasta que cada contrato y prueba independiente de E16-E18 se apruebe; ocultar la opcion de ejecutar en versiones que no la soporten, sin simular un grant.

## 9. Migracion desde menubar actual

Mantener `apollo-menubar` y dashboard CLI mientras la app madura. Un solo propietario de icono/menu y suscripcion en cada modo; no dos procesos haciendo polling completo. La app puede empezar como cliente opt-in y reemplazar menu solo cuando usuario lo elija.

No eliminar binario viejo ni grants durante la migracion. No duplicar servicios de contexto. La app usa el broker del Context Agent, no inicia otro agente de sensores al abrir cada ventana.
