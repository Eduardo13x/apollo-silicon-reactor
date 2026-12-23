# Decisiones, supuestos y fuentes

## 1. Decisiones propuestas

| Tema | Eleccion | Justificacion |
|---|---|---|
| Producto | Paleta propia nativa + integraciones OS opcionales | Dialogo/evidencia/control sin depender de la UI de Spotlight |
| UI | SwiftUI/AppKit, macOS 13 baseline | Experiencia nativa sin runtime Chromium adicional |
| Cerebro | Ampliar Core/RSI existentes | Evitar otro sistema de decision desconectado |
| Contexto | Plano personal de usuario separado de root | Menor privilegio, privacidad y revocacion |
| Lenguaje | Estructurado primero, generativo local opcional | Producto util sin modelo grande ni nube |
| Evolucion | Catalogo declarativo antes de codigo nativo | Autoexpansion comprobable con autoridad acotada |
| Codigo nuevo | Proposal-only hasta aislamiento/revision | Directorio + timeout + filtro no son sandbox |
| Investigacion | Contratos y holdout independientes | Evitar autopromocion y aprendizaje de los propios errores como verdad |
| Transferencia | Prior Shadow y recalibracion local | No importar autoridad ni permisos |
| Exito | Comprension, prediccion, causalidad y metaaprendizaje separados | No usar AIS como prueba de todas las capacidades |
| Comportamiento personal | Aprender solo workflows demostrados/seleccionados bajo grants por verbo | Inferir preferencias de coactividad equivoca intencion y consentimiento |
| Imitacion | Rutinas declarativas y ensayo sin actuadores antes de preview/ejecucion | Una simulacion no prueba que una accion ya sucedio |
| Correccion/olvido/undo | Operaciones separadas con invalidacion, compensaciones y limites visibles | Borrar una inferencia no revierte efectos externos |
| Potenciacion | Resultado humano elegido, baseline manual y estudio prospectivo | Fidelidad, engagement, AIS/Gold y cantidad de acciones no miden utilidad personal |

Son decisiones de diseno propuestas por este plan, no consentimiento ya obtenido para implementarlas o acceder a contenido.

**CURRENT vs propuesto:** el arbol inspeccionado muestra metadatos de contexto, mecanismos de consentimiento y metas existentes; no acredita `PersonalBehaviorModel`, `RoutineLibrary`, las variantes IPC de E16-E18, capturas autorizadas, rutinas ejecutadas ni mejoras reales. Esas capacidades se proponen para trabajo futuro y siguen Pending; no extender por inferencia el alcance de una autorizacion tecnica previa.

## 2. Fuentes primarias consultadas

Consultadas el 2026-11-09. La disponibilidad exacta de API se verifica contra el SDK y SO del release; no se asume que la Mac del usuario tenga la version mas nueva.

