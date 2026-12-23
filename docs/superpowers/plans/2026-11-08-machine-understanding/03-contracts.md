# Contratos propuestos

Todos los nombres de este documento son nuevos salvo los marcados como existentes. El contrato se implementara en `crates/apollo-engine/src/engine/machine_understanding/`; no es una descripcion de tipos ya disponibles.

## 1. Identificadores y fronteras

```rust
pub struct EntityId(pub u64);       // Local al host y al esquema.
pub struct FactId(pub u64);
pub struct GapId(pub u64);
pub struct ExpansionId(pub u64);
pub struct SourceId(pub u16);
pub struct DescriptorId(pub u16);
pub struct EvidenceRef(pub u64);    // Referencia verificable, no prueba por si sola.

pub struct UnderstandingIdentity {
    pub world: WorldIdentity,       // Tipo existente, sin alterar su semantica.
    pub topology_revision: u64,
    pub context_revision: u64,
    pub consent_revision: u64,
    pub understanding_generation: u64,
}
```

Los IDs son emitidos por un propietario, con manejo de overflow/reinicio y sin autoridad por conocimiento del numero. El hash de contenido sirve para deduplicar; no autentica al emisor. Mantener dominios separados para SourceId, IDs de sensores existentes e IDs de capacidades.

## 2. Registro de hechos

```rust
pub enum ObservationQuality { Direct, Derived, Proxy, Unavailable }
pub enum KnowledgeClass { Observed, Associated, Predicted, Simulated, CausalValidated }
pub enum FactValue {
    Scalar(f64),
    State(u16),
    Count(u64),
    Relation { target: EntityId, relation: RelationKind },
}
pub struct MachineFact {
    pub id: FactId,
    pub identity: UnderstandingIdentity,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub source: SourceId,
    pub source_generation: u64,
    pub sequence: u64,
    pub observed_host_ns: u64,
    pub expires_host_ns: u64,
    pub value: Option<FactValue>,
    pub quality: ObservationQuality,
    pub confidence: BoundedProbability, // Tipo existente.
    pub evidence: Option<EvidenceRef>,
}
```

`FactDescriptor` registra nombre tecnico estable, version, tipo, unidad, rango valido, sentido, periodo esperado, TTL maximo y clase de privacidad. Falta de dato se representa como ausencia con motivo, nunca como `Scalar(0)`. Una observacion `Unavailable` exige `value: None`; las demas exigen un valor compatible. El constructor lo verifica.

Unidades canonicas: nanosegundos host monotonic para instantes, segundos para horizontes declarados, bytes, bytes/s, W, J y fracciones `[0,1]`. Porcentajes solo en presentacion. La conversion define tambien error y granularidad; `0.25` GPU no se interpreta como `25` sin conversion explicita.

Un descriptor no altera automaticamente el vector de 256 features. Su proyeccion requiere un registro de schema y una generacion compatible.

## 3. API del runtime

```rust
impl MachineUnderstandingRuntime {
    pub fn new(config: UnderstandingConfig, origin: UnderstandingOrigin)
        -> Result<Self, UnderstandingError>;
    pub fn ingest(&mut self, fact: MachineFact, now_ns: u64)
        -> Result<IngestDisposition, UnderstandingError>;
    pub fn advance(&mut self, input: UnderstandingCycleInput<'_>)
        -> UnderstandingCycleOutput;
    pub fn snapshot(&self) -> Arc<MachineUnderstandingSnapshot>;
    pub fn invalidate(&mut self, reason: InvalidationReason);
}
```

`UnderstandingOrigin` contiene instalacion, schema y perfil de capacidades. `UnderstandingCycleInput` contiene referencia al snapshot mundial existente, presupuesto de Continuity y reloj actual. `UnderstandingCycleOutput` contiene proyeccion, status y como maximo una solicitud opcional al scheduler; no contiene `RootAction`, syscall o actuator permit.

`IngestDisposition`: Inserted, Updated, Duplicate, OutOfOrder, Expired, CapacityRejected, PermissionRejected, IdentityRejected y Invalid. Rechazos no consumen secuencia ni modifican baseline. Repetir una muestra no produce nueva evidencia.

## 4. Snapshot y proyeccion

`MachineUnderstandingSnapshot` contiene identidad, watermark, cobertura por dominio, resumen del grafo, episodio actual, estado propio, referencias a predicciones y carencias. El grafo detallado se comparte inmutable; la API publica solo una vista acotada.

`UnderstandingProjection` v1 tiene <=32 valores y una mascara de disponibilidad, ademas de version e identidad. Ocho ejes iniciales y 24 slots reservados e indisponibles; no rellenar huecos con semantica improvisada. Salud de evidencia se publica como status estructurado, no como eje adicional. Cada eje requiere prueba de escala en T4. El orden numerico canonico es:

