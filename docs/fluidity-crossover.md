# Prueba de fluidez de Apollo en macOS

Compara el daemon normal con su pausa existente: se conserva el centinela de recursos, no equivale a desinstalar Apollo ni a mantener activas todas las rutas normales. No uses esta prueba si dependes de una intervención en curso. El operador cambia el modo; la herramienta no usa sudo, no suspende la Mac y no cambia políticas. Requiere el daemon de esta versión.

Desde la raíz del repo:
```sh
mkdir -p target/experiments
swiftc -O scripts/analysis/FluidityProbe.swift -o target/experiments/fluidity-probe
python3 scripts/analysis/fluidity_crossover.py --probe target/experiments/fluidity-probe --scenario wake > target/experiments/wake.json
```

Para los otros escenarios usa `call` y `build-browser`, en archivos diferentes. En otra terminal usa `sudo apollo-optimizerctl pause` para el brazo centinela o `sudo apollo-optimizerctl resume` para el normal en una instalación root. Espera a que el daemon reconozca el modo antes de confirmar en la primera terminal. Al terminar o interrumpir, restablece manualmente el modo inicial.

Por defecto se sortean de antemano cuatro pares: dos AB y dos BA, en orden aleatorio. La semilla y el orden se imprimen antes de la primera ventana y quedan en el JSON; usa `--seed` sólo para reproducir una asignación anterior. No elijas la semilla según el resultado. Repite la misma duración de reposo, llamada o build (misma caché), pestañas, pantalla y energía. La herramienta añade 15 s de estabilización; si el escenario tarda más, espera antes de confirmar. En wake, duerme y despierta manualmente una sola vez **después** de que aparezca la ventana. Mantén la sonda visible en ambos brazos. Las pruebas censuran cambios de brazo, reinicios, muestras ausentes o wakes imprevistos.

La sonda mide huecos de dibujo de su propia ventana AppKit solicitada a 60 Hz. No mide presentación física ni tiempo desde el botón. En wake separa notificación de NSWorkspace hasta el primer dibujo de esa app frente a callback nativo hasta el tick del daemon. Si no hubo callback nativo, el valor del daemon es null. No usa captura de pantalla, audio ni permisos de accesibilidad. Underruns desconocidos quedan null. El coste de la sonda existe en ambos brazos.

El informe retiene pares completos y mediana de diferencias, no puntúa AIS ni cambia la política. Un resultado consistente sólo recomienda repetir. Un informe sin diferencia o con señales en conflicto no justifica activar más trabajo. No extrapolar consumo, fluidez de otra app ni reducción de tirones sin medición independiente.
