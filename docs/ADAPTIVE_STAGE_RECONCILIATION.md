# Reconciliación de la etapa adaptativa

Este documento incorpora la agenda de aprendizaje autónomo, contrafactuales,
metacognición, transferencia y automejora controlada. No declara la etapa
cerrada. Las generaciones Apollo V–VII, el nivel RSI 4 y la etiqueta AGI
quedan como objetivo de investigación, no como capacidad demostrada.

La capa ya implementada está en `adaptive_intelligence` y en
`docs/ADAPTIVE_INTELLIGENCE_CONTRACT.md`. No se añadieron ocho motores
nuevos. La Saga, Guardian y los criterios exógenos siguen fuera del alcance
de autoedición.

## Correspondencia con lo ya construido

| Pedido | Estado en el árbol | Límite |
| --- | --- | --- |
| Metacognición intrínseca | `MetacognitiveDiagnosis` nombra motor deficiente, causa y estrategia | En vivo, 17:01 MST, `adaptive_deficient_engine` estaba vacío y la estrategia era `hold` |
| SEAL / verificación exógena | `ExogenousCriteria::sealed` no tiene setter; el auto-score no acepta | Los criterios son constantes de compilación, no un evaluador externo desplegado aparte |
| Modelo del mundo y contrafactuales | El tick cognitivo prefiere la imaginación del world model, luego el par causal, luego RL frente a efectividad | Eso mide error de predicción. No demuestra anticipación útil antes de cada efecto |
| Contabilidad epistémica | `KnowledgeUnit` guarda creencia, evidencia, confianza, incertidumbre, contradicciones y linaje de ciclo | El linaje de la unidad no es una Saga causal verificada |
| Sistema inmunológico cognitivo | Cuarentena, revocación y restauración solo tras deriva; lo revocado no vuelve | `adaptive_quarantined` era 0 en la lectura de las 17:01 MST |
| Presupuesto cognitivo | Profundidad según utilidad, costo y riesgo; un régimen desconocido y crítico puede pedir análisis profundo | La profundidad en vivo era `standard` |
| Currículo | Nombra el régimen con menos evidencia | `adaptive_curriculum_collecting` era falso |
| Memoria autoorganizable | Tres layouts autorizados, aplicados solo tras auditoría exógena | El layout en vivo era `regime-partitioned` |
| Neuroplasticidad acotada | Pesos de seis especialistas entre piso y techo, reversibles | No reescribe código, safety, Guardian ni verificadores |
| Transferencia | Confianza transferida solo con evidencia de origen, deriva baja y destino no invalidado | RLCD seguía en 0 registros y 0 coincidencias |
| Recalibración por deriva | La deriva pone en cuarentena unidades vencidas | Los PDF de Recalibrate, MUSE y ALMA no se reprodujeron |

## Lo que esta agenda añade y sigue abierto

- VRSI: aceptar una modificación solo con invariantes, mejora medida, riesgo,
  costo y evaluación independiente. La auditoría exógena actual cubre una
  parte de esa regla. No hay un ciclo RSI de nivel 4 medido en producción.
- Darwin Gödel Machine, Self-Rewarding Models, ADAS, The AI Scientist,
  DreamerV3, Gödel Machines y PowerPlay quedan como lectura posterior. No
  están integrados como motores.
- Apollo V, VI y VII, y cualquier transferencia entre dominios, no tienen
  evidencia de producción.
- AGI no es el objetivo de cierre. El dominio sigue siendo el sistema
  operativo.

## Evidencia de esta reconciliación

Pruebas locales, 24 de diciembre de 2026:

```text
cargo test -p apollo-engine --lib adaptive_intelligence -- --test-threads=1
test result: ok. 21 passed; 0 failed
```

```text
cargo test --bin apollo-optimizerd adaptive_observation -- --test-threads=1
test result: ok. 2 passed; 0 failed
```

Lectura del daemon instalado a las 17:01 MST, ciclo 837:

```text
adaptive_knowledge_units 8
adaptive_strategy hold
adaptive_depth standard
adaptive_layout regime-partitioned
adaptive_exogenous_rejects 2
adaptive_quarantined 0
adaptive_curriculum_collecting False
cognitive_admitted_total 98
cognitive_rlcd_records 0
cognitive_rlcd_matched_total 0
```

En el mismo arranque, a las 17:02 MST, el publicador durable seguía
rechazando resultados y el ledger Saga seguía sin persistir:

```text
2026-12-25T00:02:28.331426Z WARN durable outcome rejected; retaining learning outbox error="unverified Gold lineage" decision_id=11580084
2026-12-25T00:02:01.538894Z ERROR saga decision ledger APCB persist failed error="typed binary noncanonical representation"
```

Sin aprendizaje durable y sin conservación del ledger, esta etapa no puede
cerrarse.

## No afirmado

Este documento no afirma mejora de AIS, reproducción de los papers,
automejora recursiva sostenida, ni que el binario instalado coincida con
el último release local.
