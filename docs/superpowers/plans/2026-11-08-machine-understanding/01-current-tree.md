# Evidencia y punto de partida

Inspeccion de solo lectura del CURRENT tree el 2026-11-08. HEAD observado: `8710c9b`, rama `cursor/gold-distill-daemon-worker`. Hay numerosos cambios locales, incluidos archivos nuevos: HEAD no representa por si solo el codigo actual. No se verifico la version instalada durante esta tarea.

Las rutas de codigo de esta carpeta son relativas a la raiz del repositorio. Los simbolos se deben reconfirmar al iniciar cada entrega; no usar numeros de linea historicos como contrato.

## Que existe y que no implica

| Evidencia actual | Reutilizar para | Lo que NO demuestra |
|---|---|---|
| `engine/capability_graph.rs`: `CapabilityGraph`, maximo 64 capacidades | Disponibilidad y revision de hardware, sensores y actuadores | Un inventario semantico completo del equipo |
| `engine/platform.rs`: `PlatformAdapter`, `SimulatedPlatformAdapter` | Frontera de plataforma y pruebas sin macOS | Que todas las fuentes macOS ya tengan productor real |
| `engine/event_mesh.rs`: `EventEnvelope`, cola de 256; payload escalar, lifecycle y WebFlow | Transporte acotado, secuencia y degradacion | Eventos ricos de todas las dependencias del sistema |
| `engine/world_state.rs`: snapshot schema 3, features <=256, tres revisiones retenidas | Identidad, publicacion inmutable y proyecciones | Memoria temporal completa o causalidad |
| `engine/unified_cognitive_state.rs`: schema 2, regiones <=32 dimensiones | Entrada tipada comun de workload, memoria, scheduling, visual, I/O/red, medios, energia, supervivencia, causal y costo propio | Entendimiento integrado o cobertura real de cada region |
| `engine/cognitive_runtime.rs`: `CognitiveRuntime::decide/observe`, generaciones, salud y aceptacion de heads | Propietario del modelo operativo y consumo del aprendizaje | Que cada head aporte beneficio causal |
| `engine/companion_graph.rs`: asociaciones foreground/procesos por nombre | Prior observacional de workflows | Dependencias IPC verificadas, pertenencia exacta o causalidad |
| `engine/companion_plane.rs`: consentimiento, metas, cobertura y proyecciones | Plano de usuario ya existente | Vision semantica o lectura de documentos funcionando |
| `engine/assistant_api.rs`: `CognitiveCore`, consultas y memoria del Assistant | Fachada de consulta/contexto | Autoridad paralela al `CognitiveRuntime` de actuacion |
| `engine/context_agent.rs`: muestras numericas, IPC <=4 KiB, sin contenido rico | Sesion de usuario y separacion de privacidad | Acceso actual a titulos, texto o contenido de pantalla |
| `engine/experience_dynamics/`, `perceptual_experience.rs` y tick del daemon | Series temporales, escalas, proxies y trazas de experiencia | Medicion directa universal de input-a-pantalla |
| `engine/world_model.rs`, `world_model_sequence.rs`, `causal_dynamics.rs` | Dinamica aprendida, horizontes, comparacion con no actuar | Simulacion fiel de todo macOS |
| `engine/rsi.rs`, `evolvable.rs`, `dream_replay.rs` | Generaciones, superficies evolutivas y orden de investigacion | Reescritura libre del nucleo o que DREAM sea un simulador del SO |
| `engine/decision_ledger.rs`, `unified_cognitive_learning.rs`, medallones | Linaje y evidencia medida | Que correlacion o simulacion merezcan Gold |
| `engine/continuity.rs`, `value_scheduler.rs` y tick | Seguridad perceptual y costo de trabajo opcional | Presupuesto ilimitado por haber GPU disponible |

En esta tabla `engine/` significa `crates/apollo-engine/src/engine/`.

## Huecos que este programa debe cerrar

1. Falta un catalogo semantico compartido de entidades y relaciones con origen, unidad, confianza y caducidad.
2. La cobertura no debe inferirse porque exista un enum o una region numerica: se necesita productor, transporte, consumidor y prueba de frescura.
3. Las asociaciones de procesos no bastan para reconstruir un workflow, un cambio de dispositivo o una restriccion de recursos.
4. El automodelo debe distinguir lo que Apollo intento, lo que el SO acepto, el efecto medido, el costo propio y lo que desconoce.
5. La autoexpansion necesita un contrato de candidatos, utilidad de informacion, validacion, promocion y retirada; no otra fabrica desconectada de modelos.
6. El plano personal debe continuar separado del daemon privilegiado; metadatos opacos tambien pueden ser sensibles.
7. Hace falta una evaluacion de comprension del sistema independiente del score de optimizacion.

## Bloqueos deliberados que NO se eliminan por este plan

- `src/bin/apollo-optimizerd/microexperiment_tick.rs` mantiene `EXACT_LAB_PAIR_RECEIPTS_WIRED = false`. Abrirlo exige receipts reales de brazo, DecisionId, actuacion y ventana medida; proximidad temporal no basta.
- `src/bin/apollo-optimizerd/daemon_markov_tick.rs` mantiene `MARKOV_KERNEL_DURABLE_ROLLBACK_READY = false`. El prewarm de cache permitido no equivale a autorizar escrituras especulativas de kernel sin rollback duradero.
- `evolvable.rs` deja `StableCore` fuera de mutacion. Este programa conserva esa frontera.

## Dependencias documentales

- [Cognitive OS Companion](../../specs/2026-08-14-apollo-cognitive-os-companion-design.md): doble snapshot y privacidad. Este plan concreta la comprension y expansion; no sustituye su frontera de permisos.
- [Unified Cognitive Model](../../specs/2026-09-19-unified-cognitive-model-design.md): un Core, generaciones y absorcion de expertos.
- [Systemic Core v2](../2026-11-07-systemic-core-v2.md): dinamica multirrecurso y autoridad por ejes disponibles.
- [Experience Dynamics](../2026-11-07-experience-dynamics.md): medicion temporal de experiencia; es una fuente, no el objetivo completo.
- [Integridad de Experience](../../reviews/2026-11-08-experience-integrity-fixes.md): correcciones locales previas; pruebas de codigo no prueban beneficio en produccion.

## Uso de Graphify

Se consulto `graphify query 'CapabilityGraph UnifiedState CognitiveRuntime RSI Dream WorldStateSnapshot' --budget 800`. El grafo existente tiene 9,715 nodos, devolvio mayormente persistencia y no representa todas las adiciones recientes. Se utilizo como mapa orientativo y se contrastaron simbolos leyendo el CURRENT tree. No se inventan relaciones basadas en ese resultado ni se reconstruye todo el grafo para escribir documentos.

Durante implementacion, actualizar solo el alcance modificado cuando el extractor lo permita. Los enlaces de autoridad deben confirmarse con call sites y pruebas, no solo con el grafo.
