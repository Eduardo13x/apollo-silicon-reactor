# Auditar decisiones de Apollo

Desde la raiz del repo, sin compilar, instalar ni reiniciar:

```sh
APOLLO_CTL=/usr/local/bin/apollo-optimizerctl python3 scripts/analysis/decision_audit.py --sample 40 > /tmp/apollo-audit-start.json
APOLLO_CTL=/usr/local/bin/apollo-optimizerctl python3 scripts/analysis/decision_audit.py --baseline /tmp/apollo-audit-start.json > /tmp/apollo-audit-end.json
```

El reporte funciona sin privilegios cuando el usuario puede leer el estado.
Si no, autenticar con `sudo -v` en esa misma terminal y repetir el comando
(solo la lectura de archivos usa sudo), o usar `--state` con un checkpoint
de lectura autorizada. No cambiar los permisos permanentes del daemon.
El script sigue entregando
la parte disponible y devuelve 3 si faltan fuentes. Un delta incompatible
devuelve 2 cuando ambas fuentes principales estan disponibles.
`--metrics` acepta una captura JSON para reproducir la auditoria offline.
No publicar el checkpoint ni el journal: pueden contener datos del equipo.

## Lectura

- `runtime`: estado y contadores del daemon, con procedencia y edad. Las
  reversiones por TTL, por perdida de justificacion y desconocidas se
  separan. Los fallos por familia, causa y reintentabilidad son margenes,
  no una tabla cruzada. El ultimo fallo no describe todos los anteriores.
- `runtime.window`: resta dos snapshots de la misma epoca, schema y orden
  de ciclos. No convierte las cifras de una captura previa en evidencia de
  esa ventana si no existe el snapshot de inicio.
- `ledger`: agrega todo lo retenido una vez por DecisionId y selecciona hasta
  40 por defecto, intercalando resultados positivos, negativos, neutros,
  fallidos, rechazados/bloqueados y no medidos cuando existen. Es una muestra
  estratificada diagnostica, no una estimacion de la tasa de exito.
- Cada traza incluye predicciones, asesores, admision, recibo, medicion,
  atribucion almacenada y ACK si quedaron persistidos. Un ACK terminal puede
  ser rechazo definitivo y no prueba una mutacion. La mayoria de las
  decisiones no tienen una observacion en cada uno de 5, 30 y 60 segundos;
  no se rellenan. El pre-state es de la ventana, no un snapshot de propuesta.
- Las magnitudes de utilidad por familia son descriptivas de la retencion,
  no gravedad percibida ni recompensas historicas del RLCD. Para WindowServer
  se muestran pares solo si el horizonte declarado coincide y la ventana
  cerro exactamente en ese ciclo. La utilidad observada es cruda, no la
  utilidad neta que usa la calibracion; el par no es causal ni demuestra
  latencia de usuario.

## Experimentos de produccion y ablaciones

Antes de correrlos, fijar build, chip, carga, temperatura inicial, semilla,
metrica primaria, diferencia practica, tamano de muestra y criterios de
censura. No elegirlos mirando el resultado. Capturar errores y muestras
perdidas por brazo y reportar intervalos, no solo promedios favorables.

1. **A/B del sistema completo**: pares aleatorizados Apollo activo vs.
   daemon apagado, con cargas reproducibles (navegacion, video y build).
   Separar brazos con washout; comprobar que no quedan leases, ajustes
   persistentes distintos o procesos congelados antes del control. Medir
   energia del equipo por carga completada, incluidos daemon y agentes
   cuando corresponda. Medir latencia de interaccion y frames tardios
   con la misma sonda externa en ambos brazos. No usar el p95 del daemon
   como proxy de fluidez.
2. **Prediccion y aprendizaje**: congelar predicciones antes del outcome;
   evaluar por objetivo y horizonte sobre cargas separadas del entrenamiento.
   Comparar con una referencia simple y una copia de estado congelada;
   comprobar retencion tras reinicio y evaluar efectos observados por
   separado de intervenciones identificadas. No recargar aprendizaje entre
   brazos salvo desde la copia base prevista en el protocolo.
3. **Ablacion primero offline**: mismo conjunto de inputs y protecciones,
   comparando Unified, heuristica simple y variantes sin contribuciones de
   JEPA o NARS, una cada vez. Verificar que la eliminacion se refleja en la
   entrada efectiva del arbitro. AIS se evalua como medidor salvo donde se
   demuestre que su salida cambia una puerta o decision; esconderlo del
   dashboard no es una ablacion. El replay revela diferencias de decision,
   no outcomes contrafactuales para acciones que no se ejecutaron.
4. **Adversarial**: incluir swap/refault, medios activos, sensores obsoletos
   e identidades recicladas. Mantener Continuity, seguridad y rollback en
   ambos brazos de toda ablacion que actue. Censurar si hay contaminacion;
   abortar ante un evento inseguro y conservar el recibo.

Este reporte no ejecuta ninguno de esos estudios ni altera protecciones.
Los cinco criterios permanecen `not-evaluated` hasta una medicion aparte.
