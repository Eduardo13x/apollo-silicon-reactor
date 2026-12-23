# Foreground: causa de la ausencia de contexto

En esta Mac la consulta de lsappinfo devuelve un resumen: encabezado con
nombre entre comillas, bundleID y PID seguido por flags. El parser esperaba
solo LSDisplayName, CFBundleIdentifier y un PID sin anotaciones. Al no poder
leer ese resumen devolvia Idle. Asi, una app visible quedaba como ausencia
de foreground y la evaluacion del proxy UX se retenia por no-foreground.

El lector ahora admite ambos formatos y distingue tres estados:
app, idle y unavailable. Un parseo desconocido no demuestra inactividad.
Los checks de identidad antes de actuar siguen siendo obligatorios.

La consulta tenia ademas un timeout que solo abandonaba un hilo: el proceso
externo podia sobrevivirlo. Ahora hay un limite de 16 KiB de stdout,
lectura no bloqueante y kill/wait del hijo al agotar el timeout de 200 ms.
No se agrega un sensor ni una solicitud de permisos.

Prueba de lectura en la sesion actual, sin tocar al daemon:

```sh
source "$HOME/.cargo/env"
source scripts/hardware-build-profile.sh
cargo run -p apollo-engine --example foreground_probe
```

El probe muestra solo el estado de la app, no titulos o contenido. Una
lectura de usuario no demuestra por si sola que el dominio launchd root
vea la misma sesion. Despues de instalar, verificar foreground_detection_state,
foreground_app y perceptual_latency_withhold en metricas nuevas.

El proxy scheduler/WindowServer/foreground sigue siendo un score, no una
medicion de input-to-display. user_interaction_p95_ms permanece ausente si
no existe una sonda directa. Un INP estimado del navegador no se usa para
rellenar ese campo. Reparar foreground recupera un contexto necesario para
decisiones y evaluaciones; no prueba beneficio causal del optimizador.
