# Eficiencia, limites y sostenibilidad

## 1. Principio

Ampliar capacidad sin ampliar indefinidamente trabajo residente. El sistema necesita indices, invalidacion selectiva, retencion y seleccion por valor. Usar mas GPU o mas workers no es sinonimo de entender mas.

## 2. Complejidad prevista

| Operacion | Limite/estructura | Costo previsto |
|---|---|---|
| Ingreso de hechos | Mapa por fuente/entidad/descriptor + ventana dedup acotada | O(1) esperado por evento, sin garantia adversarial sin hashing resistente |
| Actualizacion de relaciones | Adyacencia y <=16 vecinos por nodo; indice inverso | O(grado local), no todos contra todos |
| Vencimiento | Buckets temporales/cola acotada y cuotas por tick | O(expirados) amortizado, cap por ciclo |
| Proyeccion del Core | <=32 valores preagregados | O(1) respecto a procesos/episodios |
| Consulta | <=3 saltos, <=128 nodos visitados, <=32 claims | O(V_visitados + E_visitadas), truncamiento explicito |
| Seleccion de candidatos | Heap/top-k sobre <=32 carencias | O(G log k), k<=8 |
| Transformacion declarativa | <=16 operaciones por candidato | O(16) por muestra admitida |
| Busqueda predictiva | Catalogo/horizontes ya acotados, sin productos cartesianos | Hereda limites del planner, no busqueda exhaustiva |
| Persistencia | Snapshot compacto + deltas coalescidos fuera del ciclo | O(estado retenido), nunca serializar todo por evento |

Subcuadratico se usa en sentido algoritmico sobre entidades/eventos, no como etiqueta de inteligencia. Un limite fijo evita explosiones, pero se exigiran curvas de escalado antes de afirmar que toda la implementacion es subcuadratica.

## 3. Limites iniciales

| Recurso nuevo | Limite |
|---|---|
| Nodos tecnicos residentes | 2,048 |
| Relaciones residentes | 8,192, maximo 16 salientes por nodo |
| Hechos vivos | 8,192 |
| Descriptores | 128, separados del catalogo de capacidades |
| Episodios resumidos | 256 |
| Carencias / candidatos / activos | 32 / 8 / 16 |
| Trabajos | Uno en ejecucion y uno pendiente latest-wins |
| Mensaje tecnico nuevo | 16 KiB maximo; canal numerico Context v1 conserva sus 4 KiB |
| Consultas | Una simultanea, respuesta <=32 KiB |
| Checkpoint tecnico | 8 MiB serializados, dos generaciones + staging <=24 MiB |
| Cola de persistencia | Capacidad uno con coalescencia; no sustituye receipts duraderos |

Los indices, strings y allocator overhead cuentan contra el limite RSS; no presupuestar solo los arrays f32. Al saturar: evictar efimeros vencidos, resumir relaciones debiles, rechazar nuevo trabajo y reportarlo. No borrar evidencia durable necesaria para rollback o auditoria activa.

## 4. Presupuesto por capacidad y estado

Sin ramas `if M1/M4`. Propuesta inicial para RSS incremental tecnico:

`cap = min(64 MiB, max(16 MiB, RAM_fisica / 256))`

Eso da 32 MiB en 8 GiB y 64 MiB en 16/32 GiB. El presupuesto efectivo es el minimo entre ese cap, Continuity y memoria disponible fresca; nunca reservarlo todo al inicio. Si no hay medicion fresca, aparcar expansion y conservar solo la vista barata.

Worker opcional utility: maximo uno para este subsistema, heredando un permiso del scheduler. No crear un pool por experto. GPU/Core ML solo si el router existente demuestra que paga su costo; no cargar un modelo adicional en reposo por cumplir la arquitectura.

El plano personal opcional tiene presupuesto independiente declarado y su costo tambien entra en el costo total de Apollo. No esconder RSS de un helper o acelerador fuera de las metricas del daemon. T11 empieza con metadatos/proyecciones y sin cargar un modelo generativo. Un modelo semantico grande requiere un contrato adicional de memoria y energia, permiso y medicion de utilidad; no queda habilitado por esta formula tecnica.

Objetivos de aceptacion incrementales, respecto al baseline del mismo arbol sin el subsistema:

- Ingreso/proyeccion en ciclo: p95 adicional <0.5 ms y p99 <1 ms.
- Ciclo total: p95 <75 ms y regresion <=10% en cargas comparables.
- CPU idle adicional <0.5% de un core, indicando convencion de medicion; CPU total del daemon idle <1% cuando el baseline ya lo permita.
- RSS dentro del cap anterior tras 24 horas, incluyendo indices y checkpoints en curso.
- Sin aumento sostenido atribuible de stutter, refaults ni underruns.
- Consultas/captura opcional no justifican violar continuidad; se cancelan o entregan parcial.

Si el baseline ya incumple un limite absoluto, registrarlo como bloqueo previo: no proclamar aceptacion ni culpar automaticamente al nuevo trabajo.

## 5. Politica de trabajo

Continuity Protected/Emergency/Recovery, sleep, kill switch, presion fresca alta o termica adversa cancelan expansion y trazas opcionales. Seguir recogiendo solo el minimo necesario para seguridad/recuperacion con fuentes ya existentes.

Quiescent mantiene inventario y heartbeat barato; no correr todos los modelos para descubrir que no cambio nada. La actividad del usuario, eventos, cambio topologico o una consulta despiertan el trabajo pertinente, no todos los expertos a la vez.

Cancelar por revision de capacidad/consentimiento y comparar resultado por identidad y ID antes de completar el permiso. Medir tiempo de ejecucion y demora de entrega por separado; no rechazar una tarea porque se confunde edad historica del episodio con revision del trabajo.

## 6. Persistencia y recuperacion

Estado tecnico propuesto: `/var/lib/apollo/machine_understanding/`, propietario root, directorio 0700 y archivos 0600. Estado personal opcional: dentro del Application Support del usuario con la misma restriccion a ese usuario. No mover contenido personal a `learned_state.json` root.

Un solo escritor; archivo temporal en mismo filesystem, validacion de tamano/schema/digest, flush segun durabilidad requerida, rename atomico y manifiesto de generacion. El hash detecta corrupcion; autenticacion depende de propiedad/permisos y del canal, no solo del hash.

Persistir resumenes tipados, linaje de candidatos, dedup durable y generacion activa. No persistir PIDs vivos, instantes monotonic reutilizables tras reboot, grants inferidos, frames ni contenido tecnico no autorizado.

Coalescer guardado tras 60 segundos de cambios y solo en ventana sana; seguridad/receipt durable mantiene su ruta existente. Reinicio reconstruye trabajos pendientes desde candidatos/episodios compatibles, revalida permisos y necesita muestras frescas antes de publicar hechos actuales.

Ante estado corrupto, futuro, ajeno al host o sobredimensionado: poner ese componente en cuarentena, conservar copia acotada para diagnostico y arrancar con cobertura desconocida. No reiniciar World Models/NARS/medallones existentes ni reactivar autoridad por importar historia.

## 7. Deuda y retirada

Todo sensor/candidato activo tiene contador de usos, mejora predictiva, costo y ultimo uso. Retirar tras 7 dias sin consumidor o tras perder utilidad durante ventanas evaluadas; mantener solo resumen de rechazo por <=30 dias, dentro del cap.

Un modelo sin consumidor no merece CPU. Un dato duplicado no merece almacenarse en otro motor. Una nueva metrica requiere productor, transporte, consumidor y prueba. Prohibir dashboards que muestren actividad interna como beneficio probado.
