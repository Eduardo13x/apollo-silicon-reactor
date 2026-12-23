# APOLLO: Evolutionary Machine Intelligence

Fecha inicial: 2026-11-09. Actualizacion de codigo: 2026-11-10. Estado: To-Be integral con componentes funcionales en el repositorio, broker local de usuario, evaluador de resultados y cliente nativo en desarrollo. Los cortes E00-E18 no equivalen a un producto completo instalado ni a beneficios causales demostrados.

## Norte

Una inteligencia de maquina situada y evolutiva que utiliza el equipo como entorno de aprendizaje: observa, construye explicaciones, predice, experimenta con seguridad, actua con autoridad limitada y mejora su capacidad de aprender. Optimizar macOS es una aplicacion importante de esa inteligencia, no su definicion completa.

El usuario interactua mediante **Apollo Command Center**, una paleta nativa tipo Spotlight, y mediante las integraciones del sistema disponibles. Puede preguntar por el equipo, explorar evidencia, corregir hipotesis, expresar metas, autorizar capacidades y revisar lo que Apollo acaba de aprender.

No se promete consciencia, AGI, conocimiento de todos los bits ni acceso a todo por ejecutar como root.

## Ampliacion: aprender, imitar y potenciar el trabajo de la persona

**CURRENT observado:** hay piezas de consentimiento, contexto numerico, Assistant, metas y memoria tecnica; esto no demuestra aprendizaje de preferencias personales, imitacion de rutinas ni automatizacion end-to-end instalada. El inventario de [01-current-tree-and-gap-map.md](01-current-tree-and-gap-map.md) es una fotografia documental de un arbol modificado y no certifica el daemon activo.

**To-Be propuesto:** con permisos separados, Apollo aprende patrones de actividades elegidas por la persona, muestra su procedencia e incertidumbre, acepta correcciones, propone rutinas declarativas, las ensaya sin efectos reales y las ejecuta solo con consentimiento de actuacion especifico. Mide si mejoran un resultado definido por la persona frente a hacer el trabajo manualmente. La repeticion de una conducta no demuestra intencion, preferencia o autorizacion; una imitacion precisa puede ser inutil y debe rechazarse. Este programa tiene su propio estado de aceptacion y no obtiene autoridad de AIS, Gold ni RSI.

**Estado de cierre a 2026-11-09:** P0-P4 definidos como gates de producto, todos **Pending**. Hay un prototipo manual y aislado de P0 en Rust con 11 pruebas del modelo y 13 del laboratorio CLI/almacen local opt-in, documentado en [13-implementation-evidence.md](13-implementation-evidence.md); aun no hay broker de sesion autenticado, app nativa, fuentes reales consentidas ni evidencia de beneficio. P0: preferencias explicitas y correccion; P1: observacion opt-in y patrones con linaje; P2: propuestas y ensayo Shadow sin efectos; P3: planes tipados con confirmacion/receipts/undo limitado; P4: beneficio prospectivo en tareas y retirada por deriva. Documentar o probar un modulo no da permiso para activar una fase.

## Documentos

