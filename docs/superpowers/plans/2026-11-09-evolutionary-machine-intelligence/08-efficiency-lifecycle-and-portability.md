# Eficiencia y operacion sostenible

## 1. Presupuestos agregados

Heredar limites tecnicos del [plan previo](../2026-11-08-machine-understanding/06-efficiency-and-state.md): grafo <=2,048 nodos/8,192 aristas, hechos <=8,192, 256 episodios resumidos, 32 carencias, 8 candidatos, 16 activos, una investigacion corriendo y una pendiente latest-wins.

RSS incremental de comprension tecnica: `min(64 MiB, max(16 MiB, RAM / 256))`, limitado por Continuity y memoria fresca disponible. Da 32 MiB en 8 GiB y 64 MiB en 16 GiB. No es una reserva inicial ni una rama M1/M4.

Nuevos presupuestos propuestos:

| Plano | Cap inicial/objetivo |
|---|---|
| Broker/contexto incremental, sin modelo generativo | <=32 MiB adicionales |
| UI residente sin modelo | `min(128 MiB, max(48 MiB, RAM / 128))`, medir footprint real |
| Indice personal de Apollo | <=256 MiB en disco, opt-in; sin copia completa de documentos |
| Index de Spotlight donado por Apollo | <=1,000 items propios, TTL y reconciliacion |
| Investigacion/candidato nuevo | Una ejecucion; maximo 1 segundo de inferencia acotada salvo contrato de laboratorio aparte |
| Consultas | Una activa por ventana; maximo dos por sesion y cuota global del broker |
| Payload UI / respuesta | <=64 KiB / <=32 KiB por pagina |
| Patrones y rutinas personales | Por UID, <=128 episodios resumidos, <=64 patrones, <=64 preferencias, <=16 borradores, <=8 fuentes/workflows elegidos; Off por defecto |
| Ensayo de rutina | <=1 activo por sesion, <=8 pasos, snapshot inmutable, sin procesos ni actuadores privilegiados; cancelable por presupuesto |

El Context Agent ya tiene costo: medir delta, no reportar costo total como si fuera del componente nuevo. El total de Apollo incluye daemon, agente, UI, helpers, aceleradores y laboratorio. Los caps son gates de ingenieria a validar; no asumir que SwiftUI o una API los garantizan.

Modelo generativo local: apagado por defecto; presupuesto adicional explicito antes de habilitarlo y contabilizacion de memoria/energia. No esconder sus gigabytes en otro proceso ni descargar pesos por abrir una paleta.

Presupuesto propuesto para E16: <=8 MiB RSS adicionales dentro del cap del broker de 32 MiB; <=32 MiB de estado resumido en disco dentro de los 256 MiB del indice personal; 128 episodios, 64 patrones, 64 preferencias y 16 borradores por UID. Preferencias inferidas con TTL inicial maximo 30 dias y retencion mas corta configurable; preferencias declaradas y recibos de supresion tienen politicas distintas elegidas por la persona. Al alcanzar un cap, resumir/retirar contenido vencido y rechazar nuevos aprendizajes con causa visible; nunca evictar un receipt requerido para idempotencia, compensacion o auditoria activa. Medir estructura/indice/allocator, no solo payload; los caps son metas de ingenieria por verificar en E16. No tratar esos 256 MiB como licencia para guardar historial completo de UI. Rutinas aprobadas/receipts duraderos y evidencias de aprendizaje tienen presupuestos separados; desbordar la cola de conducta no afecta control, restauracion ni receipts sistemicos.

## 2. Trabajo critico y opcional

El ciclo no espera grafos profundos, indexacion, generacion, compilacion, consolidacion ni experimentos. Recibe una proyeccion de <=32 ejes con mascara y estado actualizado por eventos. Compartir snapshots inmutables; no serializar el grafo completo por cada query/status.

Objetivos incrementales del control: p95 <0.5 ms y p99 <1 ms por ingreso/proyeccion, p95 total <75 ms y regresion <=10% frente al baseline comparable. CPU adicional idle del nuevo cerebro <0.5% de un core; UI oculta <0.1% y total Apollo idle <1% cuando el baseline ya lo permita. Si el baseline incumple, registrar bloqueo previo y medir delta sin fingir aceptacion absoluta.

UI oculta no recibe status completo a 10 Hz. Suscripcion por cambios/deltas, cache fresca y actualizacion visible como maximo 2 Hz salvo evento relevante. Campo de busqueda debounce 150 ms, cancelacion del request anterior y latest-wins. No recalcular todos los expertos al escribir una letra.

