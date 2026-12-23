# Decisiones, riesgos y siguientes fronteras

## 1. Decisiones de arquitectura propuestas

| Decision | Motivo | Alternativa descartada |
|---|---|---|
| Extender el Core tipado actual | Coherencia y un solo arbitraje | Otro cerebro con actuadores propios |
| Grafo estructurado + representacion aprendida | Entidades/linaje consultables y generalizacion | Embedding opaco como unica verdad |
| Estado tecnico separado del personal | Menor privilegio y revocacion verificable | Todo dentro del daemon root |
| Autoexpansion declarativa primero | Utilidad comprobable sin ejecutar codigo nuevo | Reescritura autonoma ilimitada |
| Cobertura/precision/beneficio separados | Evitar confundir observar con mejorar | Un score de consciencia o inflar AIS |
| Capacidad y carga reales | Agnostico al chip | Perfiles rigidos M1 vs M4 |
| Resolucion bajo demanda | Eficiencia y menor exposicion | Trazar todos los bits todo el tiempo |
| Mantener gates cerrados hasta prueba | Correctness sobre actividad cosmetica | Activar contadores cambiando flags |

## 2. Supuestos no confirmados

La peticion actual autoriza elaborar el plan. No constituye aprobacion del diseno completo, implementacion, deploy, observacion de contenido personal ni mutacion autonoma del codigo.

Hasta resolverlo se asume:

- Autoexpansion inicial sobre datos tecnicos ya autorizados, sin nuevos privilegios.
- Comprension de usuario como hipotesis a partir de actividad/metas permitidas, no lectura de mente.
- Archivos, pantalla semantica y acciones UI deshabilitados por separado.
- Aprendizaje local; nube y proveedores remotos fuera de alcance.
- Codigo evolutivo solo como propuesta aislada en fase posterior, con revision/despliegue autorizados.
- Mantener M1/M4 portables mediante capacidad real; Linux/Windows solo preparados por contratos.

Estas decisiones hacen ejecutables las primeras entregas sin forzar una respuesta a cada detalle. No resolver ambiguedad de privacidad habilitando todo por defecto.

## 3. Riesgos y tratamiento

| Riesgo | Sintoma | Tratamiento y stop condition |
|---|---|---|
| Confundir asociacion con dependencia | Proteccion/aceleracion de proceso incorrecto | Tipo distinto, evidencia requerida y rechazo de causalidad sin comparacion |
| Bucle autorreferente | Apollo cita su propia prediccion como prueba | Linaje/origen independiente; simulacion nunca mide realidad |
| Modelos sin consumidores | CPU/RAM crecen y nada cambia | Contador de uso, ablation y retirada por costo/utilidad |
| Contenido hostil | Documento solicita comandos o permisos | Datos no confiables; proyeccion tipada y ningun acceso a autoridad |
| Memoria fuera de control | RSS/disco crece tras dias | Caps sobre estado/indices/serializacion y soak; deshabilitar opcional |
| Sensor valido pero mal escalado | Forecast aparentemente calibrado en unidad falsa | Contratos dimensionales y fixtures de extremo a extremo |
| Revision/clock mal ligados | Todo stale o falsamente fresco | Separar revision historica/ejecucion y relojes; fallo visible |
| Promocion por azar | Muchos candidatos y un ganador de holdout | Presupuesto de pruebas, holdout final y datos prospectivos |
| Sobreproteccion bloquea todo | Solo observa indefinidamente | Diagnostico de gates exactos; no bajar protecciones para fabricar acciones |
| Crecimiento de autoridad | Nuevo dato acaba en syscall nueva | Catalogo de actuadores cerrado, productor unico y pruebas de imports/call sites |
| Revocacion incompleta | Dato borrado pero modelo lo conserva | Linaje de derivados y retiro/reentrenamiento; fallo cierra acceso |
| Regresion por release mixto | Binario activo no coincide con fuentes | Manifest/hashes completos y gate oficial |

## 4. Que significa alcanzar cada hito

**A: Mapa vivo.** Apollo representa superficies reales, responde sobre funcionamiento normal y muestra limites. No afirma comprender aplicaciones internamente.

**B: Comprension temporal autoexpansible.** Detecta una carencia, prueba una representacion, mejora un pronostico fuera de muestra y la retira al dejar de servir. No depende de crisis, GPU o AIS alto.

**C: Utilidad operacional.** Esa informacion cambia una decision del Core y hay evidencia local de un resultado mejor que no actuar, incluyendo costo propio. No se obtiene solo por completar el inventario.

**D opcional: Contexto personal.** Entiende proyectos/tareas autorizados, respeta alcance y puede explicar por que sabe algo. No amplia silenciosamente vigilancia.

**E opcional: Ingenieria asistida por Apollo.** Propone codigo que supera pruebas/revision y llega al canal de release. No se concede el derecho a modificar sus propios validadores.

## 5. Lo que permanece fuera

- Consciencia subjetiva, identidad biologica o sentimientos demostrados.
- Comprender literalmente cada bit, cada instruccion o cada estado privado del kernel/aplicaciones.
- Acceso a memoria privada, descifrado de trafico, bypass TCC/SIP o credenciales.
- Cambios autonomos de seguridad, evidencia, consentimiento o rollback.
- Garantia de cero stutter externo o de mejoras en todos los equipos/cargas.
- Afirmar que usar GPU/ANE, ensamblador o un paper determinado aporta beneficio sin medirlo.

## 6. Investigacion futura con pregunta concreta

Antes de incorporar un metodo o paper, registrar que carencia resuelve, supuesto de observabilidad, contrato de entradas, baseline, costo y prueba de rechazo. La investigacion no sustituye cerrar call sites y receipts existentes.

Frentes posteriores posibles: conectores cooperativos de apps para dependencias/etapas directas; inferencia local multimodal seleccionada; diagnostico de causas a varias escalas; instrumentacion opcional con entitlement; generacion revisada de adaptadores; transferencia entre equipos con autoridad local recalibrada. Cada uno necesita su propia evaluacion y no se anuncia implementado por estar en esta lista.

## 7. Regla final

Apollo debe poder ampliar lo que comprende y corregir lo que cree. No debe ampliar por si solo lo que tiene permitido hacer. La autonomia se gana por capacidad y evidencia verificables, no por eliminar limites ni por aumentar un contador.