| Archivo | Funcion |
|---|---|
| [00-to-be-spec.md](00-to-be-spec.md) | Especificacion maestra, requisitos y resultados esperados |
| [01-current-tree-and-gap-map.md](01-current-tree-and-gap-map.md) | Estado observado, huecos y relacion con el plan anterior |
| [02-architecture-and-ownership.md](02-architecture-and-ownership.md) | Componentes, propietarios, confianza y flujos |
| [03-world-model-and-memory.md](03-world-model-and-memory.md) | Entorno, conocimiento, memoria y automodelo |
| [04-evolution-and-metacognition.md](04-evolution-and-metacognition.md) | Curiosidad, autoexpansion, metaaprendizaje y transferencia |
| [05-native-command-center.md](05-native-command-center.md) | App nativa, paleta, Spotlight, Atajos y conversacion |
| [06-contracts-and-authority.md](06-contracts-and-authority.md) | IPC tipado, metas, grants, propuestas y receipts |
| [07-sensing-privacy-and-connectors.md](07-sensing-privacy-and-connectors.md) | Cobertura integral, archivos, pantalla y privacidad |
| [08-efficiency-lifecycle-and-portability.md](08-efficiency-lifecycle-and-portability.md) | Complejidad, presupuesto, persistencia y degradacion |
| [09-implementation-plan.md](09-implementation-plan.md) | Tareas, archivos, pruebas, dependencias y commits |
| [10-test-and-evidence-matrix.md](10-test-and-evidence-matrix.md) | Aceptacion funcional, causal, adversarial y de investigacion |
| [11-delivery-and-operations.md](11-delivery-and-operations.md) | Cortes desplegables, firma, migracion y operacion |
| [12-decisions-and-sources.md](12-decisions-and-sources.md) | Decisiones propuestas, fuentes primarias y limites |
| [13-implementation-evidence.md](13-implementation-evidence.md) | Estado implementado verificable, comando manual y gates pendientes |
| [14-integrated-local-slice.md](14-integrated-local-slice.md) | Broker de usuario, consulta sistemica, cliente nativo, evaluador y cierre factual por fase |

## Decision de producto recomendada

**Paleta propia nativa + integraciones opcionales del sistema.** La paleta funciona desde macOS 13 con SwiftUI/AppKit y no depende de Apple Intelligence. App Intents y Core Spotlight se incorporan con comprobaciones de disponibilidad, consentimiento y un contrato de datos minimo. No se inyecta UI en el proceso de Spotlight ni se sustituye su indice.

Alternativas: una paleta web seria mas facil de compartir entre plataformas, pero agregaria runtime y memoria; depender solo de Spotlight limitaria el dialogo, la evidencia y el control de permisos. La opcion recomendada es una propuesta de este documento, no una decision ya aprobada o implementada.

## Primeras entregas utiles

1. Backend con mapa del equipo y consultas verificables.
2. Paleta nativa de solo lectura, evidencia y cobertura; el daemon sigue funcionando si la app se cierra.
3. Metas tipadas y acciones existentes mediante preview/consentimiento, sin sudo en la UI.
4. Autoexpansion de representaciones/predictores con evaluacion y retirada automatica.
5. Cierre causal y aprendizaje operacional, separado de la calidad de las explicaciones.
6. Contexto personal y conectores opt-in; evolucion de codigo y transferencia como fases controladas posteriores.
7. Aprendizaje de comportamiento autorizado, ensayo de rutinas y optimizacion de resultados personales por E16-E18, de forma independiente a la investigacion de codigo E13-E15.

## Relacion con lo anterior

Esta carpeta es el To-Be de producto y programa. El [plan de comprension del 8 de noviembre](../2026-11-08-machine-understanding/README.md) conserva sus contratos tecnicos salvo las ampliaciones expresas de esta carpeta. No repetir trabajo si esos modulos se implementan entre sesiones: verificar el CURRENT tree y marcar tareas ya demostradas por sus pruebas.

Todos los modulos, procesos y tareas nuevos estan identificados como propuestos. Una etapa de investigacion no se presenta como capacidad conseguida por tener un nombre o una interfaz.

La extension de comportamiento se especifica en R19-R23, los contratos de [06](06-contracts-and-authority.md), las tareas [E16-E18](09-implementation-plan.md) y los escenarios [X45-X58](10-test-and-evidence-matrix.md). La fundacion T11 del plan del 8 de noviembre es prerequisito reutilizable; no crea una segunda memoria personal ni un segundo ejecutor.

## Limites de esta tarea

El primer corte manual queda registrado en [13](13-implementation-evidence.md). El siguiente corte implementa el broker `src/bin/apollo-companiond.rs`, `behavior_evaluation.rs`, pruebas de IPC y codigo de Command Center bajo `apps/apollo-companion/`. Ambos mantienen captura personal y ejecucion externas deshabilitadas. No se cambia sudo, ni se reinicia o despliega el daemon. Consultar [14](14-integrated-local-slice.md) para evidencia, alcances y gates que permanecen abiertos.