## 3. Complejidad

- Ingreso indexado esperado O(1) por hecho; validar payload antes de asignar memoria.
- Adyacencia limitada, <=16 vecinos salientes por nodo, queries <=3 saltos/128 nodos.
- <=8 cruces de recursos registrados y DAG <=16 operaciones; sin combinaciones todos-contra-todos.
- Actualizar episodios por cambios y expirar por cuotas; no recorrer toda la historia por tick.
- Seleccion top-k sobre catalogo acotado, no ordenamiento completo de procesos si solo se requieren pocos objetivos.
- Busqueda de documentos por indice/deltas, no relectura de todo el home.
- Persistir snapshot compacto fuera del ciclo; el formato JSON de auditoria no es el motor de features.

Medir escalado a 100/1,000/10,000 entidades/eventos de ensayo y hasta saturacion de caps. Fuera de capacidad, truncar/rechazar con motivo. Un cap fijo no demuestra por si solo complejidad subcuadratica del camino completo.

## 4. Ciclo de vida

Estados por subsistema: Off, Starting, Shadow, Ready, Working, Paused, Degraded y Stopping. Separar el lifecycle evolutivo de candidatos. No llamar Active a un sensor meramente detectado.

Sleep, kill switch, cambio de sesion/capacidades o revocacion cancelan opcional y invalidan el alcance afectado. Wake inicia Recovery con fuentes desconocidas hasta recibir muestras frescas; no reclaim global post-wake.

Una rutina en curso conserva estado durable por `RoutineRunId` y idempotencia por paso; al perder sesion, permiso, target, condiciones o presupuesto, no inicia pasos nuevos y ejecuta solo compensaciones admitidas que sean necesarias y seguras. Tras reinicio, un trabajo ambiguo requiere reconciliacion y no repite un efecto externo sin prueba de idempotencia. El ensayo Shadow solo descarta su trabajo; no hay efectos que restaurar.

Continuity Protected reduce primero computo/IO propio. La UI puede responder parcial y el investigador esperar. Receipts, rollback/unfreeze y recuperacion conservan prioridad. Una consulta del usuario no justifica purges para hacer sitio al modelo.

## 5. Persistencia

Estado tecnico bajo `/var/lib/apollo/machine_understanding/`, root 0700/0600, checkpoint <=8 MiB y <=24 MiB con dos generaciones/staging. Integrar con manifiesto de generacion existente y no duplicar aprendizaje arbitrariamente en tres archivos.

Estado personal bajo Application Support del usuario, 0700/0600 y schema propio; retencion configurable dentro de cap. Configuracion de grants, conversaciones y documentos no se copia al archivo root de aprendizaje.

`PersonalBehaviorModel` y `RoutineLibrary` propuestos se almacenan por UID con source generation, consent revision, lineage, correction/tombstone epoch y schema separados. Caducar, revocar u olvidar una fuente invalida indices y modelos dependientes antes de publicar resultados tardios; no restaurar un `ExecuteRoutine` activo ni un permiso a partir de backup, migracion o cambio de host. Un status de rutina obsoleto no se presenta como ejecucion viva.

Atomicidad por staging/validacion/rename en mismo filesystem; un solo escritor. Coalescer trabajo opcional y mantener receipts de seguridad por su ruta duradera. Relojes de otro boot no se restauran como vivos. Estado futuro/corrupto se cuarentena por componente, no se borra todo Apollo.

## 6. Portabilidad

Core y contratos sin tipos AppKit/macOS. Adaptadores exponen capacidades, disponibilidad y limites. La UI nativa macOS es un cliente; otra plataforma puede usar otro cliente sin cambiar semantica de evidence/goal/receipt.

Un artefacto Apple Silicon portable con baseline existente para el daemon, seleccion dinamica y manifiesto de capacidades. La app mantiene deployment target 13 y disponibilidad de funciones modernas. No afirmar soporte Linux/Windows porque compile un mock.

No asumir afinidad fisica P/E ni que un backend este disponible en todos los chips. El router mide costo, latencia, precision y energia cuando existe sensor; un resultado CPU equivalente sigue siendo valido.

## 7. Retirada

Capacidad sin consumidor, de baja utilidad, obsoleta o costosa pierde prioridad y se retira. Conservar resumen de rechazo/deriva para no repetir la investigacion, pero dentro de la retencion. El sistema debe poder hacerse mas pequeno y preciso, no solo acumular motores.
