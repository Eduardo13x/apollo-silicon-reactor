# CURRENT tree y diferencias con el destino

Inspeccion documental y de fuentes relevantes el 2026-11-09. HEAD: `8710c9b`, rama observada `cursor/gold-distill-daemon-worker`, arbol con numerosas modificaciones y archivos no registrados. Esta no es una auditoria exhaustiva ni una inspeccion del daemon instalado.

## 1. Piezas existentes

| Ruta desde la raiz | Hecho observado | Uso en To-Be |
|---|---|---|
| `src/bin/apollo-menubar.rs` | Binario Rust con tray/menu, consulta `GetStatus` y `Subscribe` | Mantener cliente ligero/compatibilidad durante migracion |
| `crates/apollo-engine/src/engine/assistant_api.rs` | `CognitiveRequest/Reply`, facade `CognitiveCore`, goals, grants, JEPA y memoria propia | API/fachada de usuario, no otro decisor sistemico |
| `crates/apollo-engine/src/engine/protocol.rs` | `DaemonRequest::Cognitive`, requests de contexto/WebFlow y clasificacion privileged | Extender con canal de sesion especifico, no hacer publicas mutaciones root |
| `src/bin/apollo-optimizerd/socket_handler.rs` | Bloquea requests privileged para peers no root; contexto tiene excepcion de agente confiable/usuario console | Construir autorizacion de sesion compatible y mas precisa |
| `crates/apollo-engine/src/engine/companion_plane.rs` | Hipotesis, consentimiento por verbos, preferencias y contexto numerico | Extender alcance/revocacion y separar verdad tecnica de personal |
| `crates/apollo-engine/src/engine/context_agent.rs` | IPC numerico acotado, sin contenido rico | Base del broker de sesion, no canal para texto a root |
| `crates/apollo-engine/src/engine/cognitive_runtime.rs` | Runtime de decision, generaciones, observe y salud de heads | Core operacional unico |
| `crates/apollo-engine/src/engine/{world_state,unified_cognitive_state,capability_graph}.rs` | Snapshots, regiones, schemas y capacidades | Base del mapa integrado del entorno |
| `crates/apollo-engine/src/engine/{rsi,evolvable,dream_replay}.rs` | Superficies acotadas, compilacion de candidato, replay de orden de investigacion | Evolucion con nuevas pruebas de aislamiento/metaaprendizaje |
| `crates/apollo-engine/src/engine/experience_dynamics/` | Estado temporal de experiencia agregado y acotado | Una de las fuentes, no todo el universo de Apollo |
| `crates/apollo-engine/src/engine/personal_behavior.rs` | Prototipo nuevo de patrones tipados con grants runtime, correcciones, olvido por fuente y consejo sin accion | Primer nucleo reutilizable para futuro broker de usuario; 11 pruebas contractuales |
| `src/bin/apollo-behavior-lab.rs` | Herramienta nueva de demostracion explicita JSONL, memoria de sesion sin captura ni almacenamiento automatico | Ensayo local de imitacion/correccion/olvido; 5 pruebas y flujo real por terminal |

No se encontro proyecto Swift/Xcode de producto en los archivos listados; existe un ensayo Swift en `scripts/analysis/presentation_trial.swift`. La app nativa descrita aqui es nueva, no un cambio cosmetico de ese ensayo. El Behavior Lab añadido durante esta entrega no es el broker autenticado ni una app nativa.

## 2. Huecos prioritarios

### API visible no equivale a producto interactivo

`CognitiveRequest` ya incluye consultas, metas y grants, pero varias requieren root. Una app de usuario no puede simplemente llamarlas sin nueva autorizacion de sesion. No resolverlo ejecutando SwiftUI como root ni marcando todas esas operaciones como publicas.

El Assistant conserva su propio `CognitiveCore` con JEPA/memoria/router mientras existe `CognitiveRuntime` de actuacion. Debe quedar claro quien es facade y quien es propietario de estado/decision. No crear un tercer modelo autonomo en la UI ni borrar el estado del Assistant como atajo.

### Compilar un candidato no demuestra aislamiento

`compile_isolated_rust` crea un directorio, filtra cadenas, invoca Cargo offline y limita tiempo. En el cuerpo inspeccionado no hay una frontera de VM ni una bajada explicita de privilegios. Esa funcion no se tratara como sandbox seguro para codigo arbitrario, especialmente si el llamador tiene privilegios. El To-Be usa DSL declarativo primero; codigo nativo nuevo requiere aislamiento independiente.

### Cobertura y significado

El contexto actual tiene muchas clases numericas, pero no es un modelo semantico de todas las apps/archivos/dispositivos. Las declaraciones de APIs, los contadores y los embeddings no prueban que cada ruta tenga productor, transporte y consumidor vivo.

### Causalidad y kernel

Conservar los bloqueos deliberados de receipts exactos del Lab y rollback durable de Markov descritos en el [mapa previo](../2026-11-08-machine-understanding/01-current-tree.md). Ningun objetivo de evolucion permite cambiar flags para simular progreso.

## 3. Dependencias del plan anterior

| Bloque anterior | Reutilizacion aqui |
|---|---|
| T0-T4: contratos, ingreso, grafo, consulta, automodelo | Fundacion del Cognitive World; E00-E02 de este plan |
| T5-T7: prediccion, carencias, expansion y evaluacion | E06-E08, anadiendo metaaprendizaje explicito |
| T8-T10: receipts, consumo y observabilidad | E09-E10 |
| T11: contexto personal | E12, con conector y app nativa nuevos |
| T12: propuestas de codigo | E13, con aislamiento como requisito duro |
| T13: integracion | Gates por corte de esta carpeta |

Esta tabla es una dependencia documental, no una lista de tareas ya implementadas. Al retomar, buscar simbolos/tests y marcar solo lo demostrado. Si los contratos entran en conflicto, la ampliacion debe quedar explicita en el contrato congelado, no repartida entre dos specs contradictorios.

## 4. Grafo y fuentes

Se consulto `graphify query 'CompanionState CognitiveCore assistant menubar UserContext' --budget 600`. El grafo existente tiene 9,715 nodos y enlaza contexto/menubar con decision y mantenimiento. Es anterior a varias adiciones: se contrastaron call sites actuales y no se utiliza como certificacion de wiring.

Fuentes externas consultadas: documentacion de Apple sobre App Intents/Spotlight, Core Spotlight, AppKit, Service Management y disponibilidad del modelo local; enlaces y limitaciones en [12-decisions-and-sources.md](12-decisions-and-sources.md).
