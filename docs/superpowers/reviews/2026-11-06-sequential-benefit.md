# Verificador incremental de utilidad pareada

## Que esta conectado

MicroCanary entrega pares con recibos, orden aleatorizado y dos oportunidades
distintas. Al completar uno, el productor valida el catalogo, ambos tiempos
de emision y las ventanas, y alimenta SequentialBenefitVerifier. Su metodo
publish exporta benefit_verification en RuntimeMetrics; el dashboard lo
muestra en la banda de aprendizaje.

La ficha contiene accion canonica, estrato local numerico, version de
politica y horizonte. No usa coincidencias por PID ni compara historiales
completos. Los 64 grupos y los 256 IDs de replay estan acotados. Un ID mas
viejo que el watermark se rechaza: olvidarlo nunca permite contarlo otra vez.
Los slots estadisticos no se reciclan. El verificador no se serializa; un
MicroCanary reconstruido por serde pierde esas conclusiones y queda marcado
restored-run-unverified en vez de recuperar autoridad sin su historial.

Tambien se corrigio la marca issued_cycle: antes todos los brazos tomaban el
inicio del experimento; ahora el segundo toma el ciclo en que el productor
entrega su asignacion. Las rutas antiguas sin esa metadata siguen visibles
para diagnostico pero no pueden alimentar esta comprobacion.

## Que significa la lectura

- insufficient: faltan pares para una evaluacion.
- inconclusive: el intervalo aun no separa una mejora o perjuicio practico.
- benefit-supported / harm-supported: senal estadistica en utilidad pareada,
  para ese grupo y bajo los supuestos del protocolo. No es una prueba de
  latencia de usuario, ahorro neto ni beneficio de todas las acciones.
- protocol-invalid: hubo perdida/censura de un experimento, controles no
  respetados, metadata incompatible, cambio de declaracion o capacidad
  agotada. No se eliminan solo los resultados desfavorables para salvarlo.

El margen practico se fijo en 0.02 unidades de utilidad, no 2% de FPS o ms.
La banda usa una cota conservadora de Hoeffding con alpha total 0.05 dividido
entre 64 grupos y entre inspecciones n por 1/(n(n+1)). La suma temporal es 1.
No se invoca un test ordinario repetidamente hasta encontrar un p favorable.

La interpretacion requiere randomizacion efectiva, contexto preasignado,
comparabilidad y control de carryover. No solapamiento por si solo NO prueba
que el prewarm o QoS del primer brazo haya dejado de afectar al segundo.
No se presenta un certificado causal ni se promueve AIS desde esta senal:
user_benefit_verified permanece false. El experimento A/B de experiencia y
energia, con su metrica externa, sigue siendo una puerta separada.

## Limites y eficiencia

Registro O(log K + log D) amortizado y memoria O(K+D), K <= 64, D <= 256.
La publicacion recorre O(K) grupos, nunca el historial de n pares.
Es una propiedad de este evaluador, no de todas las rutas de Apollo.
No se modificaron tasas de muestreo, gates, permisos o familias autorizadas:
solo Markov y QoS pueden llegar por el productor actual; Boost no se habilita.
Tampoco hay suspension/promocion automatica de acciones desde este modulo.

## Evidencia local

Pruebas sinteticas del contrato: 7 aprobadas, incluida la referencia numerica
del intervalo, positivos/negativos/neutros, replay antiguo, politica/contexto,
solapamientos, unidades y censura. Integracion: el productor publica un par
con inicios diferentes y un estimado inicial sin atribuir beneficio UX.
Motor: 3,601 aprobadas, 2 ignoradas; cliente: 125; daemon: 517, cero fallos.
Estas cifras son cobertura de software, no resultados de eficacia productiva.

Despues de un despliegue guardado, leer:

```sh
apollo-optimizerctl metrics | jq '.benefit_verification'
```

Una instalacion sin pares elegibles debe mostrar pending, no una victoria.
Referencias: [experimentos switchback](https://arxiv.org/abs/2009.00148),
[inferencia secuencial](https://arxiv.org/abs/1810.08240). La banda implementada
es la construccion conservadora descrita arriba, no una implementacion de
todos los metodos de esos articulos.