- [Apple: App Intents para Spotlight y Atajos](https://developer.apple.com/videos/play/wwdc2025/260/). Base de la via de acciones nativas; no es una API para incrustar libremente toda la paleta dentro de Spotlight.
- [Apple: busqueda con Core Spotlight](https://developer.apple.com/documentation/corespotlight/building-a-search-interface-for-your-app). Base para elementos propios indexados y busqueda; no concede acceso universal a los datos de otras apps.
- [Apple: NSPanel](https://developer.apple.com/documentation/appkit/nspanel). Referencia de contenedor nativo; el comportamiento de foco/Spaces/fullscreen se prueba como parte de producto.
- [Apple: SMAppService](https://developer.apple.com/documentation/servicemanagement/smappservice). Registro/estado de helpers desde macOS 13; no implica que migrar instalacion legacy sea automatico.
- [Apple: SystemLanguageModel](https://developer.apple.com/documentation/foundationmodels/systemlanguagemodel). Verificar disponibilidad del modelo on-device; ofrecer modo estructurado si no esta listo o permitido.
- [Apple: entitlement Endpoint Security](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.endpoint-security.client). Fuente opcional que necesita autorizacion de plataforma, no sudo.
- [Apple: FSEvents](https://developer.apple.com/library/archive/documentation/Darwin/Conceptual/FSEvents_ProgGuide/Introduction/Introduction.html). Notificaciones de cambios de jerarquias; no conocimiento semantico de archivos.
- [Apple: ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit). Referencia para captura seleccionada con permiso; no lectura de pantalla habilitada por este documento.

Las fuentes de Apple respaldan posibilidades/limites de integracion. No respaldan afirmaciones de consciencia, eficacia de Apollo, metaaprendizaje logrado o ganancias medidas en esta Mac.

## 3. Base interna

- [Cognitive OS Companion existente](../../specs/2026-08-14-apollo-cognitive-os-companion-design.md).
- [Unified Cognitive Model](../../specs/2026-09-19-unified-cognitive-model-design.md).
- [Systemic Core v2](../2026-11-07-systemic-core-v2.md).
- [Plan de comprension y autoexpansion del 8 de noviembre](../2026-11-08-machine-understanding/README.md).

Estas especificaciones son evidencia de intencion/documentacion, no prueba de implementacion. El mapa de CURRENT tree de esta carpeta distingue lo observado de lo propuesto.

## 4. Preguntas pospuestas con default seguro

| Pregunta | Default hasta decidir |
|---|---|
| Que archivos/pantallas puede leer | Ninguno nuevo; fuentes seleccionadas opt-in |
| Que atajo global usar | Proponer uno libre, menu siempre disponible |
| Que modelo generativo usar | Ninguno obligatorio; on-device disponible solo si se habilita |
| Puede enviar datos fuera del equipo | No en este programa |
| Puede activar codigo nuevo el mismo | No; propuesta/laboratorio y release revisado |
| Puede ejecutar metas sin confirmacion repetida | Solo bajo grant especifico, acotado y revocable |
| Puede cambiar validadores/seguridad | No como facultad del motor evolutivo |
| Debe reemplazar Spotlight | No; complementar con paleta y APIs soportadas |
| Puede aprender mis habitos de toda la computadora | No; CollectBehavior/LearnBehavior Off hasta seleccionar workflow y grants explicitos |
| Puede usar observacion/aprendizaje para imitar o ejecutar | No; Recommend/Simulate/Execute separados, preview y version valida |
| Puede tomar repeticion como preferencia o consentimiento | No; inferencia corregible, preferencia expresa prevalece, frecuencia sin autoridad |
| Puede usar una simulacion como accion real/Gold | No; ensayo solo con adaptadores sin efectos y marca Simulated |
| Puede deshacer cualquier cosa que hizo | No; solo compensaciones confirmadas, conservar Partial/Failed e irreversibles |
| Como demuestra que me potencio | Metricas humanas predeclaradas y comparacion prospectiva manual vs consejo vs ejecucion, con negativos/costo |

No hace falta resolver todas estas preguntas para construir Corte A; si se alcanza una facultad sensible se obtiene su decision antes de habilitarla.

## 5. Riesgos que bloquean una entrega

Dos cerebros activos con verdad/autoridad distintas; autenticacion de peer por datos declarados; UI root; codigo candidato ejecutado sin aislamiento; fuga de contenido o export por intent; Gold sin receipt; promocion con leakage; memoria creciente sin cap; rollback incompleto; claims sobre ANE/UX/causalidad no medidos.

Extension E16-E18: vigilancia personal no consentida, mezclar UID, aprender preferencias a partir de sugerencias de Apollo, recomendacion obsoleta tras correccion, simulacion con efectos reales, promocion por fidelidad sin permiso, replay de plan/nonce, undo ficticio, revocacion que no alcanza derivados o datos sensibles en root/Spotlight son bloqueos de release. X45-X58 exige prueba reproducible para cada ruta.

Tratar cada riesgo con prueba reproducible y bloqueo concreto. No resolverlo anadiendo otro contador ni afirmando que siempre se necesita mas tiempo sin identificar el enlace faltante.

## 6. Ambicion y precision

La ambicion es abierta: ampliar conocimiento y capacidades verificables en un entorno cada vez mas rico. Los recursos, permisos y criterios de verdad son explicitos. Es compatible aspirar a mucha mas inteligencia y rechazar afirmaciones que los datos aun no sostienen.

La etapa mas avanzada no se define por cuanto codigo escribe Apollo, sino por si descubre capacidades utiles nuevas, conserva lo aprendido, mejora su metodo en problemas no vistos y puede demostrarlo frente a alternativas mas simples.

En comportamiento personal, la escala propia es P0 preferencia explicita, P1 patron autorizado, P2 propuesta ensayada, P3 actuacion consentida y P4 beneficio de tarea demostrado. **Estado de todas a 2026-11-09: Pending/no implementado ni desplegado por esta especificacion.** La persona es propietaria de sus objetivos y correcciones; la habilidad de sugerir o imitar no sustituye la evaluacion de valor real.
