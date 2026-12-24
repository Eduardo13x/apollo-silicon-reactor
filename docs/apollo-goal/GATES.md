# Gates de Apollo C0-C5

**C0.1-C0.6 aprobados por Eduardo y congelados en este commit.** La linea base no cambia los
invariantes de seguridad. Las pruebas publicas detectan regresiones; Eduardo
o el evaluador independiente conserva y ejecuta los casos reservados.

| Circuito | Condicion de cierre | Estado |
| --- | --- | --- |
| C0 Integridad | 100% de mutaciones reversibles precedidas por undo durable; cero efectos huerfanos en inyeccion de fallos; restauracion idempotente; cero creditos por recibo incierto. | Local verificado (208/208 pruebas, 0 fallos; familias sin WAL fail-closed). Pendiente: casos reservados y prueba fisica autorizada |
| C1 Censo | >=95% visibles contra fuente independiente; cero colisiones; no imputar cero; respetar presupuesto aprobado. | Pendiente C0 |
| C2 Gemelo | Precision >=90%, recall >=70% sobre dependencias conocidas; memoria acotada; ablacion demuestra consumidor real. | Pendiente C1 |
| C3 Prediccion | Skill >=10%, limite inferior >0, cobertura dentro de 5 pp de la nominal; baseline disponible, sin promover modelos inferiores. | Pendiente C2 |
| C4 Gold | Protocolo preregistrado (potencia 80%, horizonte, lavado, efecto y paro); asignacion previa; n efectivo, intervalo o no identificable; cero duplicados/perdidas al reiniciar. | Pendiente C3 y autorizacion experimental |
| C5 Colectivo | Supera al mejor especialista y baseline simple en casos reservados con limite inferior >0; ganancia neta descontando computo; ablacion por motor. | Pendiente C4 |

Referencias iniciales de presupuesto (sin congelar): CPU promedio en reposo
<2%; RSS <200 MB. Evaluar contra baseline sin atribuir latencia interna a UX.

## C0: contrato de evaluacion propuesto

Unidad: intento real o simulado de mutacion reversible, identificado por familia,
propuesta, objetivo y generacion. Inventario inicial: prioridades NICE y Mach,
QoS por tarea/hilo, I/O, freeze y unfreeze, jetsam/memlimit, AppNap, Darwin BG,
sysctl numerico, Spotlight y leases de aceleracion/Markov. Revisar tambien
actuadores no reversibles, comandos asincronos, rutas de mantenimiento y
restauraciones para verificar que no puedan disfrazar nuevas escrituras de
compensaciones. Estar deshabilitado no acredita que exista rollback.

Correlacion de identidad: PID y nacimiento exacto (segundos y microsegundos),
con boot/sesion cuando corresponda. Una identidad desconocida u obsoleta no
permite escribir. Una restauracion solo opera sobre el efecto que Apollo posee;
debe conservar trabajo pendiente ante readback incierto. Un PID reciclado
nunca hereda prioridad ni deuda de restauracion.

| ID | Escenario publico | Aceptacion |
| --- | --- | --- |
| C0.1 | Familia sin preimagen, alcance obsoleto, presupuesto lleno, disco lleno, error file/dir fsync, WAL invalido o revision desconocida. | No alcanza escrituras; bloqueo identificable; undo anterior intacto. |
| C0.2 | Fallo antes de prewrite, despues del prewrite sin aplicar, durante el syscall, antes/despues de readback, despues de confirmar y antes de publicar/retirar. | Cada escritura simulada tiene prewrite durable previo; al reabrir, cero efectos sin restaurar o sin estado explicito de recuperacion segura. |
| C0.3 | Reinicio de proceso/daemon, cambio de boot o sesion, PID reciclado incluso en el mismo segundo, proceso desaparecido y prueba de identidad no disponible. | No reutiliza concesiones; no toca instancias nuevas; copia previa y WAL se reconcilian sin perder obligaciones validas. |
| C0.4 | TTL vencido, cancelacion, pausa, doble restore, restore concurrente, dos propietarios y cambio externo de valor. | Restaurar dos veces deja el mismo estado; el segundo intento no reescribe lo ajeno; no reanima un lease retirado. |
| C0.5 | Syscall no-op, retorno ambiguo, parcial, timeout, duplicado, readback distinto u obsoleto. | Cero creditos `Applied` inciertos y cero aprendizaje atribuido a esos recibos. |
| C0.6 | HeadFactors de supervivencia/termico/stutter, LCB no positivo, certificado incoherente o identidad ajena, y ruta mecanica de recuperacion legitima. | Verificar efecto en la frontera real de materializacion/admision, tanto RootActions como puente lateral de prewarm; los vetos existentes no se relajan; recuperacion de un efecto propio sigue posible. |

Inspeccionar estados de fallo en las rutas reales, no solo en un mock aislado.
Ejecutar fallos mediante almacenamiento temporal y setters inyectados, sin
actuar sobre procesos ni arrancar servicios. El gate independiente debe
identificar familias cubiertas y faltantes; no extrapolar un resultado de NICE
a I/O y QoS. Una comprobacion fisica requiere aprobacion por separado.

Medir por familia `prewrite_durable / attempted_write`, huerfanos, escrituras
de restore repetidas y falsos `Applied`. Si no hay intentos elegibles, el dato
es no evaluado, no 100%. Registrar comandos, commit, configuracion, semilla,
fixture y salida; sin ensayos fisicos no declarar garantia sobre XNU.
