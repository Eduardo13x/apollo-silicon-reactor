# Verificacion de extremo a extremo y release

## 1. Que se pretende demostrar

Separar cinco afirmaciones y sus pruebas:

| Afirmacion | Prueba necesaria |
|---|---|
| Apollo recibe datos correctos | Productor -> unidad/reloj -> hecho -> consumidor, con fixtures y fuente real |
| Apollo representa la maquina | Inventario y relaciones contrastados con ground truth independiente |
| Apollo predice | Forecast registrado antes del outcome y error fuera de muestra contra baselines |
| Apollo mejora su conocimiento | Nueva generacion mejora una tarea retenida sin filtracion ni costo excesivo |
| Una accion de Apollo mejora el sistema | Comparacion controlada, receipt exacto, outcome atribuible y costo propio incluido |

Ninguna fila implica automaticamente la siguiente. Cero hard failures no prueba buena prediccion; buena prediccion no prueba causalidad; Gold historico no prueba que esta generacion sea mejor.

## 2. Matriz de escenarios congelada

| ID | Escenario | Resultado esperado | Tarea propietaria |
|---|---|---|---|
| V01 | Fraccion GPU 0.25 y display 25% | Una conversion tipada, sin factor 100 | T1 |
| V02 | NaN, Inf, rango, byte size y enum futuro | Rechazo acotado antes de mutar estado/reservar exceso | T1 |
| V03 | Snapshot identico, reordenado o contador reiniciado | No doble evidencia; reset solo de fuente autorizada | T2 |
| V04 | Reloj relativo, host, drift o instante futuro | Conversion validada o rechazo; nunca frescura inventada | T2 |
| V05 | Cambio normal de ciclo/contexto | Capabilities conserva revision exacta; historia util sobrevive | T2/T4 |
| V06 | Sensores mudos, permisos denegados, HAL desconocido | Unknown/Unavailable y abstencion pertinente | T2/T10 |
| V07 | Muchas apps coactivas | Asociacion no se convierte en dependencia o causalidad | T3 |
| V08 | PID reciclado, salida o helper nuevo | Nueva instancia; no retargeting historico | T3/T9 |
| V09 | Capacidad de nodos/aristas/hechos agotada | Eviccion/rechazo determinista, memoria acotada | T3 |
| V10 | Reinicio durante staging/checkpoint | Generacion anterior o nueva coherente, sin estado mixto | T3/T7 |
| V11 | Estado importado/corrupto/futuro | Prior/cuarentena local; no reset general ni autoridad importada | T3/T7 |
| V12 | Capa nueva ausente, cae o no publica | Core/fallback existente sigue funcionando | T4/T9 |
| V13 | Actividad normal sin incidentes | Inventario, episodio y cambios explicables | T4/T5 |
| V14 | Query amplia, flood o cliente de otro UID | Limites, truncamiento y autorizacion; no bloquear control | T4/T11 |
| V15 | Prediccion emitida despues del resultado | No evaluable; rechazo por fuga temporal | T5 |
| V16 | Varios teachers con mismo origen | No multiplicar soporte independiente | T5 |
| V17 | Habitos nuevos o dispositivo nuevo | OOD, confianza menor y reaprendizaje por alcance | T5/T7 |
| V18 | Carencia por permiso o fuente no disponible | Diagnostico, no autoexploracion lateral | T6 |
| V19 | DAG ciclico, unidad incompatible, demasiados cruces | Rechazo sin ejecutar | T6 |
| V20 | Dos resultados fuera de orden y cola saturada | Solo candidato/permiso correcto; pending latest-wins | T6/T7 |
| V21 | Sleep/wake, kill switch, sesion/capacidad/consent cambia | Cancelar opcional; revalidar antes de publicar | T6/T7 |
| V22 | Replay mejora pero holdout fracasa | No promocion; intento rechazado queda visible | T7 |
| V23 | Muchos candidatos buscan el mismo holdout | Presupuesto de pruebas y holdout final no reutilizado | T7 |
| V24 | Accion cercana sin correlacion exacta | No cierra un par ni crea Gold | T8 |
| V25 | Control/treatment equivocado, no-op o contaminado | Censura/terminal explicito, sin mejora ficticia | T8 |
| V26 | Receipt repetido tras reiniciar | Exactamente un cierre y una actualizacion durable | T8 |
| V27 | Evidencia negativa o recomendacion sobre sysctl/prewarm | Scope correcto y gates actuales intactos | T9 |
| V28 | TTL normal vs regresion o fallo rollback | Contadores y explicaciones distintos | T9/T10 |
| V29 | Texto hostil, path/symlink o secretos sinteticos | No instrucciones, escape ni filtracion a root/log | T11 |
| V30 | Revocacion despues de entrenamiento | Invalidar derivados y retirar/reconstruir modelo | T11 |
| V31 | Candidato intenta permisos/StableCore/escritura repo | Rechazo y artefacto inactivo | T12 |
| V32 | Overnight, churn de apps/dispositivos, consultas repetidas | RSS/disco/CPU estables; sin acumulacion de pendientes | T13 |