| Slot | Definicion y disponibilidad |
|---|---|
| 0 | Descriptores con al menos un hecho fresco valido / descriptores aplicables habilitados del inventario; contar cada descriptor una vez y exigir denominador conocido no cero |
| 1 | Descriptores con hecho fresco directo / mismo denominador del slot 0; proxies no cuentan como directos |
| 2 | Mediana del ancho de intervalo predictivo / rango del target, clamp `[0,1]`, sobre <=16 forecasts evaluables; sin intervalos validos queda unavailable |
| 3 | Fraccion de descriptores frescos fuera de su rango historico previo, con >=32 observaciones previas por descriptor; la muestra actual no entra en su baseline |
| 4 | Fraccion de vecinos del workflow con demanda por encima del umbral documentado de su descriptor; solo aristas verificadas y vecinos con demanda medible; sin soporte queda unavailable |
| 5 | Mayor contencion normalizada entre pares de recursos registrados del workflow; <=8 pares declarados, nunca cruces automaticos de todos los recursos |
| 6 | Probabilidad calibrada de transicion adversa del predictor ya registrado para el horizonte; sin modelo calibrado queda unavailable |
| 7 | p95 medido del ciclo Apollo / 75 ms, clamp `[0,1]`; conservar valor bruto en status para no esconder overflow |

Los ocho ejes son contexto observacional, no una utilidad ni una fuente de Gold. Los umbrales de demanda se declaran por descriptor en el contrato congelado de T1; si la plataforma no expone esa demanda no se inventa un umbral o una muestra. Los slots 8..31 quedan reservados.

No sumar cobertura con confianza para fabricar un score de consciencia. El Core puede consumir incertidumbre o contexto como consejo, pero no producir autoridad causal a partir de esos ejes.

## 5. Consultas comprobables

```rust
pub enum UnderstandingQuery {
    Inventory { domain: DomainId },
    ExplainEntity { entity: EntityId, max_hops: u8 },
    ExplainChange { from_revision: u64, to_revision: u64 },
    CurrentWorkflow,
    Predict { scenario: ScenarioId, horizon_s: u16 },
    ExplainSelf,
    KnowledgeGaps,
    ExplainClaim { claim: ClaimId },
}
pub struct UnderstandingAnswer {
    pub identity: UnderstandingIdentity,
    pub claims: Vec<GroundedClaim>, // <=32, validadas al construir y recibir.
    pub missing: Vec<CoverageGap>,  // <=16.
    pub truncated: bool,
}
```

`GroundedClaim` incluye entidad, predicado tipado, KnowledgeClass, referencias de evidencia <=8, vigencia, incertidumbre y limite de aplicacion. La redaccion humana es una vista posterior, no la fuente de verdad. No hay query de shell ni de ejecucion libre.

## 6. Autoexpansion

```rust
pub enum ExpansionKind { DerivedFeature, TemporalView, RelationHypothesis, Predictor }
pub enum ExpansionStage {
    Proposed, Replay, Shadow, Canary, Active, Rejected, Retired, Quarantined
}
pub struct ExpansionCandidate {
    pub id: ExpansionId,
    pub gap: GapId,
    pub kind: ExpansionKind,
    pub manifest: ExpansionManifest,
    pub parent_generation: u64,
    pub input_schema: u16,
    pub evaluation: EvaluationContract,
}
```

`ExpansionManifest` declara sensores existentes, transforms de un catalogo cerrado, costo maximo, privacidad y consumidores. No contiene Rust, FFI, shell, URLs de descarga ni cadenas ejecutables. `EvaluationContract` fija antes del ensayo tarea, baseline, loss, split temporal, minimo efecto practico, incertidumbre, limites de costo y causas de censura.

`ExpansionResult` contiene ID, generacion, schema, identidad de ejecucion, instante real de comienzo/finalizacion, score fuera de muestra, costo y terminal. Comparar ID antes de consumir el permiso. Un resultado viejo no puede cerrar un trabajo nuevo.

## 7. Autoconocimiento

`SelfModelSnapshot` conserva modulos instalados/compilados/activos, cobertura verificada, costo medido, permisos, predicciones evaluadas, cambios propios y fallos. Cada campo tiene disponibilidad. Su fuente es telemetria/receipts; una explicacion del modelo sobre si mismo no es evidencia de su ejecucion.

`CoverageGap` separa Unsupported, PermissionDenied, Disabled, ProducerSilent, Stale, SemanticUnknown y LowPredictiveSupport. Solo los ultimos dos pueden generar investigacion automatica sobre datos ya autorizados. Los demas producen diagnostico o solicitud; nunca bypass.

## 8. Serializacion y migracion

- Schemas independientes: facts 1, graph 1, expansion 1 y checkpoint 1; no reutilizar el numero de `WorldStateSnapshot`.
- Campos nuevos de metricas con defaults y muestras antiguas de compatibilidad; enums de IPC versionados con rechazo explicito de versiones incompatibles.
- Limites de bytes y colecciones comprobados antes de reservar memoria; `Vec` en los ejemplos no implica deserializacion ilimitada.
- Rechazar NaN/Inf, overflow, TTL negativo, expirar antes de observar, referencias desconocidas y consentimientos revocados.
- Estado importado es prior descriptivo sin tokens vivos, permisos, ejecuciones pendientes ni autoridad local.
- Conservar formatos portables existentes; cualquier ampliacion requiere migracion aditiva y fixture de ida/vuelta.
