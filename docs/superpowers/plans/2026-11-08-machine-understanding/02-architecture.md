# Arquitectura: una comprension, varias fronteras

## 1. Propiedad

No crear un segundo decisor ni un nuevo servicio root. Introducir una region de comprension dentro del Core existente, respaldada por estado estructurado. Un modelo unico significa representacion, procedencia, objetivos y aprendizaje coherentes; no que todo tenga que caber en una red neuronal monolitica.

| Propietario | Responsabilidad |
|---|---|
| Adaptadores existentes | Observar fuentes y publicar hechos con calidad y costo |
| Context Agent de usuario | Contexto de sesion y, solo con permiso, contenido personal procesado localmente |
| `MachineUnderstandingRuntime` nuevo | Fusionar hechos, grafo, episodios, cobertura, automodelo y carencias; no actuar |
| `CognitiveRuntime` existente | Consumir una proyeccion tipada y decidir dentro de su autoridad actual |
| Assistant/Companion existente | Consultas y dialogo; solicita al propietario, no mantiene otra verdad sistemica |
| World Model/JEPA/NARS/Markov/MPC | Aportar predicciones, representaciones o restricciones con procedencia y dominio |
| ValueScheduler/Fabric | Ejecutar trabajo opcional sin bloquear el ciclo |
| Ledger/validadores/RSI | Cerrar outcomes, validar candidatos y activar generaciones autorizadas |
| Continuity/Safety/mediador | Limites no negociables de actuacion y costo |

## 2. Flujo completo

```text
Sistema / apps / perifericos / conectores autorizados
                 |
         adaptadores existentes
                 |
     validacion de esquema, unidad, reloj, permiso
                 |
          Event Mesh + hechos tipados
                 |
    WorldStateSnapshot + MachineUnderstandingSnapshot
                 |
     +-----------+-----------+------------------+
     |                       |                  |
 grafo y episodios       automodelo         mapa de cobertura
     |                       |                  |
     +-----------+-----------+------------------+
                 |
    UnifiedState: proyeccion acotada del mismo estado
                 |
  Core + expertos -> futuros con accion / sin accion
                 |
       arbitraje y gates existentes
                 |
      actuador existente -> receipt -> outcome
                 |
        Ledger -> aprendizaje y evidencia

Carencia detectada -> candidato de expansion -> scheduler
 -> replay/holdout/shadow -> validacion -> generacion RSI
 -> proyeccion mejorada o retirada del candidato
```

El grafo completo no se copia dentro de cada `UnifiedState`: compartir snapshot inmutable por `Arc` y producir una proyeccion de tamano fijo. Consultas costosas se resuelven fuera del ciclo y no se convierten en comandos.

## 3. Cinco vistas de la misma maquina

1. **Estructural:** aplicaciones, procesos actuales, servicios, dispositivos, redes, volumenes y restricciones disponibles.
2. **Dinamica:** actividad, flujos, colas observables, tendencias y transiciones; ausencia de un sensor no es inactividad.
3. **Contextual:** workflows e intenciones como hipotesis corregibles, no lectura de pensamientos.
4. **Temporal/causal:** episodios normales y excepcionales, pronosticos, alternativas y efectos atribuibles cuando existe evidencia suficiente.
5. **Propia:** que observa Apollo, que sabe predecir, que costo introduce, que permisos tiene y en que situaciones se equivoca.

Debe modelar tambien el funcionamiento sano: abrir y cerrar apps, transferencias, cambios de red, reproduccion, reposo, builds, conexiones de dispositivos y cambios de entorno. No necesita una crisis para aprender.

## 4. Grafo de entidades y relaciones

`CapabilityGraph` sigue describiendo capacidades. No convertirlo en un grafo de miles de objetos. El nuevo `MachineGraph` representa entidades y referencias opacas a capacidades existentes.

Clases iniciales: Host, Session, Application, ProcessInstance, Service, ResourcePool, Device, Display, NetworkPath, StorageVolume, Workflow y ApolloComponent. Objetos personales y documentos viven en el plano de usuario y llegan a root solo como clases/agregados permitidos.

Relaciones iniciales: Owns, ParentOf, UsesResource, AttachedTo, RoutesThrough, DependsOn, CoActiveWith y CompetesWith. `DependsOn` verificada requiere una fuente que la sostenga; una coincidencia solo crea `CoActiveWith`. Una relacion causal tiene otro tipo y autoridad, nunca se obtiene renombrando una asociacion.

Las consultas recorren vecindarios acotados. No se construye una arista para cada par de procesos ni se correlacionan automaticamente todos los sensores.

## 5. Identidad y coherencia

- `capability_revision` es exactamente la revision del `CapabilityGraph`, no una combinacion aritmetica con contexto.
- Usar revisiones separadas para contexto, permisos, topologia y modelos.
- Proceso actual: token de instancia derivado de nacimiento + host/epoca; PID solo sirve para resolver en runtime y nunca como identidad persistente.
- Historial: clases de aplicacion/dispositivo y origen local; no reusar tokens de instancia tras reiniciar.
- Sleep, logout, revocacion y cambio de hardware invalidan el trabajo afectado. El avance ordinario de ciclo no borra conocimiento historico.
- Un resultado de inferencia tiene ventana de frescura propia; una cicatriz archivada puede investigarse con un permiso nuevo sin pretender que sea una observacion actual.

## 6. Flujo de una expansion

Ejemplo sin averia: Apollo predice que termina un build, pero el consumo de I/O sigue elevado. Detecta una carencia sobre la fase de indexacion. Puede combinar contadores existentes de procesos/archivos autorizados, separar fases de workflow, probar si mejora la prediccion y publicar esa representacion al Core. No declara que encontro una dependencia IPC si solo observo coactividad.

Cada candidato referencia una fuente de verdad, una prueba y un consumidor real. Si no tiene consumidor o no mejora una tarea definida, no se promueve por aumentar cobertura nominal.

## 7. Fallos y degradacion

Un fallo del grafo, contenido, consulta o expansion devuelve una proyeccion `Unavailable` y deja al Core operar con su estado anterior valido o con su fallback actual. Nunca se bloquea restauracion, unfreeze o rollback esperando comprension profunda.

No usar `.ok()` silencioso en la construccion de estado: registrar error tipado, origen y terminal del embudo. La captura de errores no debe filtrar contenido personal a logs.

## 8. Limites del programa

No se promete observacion de instrucciones de todos los procesos, memoria privada, trafico cifrado, microarquitectura no documentada ni intencion interna de aplicaciones sin conector. La resolucion aumenta bajo demanda: equipo -> dominio -> entidad -> episodio -> traza autorizada. Eso acerca la comprension a la realidad sin instrumentar permanentemente cada bit.
