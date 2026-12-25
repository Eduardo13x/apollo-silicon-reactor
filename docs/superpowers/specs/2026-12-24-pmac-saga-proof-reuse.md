# PMAC — reutilización de prueba del ledger Saga

Contrato congelado del primer tramo. No cierra el objetivo PMAC ni la etapa adaptativa.

## Hecho medido

En release local, el mismo binario sin Saga dejó Learn por debajo de 0.13 ms.
Con Saga, Learn subió de ~16 ms a ~36 ms mientras el APCB local creció de 109146 a 480584 bytes.
Producción, ciclo 5727, seguía en c-p95 243 ms y Learn 201 ms. Ese costo de producción no queda explicado solo por el brazo local.

## Qué cambia

`persist_saga_ledger` sigue siendo el único escritor del APCB. Los tres consumidores (`learning_tick`, pausa cognitiva y apagado) pasan por esa función.

Cada persistencia:

1. Clona, normaliza y codifica el ledger. Esa normalización no se omite.
2. Si el cuerpo canónico coincide con una prueba que ya pasó el decode completo, y el archivo durable autentica exactamente esos bytes, reutiliza la prueba y no reescribe.
3. Si el cuerpo cambió, la clave cambió, no hay prueba, o el archivo falta o no autentica, ejecuta la verificación completa y reescribe.

La reutilización no autoriza acciones, no publica Gold y no acepta Silver como evidencia durable.

## Equivalencia

`Verify(H_t)` es el decode tipado más la re-codificación canónica del cuerpo.

`UpdateVerified(K, ΔH)` reutiliza `K` solo cuando el cuerpo recién codificado es idéntico al cuerpo de `K` y el archivo durable sigue autenticando ese cuerpo.

En ese caso el artefacto conservado es el mismo compromiso que la verificación completa ya aceptó. Cualquier delta vuelve al camino completo.

## Fuera de este tramo

No se abre Pair Gold, no se baja Gate 3, no se desactiva Guardian, no se despliega y no se toca producción.
Las metas de c-p95 150/60/20 ms no se declaran alcanzadas.
La instrumentación de este tramo cubre normalización, codificación, verificación, autenticación de disco, HMAC y escritura. No cubre todavía cada motor cognitivo.