La matriz se amplifica por plataformas simuladas de 8, 16, 32 y 64 GiB; sin GPU; GPU fallando; ML fallback; root/no-root; uno o varios workers disponibles. Hardware real M1/M4 se informa aparte: simulacion no sustituye medicion en ambos.

## 3. Benchmark de comprension

Crear escenarios reproducibles con ground truth externo al modelo, IDs locales y datos sinteticos. Incluye:

- Inventario: conectar/desconectar un periferico o volumen de prueba y comprobar que entidad/relacion/capacidad cambian correctamente.
- Workflow: abrir un proyecto y ejecutar build/indexacion, sin necesitar presion; el sistema distingue fases y sus recursos.
- Medios: reproduccion minimizada, llamada, navegador y app no Chromium; no inferir ausencia de audio por ventana oculta.
- Red: cambio de ruta y transferencia; distinguir conectividad, bytes y progreso util de una app cooperativa.
- Memoria: composicion controlada de aplicaciones en fixture/VM; medir memoria/swap/refaults sin provocar OOM en el host del usuario.
- Automodelo: deshabilitar un productor de prueba o backend y comprobar que Apollo lo reconoce, cambia cobertura y no afirma que actuo.
- Cambios normales: reposo, reanudacion y actividad sin fallos, para demostrar que la comprension no depende de detectar un tiron.

Medir precision/recall de entidades y aristas por tipo, retraso de deteccion, reconstruccion de cambios, error de forecast por horizonte, calibracion de intervalos, tasa de afirmaciones sin soporte y utilidad de consultas. Toda afirmacion publicada debe tener linaje valido; objetivos de precision de dominio se fijan en T0 con datos independientes, no se elige el umbral despues de ver resultados.

Cobertura no es un porcentaje sobre el universo desconocido de bits. Denominador: superficies declaradas y verificables de la plataforma instalada. Publicar cantidad de dominios no soportados/denegados y cobertura directa/proxy por separado.

## 4. Prueba canonicamente completa de autoexpansion

1. Establecer baseline de prediccion de una fase normal de workflow y registrar su error.
2. Introducir una variante del workflow en datos de ensayo, conservando la misma politica y permisos.
3. Detectar una carencia semantica/predictiva y proponer un candidato de catalogo con contrato fijado.
4. Ejecutarlo fuera del ciclo, demostrar que usa datos permitidos y respeta limites.
5. Resolver forecasts emitidos previamente y comparar con el baseline en episodios retenidos.
6. Mantener Shadow/Canary hasta cumplir muestras efectivas, costo, incertidumbre y estratos.
7. Activar nueva generacion de representacion; consultar el cambio y el linaje desde el mismo Core.
8. Introducir deriva o retirar fuente: degradar/retirar la generacion sin interrumpir el controlador.

