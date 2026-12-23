# Apollo: comprension integral y autoexpansion del equipo

Fecha: 2026-11-08. Estado: propuesta para revision; no implementada ni desplegada.

Ampliacion de producto: [To-Be Evolutionary Machine Intelligence del 9 de noviembre](../2026-11-09-evolutionary-machine-intelligence/README.md), con Command Center nativo, integracion Spotlight/Atajos y programa de metaaprendizaje. Esta carpeta conserva la fundacion tecnica; la nueva especifica las ampliaciones sin afirmar que ya esten implementadas.

## Proposito

Hacer evolucionar el Core actual hacia un modelo operativo integrado de la maquina y de su propia participacion en ella. No limitar Apollo a explicar tirones, medir presion, emitir boosts o perseguir AIS. Debe representar que existe, que depende de que, que esta ocurriendo, como cambia, que pretende conseguir el usuario cuando lo haya autorizado, que podria pasar y que desconoce.

La autoexpansion significa descubrir carencias de conocimiento, investigar con fuentes autorizadas, crear representaciones y predictores, comprobarlos e integrar o retirar capacidades por su utilidad. No significa memoria ilimitada, consciencia subjetiva demostrada, lectura de todos los bits ni capacidad de asignarse permisos.

## Resultado visible

Apollo deberia poder responder con evidencia y limites:

- Que esta haciendo mi equipo, aunque no tenga ningun problema de rendimiento.
- Que aplicaciones, servicios, dispositivos y recursos sostienen mi actividad actual.
- Que ha cambiado, que efectos son esperables y cuales siguen siendo inciertos.
- Que ocurriria probablemente si abro una aplicacion, conecto una pantalla, compilo, cambio de red o dejo el equipo en reposo.
- Cuanto cuesta el propio Apollo y cuando conviene que deje de trabajar.
- Que acaba de aprender, como lo comprobo, donde aplica y cuando dejo de ser valido.
- Que no puede observar y que permiso o conector haria falta, sin fingir cobertura.

## Lectura

| Documento | Contenido |
|---|---|
| [01-current-tree.md](01-current-tree.md) | Evidencia del arbol actual, piezas reutilizables y huecos |
| [02-architecture.md](02-architecture.md) | Arquitectura, propiedad, flujos y limites de autoridad |
| [03-contracts.md](03-contracts.md) | Tipos, identidad, unidades, consultas y compatibilidad |
| [04-perception-and-privacy.md](04-perception-and-privacy.md) | Cobertura del equipo, macOS, contenido y consentimiento |
| [05-understanding-and-expansion.md](05-understanding-and-expansion.md) | Aprendizaje, conocimiento, RSI y expansion comprobable |
| [06-efficiency-and-state.md](06-efficiency-and-state.md) | Complejidad, presupuesto, persistencia y recuperacion |
| [07-implementation-plan.md](07-implementation-plan.md) | Tareas ordenadas, interfaces, pruebas y commits propuestos |
| [08-verification-and-release.md](08-verification-and-release.md) | Matriz adversarial, experimentos, build y despliegue |
| [09-decisions-and-risks.md](09-decisions-and-risks.md) | Decisiones, supuestos, riesgos y fases posteriores |

## Alcance de las entregas

1. **Mapa vivo del equipo:** entidades, relaciones y cobertura verificable; solo observacion.
2. **Comprension temporal:** episodios, predicciones y un automodelo explicito, tambien durante actividad normal.
3. **Autoexpansion acotada:** nuevas combinaciones y representaciones sobre sensores autorizados; evaluacion y retirada automatica.
4. **Uso operacional:** el Core consume esas representaciones para sus acciones existentes; autoridad y evidencia causal siguen separadas.
5. **Contexto personal opcional:** archivos y pantalla solo mediante concesiones especificas; desactivado inicialmente.
6. **Evolucion de codigo opcional:** candidatos aislados, revisados y desplegados por el canal oficial, nunca autocarga de codigo root.

Las primeras cuatro entregas forman el programa principal. Las dos ultimas tienen contratos y tareas separados: no bloquean la comprension tecnica del equipo y no quedan autorizadas por pedir este plan.

## Condiciones de exito

- Una sola autoridad de decision sistemica: el Unified Core existente con sus gates.
- Comprension evaluada mediante inventario, reconstruccion de relaciones, prediccion fuera de muestra, incertidumbre y consultas verificables; no mediante cantidad de modelos.
- Beneficio de una accion evaluado aparte mediante medicion atribuible y comparacion valida con no actuar.
- El nuevo trabajo reduce primero su propio costo ante carga o incertidumbre.
- Linux/Windows quedan preparados por contratos; no se anuncian adaptadores inexistentes.
- No se reinicia aprendizaje, no se inflan AIS/Gold y no se reactivan gates deliberadamente cerrados.

## Como ejecutar despues de aprobar

Seguir las tareas y checkpoints de [07-implementation-plan.md](07-implementation-plan.md). Un propietario de APIs, una sola via Cargo, una revision adversarial conjunta por entrega y una integracion release por corte desplegable. No compilar release por cada documento o pequeno cambio.

Esta carpeta es un plan, no una afirmacion de que Apollo ya comprenda toda la maquina. No se ejecuto build, deploy, captura de pantalla, lectura de contenido personal ni modificacion del daemon al prepararla.