Aceptacion funcional: el circuito completo puede reproducirse y rechaza un candidato inutil. Aceptacion de utilidad real: necesita datos prospectivos del host. No convertir fixtures preparados para mejorar en evidencia de beneficio de produccion.

## 5. Ablation y beneficios de actuacion

Comparar incrementalmente:

- A: politica actual, comprension nueva deshabilitada.
- B: misma politica, comprension observacional activa sin influencia.
- C: misma politica, representacion aprobada con influencia limitada.

Esto separa costo de observar de beneficio de decidir. Para cada experto evaluado, quitar su contribucion manteniendo resto de configuracion/semillas y comprobar si cambia prediccion o decision; no apagar protecciones para hacer una ablation.

Ensayos de acciones: aleatorizacion por oportunidad/contexto elegible, control real sin el tratamiento, horizonte equivalente y washout para efectos persistentes. Estratificar carga, hardware, estado termico y medios. Declarar antes del ensayo efecto practico, variable primaria, autocorrelacion, precision requerida, regla de parada y correccion por multiples pruebas.

Registrar latencia, experiencia directa cuando exista, CPU, RSS, energia medida, presion, swap/refaults, underruns, costo propio, acciones/no-op/fallos y rollback por causa. Si energia o experiencia directa no estan disponibles, ese criterio queda sin verificar, no se reemplaza por un proxy sin decirlo.

No exigir por calendario ocho pares Markov ni AIS 90. Las oportunidades reales pueden no existir; permanece pendiente. El gate de recepcion exacta y la seguridad si deben ser verificables mediante tests incluso sin esas oportunidades.

## 6. Gates de release

En la raiz del repo, despues de integrar el corte aprobado:

```bash
# Inspeccion y validacion de documentos/cambios.
git diff --check
cargo fmt --all -- --check

# Contratos no Rust afectados.
node --test tests/webflow_extension_contract.js
python3 -m unittest discover -s scripts/analysis/tests

# Gate oficial: build, tests y validacion del candidato.
# Confirmar opciones actuales con --help antes de ejecutarlo.
./scripts/apollo-deploy-gate.sh --help
```

Las suites Rust se ejecutan con el perfil/lock de T13: workspace, binarios y contratos de engine, mas Clippy. La secuencia exacta del gate se reconfirma en el script actual; si ya construye release, no lanzar ademas otro build independiente del mismo codigo.

Antes de instalar: manifest ligado a CURRENT tree, hashes de todos los bins, firma valida, perfil adaptive/sequential correcto y baseline portable Apple Silicon. Nunca etiquetar el resultado de otra rama o `target/release` como candidato actual.

Con aprobacion explicita y mostrando el comando, el gate instala/reinicia usando su deployer guardado. Verificar identidad del binario activo, launchd, socket, agente y metricas posteriores al deploy. No incluir contrasenas en chat/scripts/logs. No cambiar sudoers para esta entrega.

## 7. Observacion y criterios

Ventana minima >=1,000 ciclos despues de warmup, mas soak >=24 h. Medir por fase y por carga; no comparar un baseline idle con un candidato bajo compilacion. Reportar p50/p95/p99, CPU con convencion declarada, RSS/disco, errores, colas y abandono.

Aplicar los limites de [06-efficiency-and-state.md](06-efficiency-and-state.md). Ante regresion sostenida, deshabilitar el componente opcional o volver a su generacion previa; las protecciones de Continuity no se retiran. Crash, corrupcion o actuacion insegura activan la recuperacion correspondiente. AIS fresco o bajo no justifica rollback por si solo.

Reportes separados:

1. Codigo/contratos: comandos y salida real.
2. Instalacion: hash y proceso activo.
3. Recursos/estabilidad: ventana medida y escenarios cubiertos.
4. Comprension/prediccion: precision, error, incertidumbre y limites.
5. Beneficio causal: efecto/intervalo, comparacion, costo y atribucion, o pendiente.

No declarar completados cinco niveles si solo existen los dos primeros.
