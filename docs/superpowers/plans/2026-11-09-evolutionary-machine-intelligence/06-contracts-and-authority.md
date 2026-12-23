# Contratos de producto y autoridad

Contratos nuevos propuestos, version 1. Tipos sistemicos previos conservan su semantica. Nombres en Rust expresan el contrato canonico; Swift recibe DTO equivalentes via fixtures/JSON schema versionado, no una reimplementacion de politica.

## 1. Canal de sesion

Mantener socket root existente y reglas privileged actuales. Anadir una ruta `SessionCognitive(SessionRequest)` con allowlist estrecha, autenticacion propia y dispatch antes de la regla root general, como una excepcion especifica, no como relajacion global.

UI habla con broker de usuario en socket local 0600 bajo directorio 0700 de su sesion. Broker habla con gateway del daemon usando identidad del peer obtenida por el SO. El UID console por si solo y un path declarado no prueban identidad del ejecutable.

En macOS, el diseno requiere verificar credenciales/audit token del peer y requisito de firma ligado al proceso, o un canal equivalente que provea esas garantias. No confiar en PID/path consultados en una secuencia vulnerable a sustitucion. Modo Developer ID: designated requirement/Team ID autorizado. Modo desarrollo/ad-hoc: hash de build y propiedad autorizados por instalacion root; no aceptar cualquier firma con el mismo bundle identifier.

Si la plataforma no permite autenticar el nuevo canal con las garantias requeridas, conservar solo consultas publicables y marcar session-mutation-unavailable. No usar root UI o sudoers global como fallback.

## 2. Envelopes

```rust
pub struct RequestId(pub u64);
pub struct SessionId(pub u64);
pub struct GoalId(pub u64);
pub struct PlanId(pub u64);
pub struct GrantId(pub u64);

pub struct CommandEnvelope {
    pub schema_version: u16,
    pub request_id: RequestId,
    pub session: SessionId,
    pub expected_context_revision: Option<u64>,
    pub command: CompanionCommand,
}
pub enum CompanionCommand {
    Query(UnderstandingQuery),
    Search(SearchQuery),
    PreviewGoal(GoalDraft),
    ConfirmPlan(PlanConfirmation),
    CancelRequest(RequestId),
    CancelGoal(GoalId),
    CorrectClaim(ClaimCorrection),
    CorrectPreference(PreferenceCorrection),
    SuppressSuggestion(SuggestionScope),
    RevokeGrant(GrantId),
    ForgetSource(SourceHandle),
    PreviewRoutine(RoutineId),
    RehearseRoutine(RoutineId),
    ConfirmRoutine(PlanConfirmation),
    StopRoutine(RoutineRunId),
    UndoRoutine(RoutineRunId),
    SubmitRoutineFeedback(RoutineFeedback),
    ExplainCapability(CapabilityHandle),
}
```

IDs emitidos por el propietario, con dedup y terminal por request. No constituyen autorizacion por conocerlos. Mensaje <=64 KiB, pagina de resultados <=32 KiB, <=20 hits o <=32 claims por pagina; bytes/colecciones limitados antes de reservar memoria. Timeouts y cancelaciones no borran receipts ni cancelan un rollback necesario.

Estas variantes son **propuestas para una version futura** del enum; el cliente actual no debe enviarlas hasta negociar schema/capability de E16-E18. Compatibilidad: las variantes ausentes devuelven UnsupportedVersion/UnsupportedCapability de manera tipada y conservan el flujo existente. `CorrectPreference`/supresion son correcciones de memoria local, no permisos nuevos; `ConfirmRoutine` se liga al digest inmutable de un plan previamente mostrado.

## 3. Respuesta y verdad

`AnswerBundle { schema_version, request_id, identity, claims, evidence_refs, missing, partial, observed_at, expires_at }`. No contiene autoridad de actuacion. Claims y evidencia heredan el contrato de comprension previo.

Los labels humanos y el texto generado no se parsean de vuelta como evidencia. Una fuente vencida no se presenta con timestamp de la consulta. Responder pendiente o desconocido es valido.

## 4. Metas

```rust
pub struct GoalContract {
    pub id: GoalId,
    pub owner: SessionId,
    pub class: GoalClassV2,
    pub deadline_host_ns: u64,
    pub constraints: Vec<GoalConstraint>,
    pub budget: GoalBudget,
    pub permitted_actions: Vec<ActionClassRef>,
    pub success: SuccessCriterion,
}
pub struct PlanConfirmation {
    pub plan_id: PlanId,
    pub preview_digest: [u8; 32],
    pub one_use_nonce: [u8; 32],
}
```

`GoalClassV2` inicia con ConsultEnvironment, ExplainChange, PreserveInteractiveWork, PrepareKnownWorkflow, InvestigateGap y LearnApprovedSource. No almacena una orden shell. `GoalConstraint` incluye NeverCloseApps, PreserveMedia, NoGlobalDisruption, limite de recursos y consentimiento requerido.

`GoalBudget` contiene duracion, CPU/RSS/energia si medible y limites de actuacion dentro de politicas superiores. `SuccessCriterion` declara variable primaria medible, contexto, baseline y tratamiento de datos ausentes. Metas humanas libres y nombres sensibles quedan en usuario; a root solo llega `SystemGoal` con clase/limites tipados.

## 5. Planes y grants

`TypedPlan` tiene <=8 pasos. Cada `PlanStep` declara propietario SystemCore/UserBroker, accion de catalogo, target de clase, precondiciones, permiso, TTL, deadline, compensacion y outcome requerido. Se revalida identidad actual antes de cada efecto.

Preview expira a los 30 segundos y queda ligado a digest de pasos, contexto y presupuesto. Un cambio material obliga nuevo preview. Confirmacion no se reutiliza para otro plan ni grant. Un paso sin rollback posible se muestra como tal y exige consentimiento de su clase; la etiqueta reversible no se concede por nombre.

Nonce de 32 bytes desde CSPRNG del sistema, nunca contador/prediccion del modelo; digest SHA-256 sobre representacion canonica versionada de pasos/owner/contexto/presupuesto. Consumir nonce y registrar admision de manera atomica, con dedup acotado y persistencia de terminales necesaria para no repetir efectos tras restart. No registrar el nonce raw ni tratar un hash como autenticacion de un peer.

`ScopedGrant` extiende los grants actuales: owner/session, recurso, finalidad, verbos, limites de uso/tiempo, revision y origen de aprobacion. Observar no autoriza actuar; autorizar UI no autoriza root; una automatizacion no crea un grant. Acciones administrativas ajenas al catalogo conservan el flujo OS/instalador separado.

Para conducta personal, `ScopedGrant` distingue verbos `CollectBehavior`, `LearnBehavior`, `RecommendRoutine`, `SimulateRoutine` y `ExecuteRoutine`, cada uno Off inicialmente y concedido por recurso, workflow, UID, finalidad, expiracion y presupuesto. Tener permisos de lectura macOS/TCC no crea uno de Apollo; una observacion repetida o aprobacion de simulacion no produce `ExecuteRoutine`. Ejecutar requiere preview 30 s + nonce one-use, o grant `ExecuteRoutine` previamente aprobado para **esa** rutina/version, pasos, recursos y duracion. Efectos irreversibles o exportaciones externas requieren confirmacion nueva de su clase aunque haya un grant generico; los efectos fuera del catalogo inicial se rechazan.

Las metas se planifican con el Core actual y los pasos sistemicos se materializan por sus puentes existentes. Para catalogo de usuario inicial: abrir una app elegida, abrir un recurso autorizado y presentar diagnostico. Nada de cierre forzado, borrado de archivos o configuracion global mediante texto.

## 6. Receipts y trazabilidad

`PlanStepReceipt` enlaza PlanId/StepId/RequestId/GoalId, identidad efectiva, DecisionId cuando exista, autoridad/consentimiento, efecto antes/despues, no-op/fallo y compensacion. Para un paso de usuario, una respuesta API exitosa puede ser receipt de solicitud; efecto real requiere observacion disponible y distinta.

Un `RoutineStepReceipt` agrega `RoutineRunId`, version, `StepId`, revision de permiso, idempotency key, `requested/accepted/observed/no-op/failed/compensated` y timestamp original. No aceptar una simulacion, un callback tardio o una repeticion post-restart como accion observada. `UndoRoutine` devuelve recibos de compensacion reales, por paso, y un estado `Partial` si algo no es reversible. Nunca limpiar una accion externa irreversible del historial por haber intentado Undo.

Experimentos: `PairId + arm -> ProbeCorrelation -> DecisionId -> receipt -> measured endpoint -> closure`. El control tiene evidencia de withhold/no tratamiento, no una etiqueta inventada despues. No-op, contaminacion y resultados negativos no obtienen credito positivo.

## 7. Evolucion y metacompetencia

`InvestigationQuestion` referencia GapId, dominio, hipotesis y consumidor. `InvestigationPolicy` solo elige metodos del catalogo. `CompetenceRecord` incluye tarea/contexto, generacion, soporte independiente, loss/calibracion, costo y OOD.

`CapabilityDevelopmentProposal` agrega superficie/API, permisos necesarios, threat model, pruebas y plan de rollback. Ninguno contiene permisos efectivos ni puede llamar al promoter por si mismo. La promocion sigue pasando por el propietario RSI y su generacion valida.

## 8. Errores y compatibilidad

Errores tipados: UnsupportedVersion, UnauthorizedPeer, ScopeDenied, ConsentExpired, StaleContext, IdentityMismatch, UnavailableSource, BudgetDenied, Busy, Cancelled y InternalUnavailable. No silenciar errores de encode con `.ok()` ni exponer texto personal en mensajes root.

Versiones antiguas de CLI/contexto siguen funcionando; el nuevo endpoint no cambia `is_privileged` de las solicitudes viejas. Un cliente Swift y servidor de versiones incompatibles degradan a lectura soportada o presentan actualizacion necesaria, sin interpretar campos por posicion.

## 9. Contratos de comportamiento personal (propuestos, no implementados)

```rust
pub struct BehaviorEvidence {
    pub source: SourceHandle,
    pub grant: GrantId,
    pub consent_revision: u64,
    pub owner_uid: u32,         // UID efectivo verificado por el broker.
    pub observed_session: SessionId,
    pub source_generation: u64,
    pub observed_host_ns: u64,
    pub expires_host_ns: u64,
    pub privacy: PrivacyClass,
    pub origin: BehaviorOrigin,  // ObservedUser, ExplicitDemo, ApolloInduced.
    pub lineage: Vec<EvidenceRef>,
}
pub enum PreferenceOrigin { Explicit, Inferred, Corrected }
pub struct PreferenceClaim {
    pub origin: PreferenceOrigin,
    pub context: ContextScope,
    pub evidence: Vec<EvidenceRef>,
    pub confidence: BoundedProbability,
    pub expires_host_ns: u64,
    pub suppressed: bool,
}
pub struct RoutineDraft {
    pub id: RoutineId,
    pub version: u64,
    pub owner_uid: u32,
    pub created_session: SessionId,
    pub source_revision: u64,
    pub goal: PersonalGoal,
    pub steps: Vec<PlanStep>, // <=8, catalogo existente.
    pub success: SuccessCriterion,
}
pub struct SimulationReport {
    pub routine: RoutineId,
    pub version: u64,
    pub outcome: SimulatedOutcome,
    pub assumptions: Vec<EvidenceRef>,
}
```

Los nombres de tipos nuevos (`RoutineId`, `RoutineRunId`, `PrivacyClass`, `ContextScope`, `BehaviorOrigin`, `PersonalGoal`, `SimulatedOutcome`, `PreferenceCorrection`, `RoutineFeedback`, `SuggestionScope`) son placeholders de un contrato versionado que E16 congela antes de implementar. Limitar bytes, cadenas, numeros de referencias y duracion al deserializar; no importar grants u ownership desde un checkpoint. `owner_uid` persistido solo sirve para aislar y encontrar memoria bajo el usuario autenticado; se compara con el UID efectivo del peer, no lo autentica. `SessionId` no es identidad permanente ni sobrevive como permiso ejecutable tras restart/logout: toda nueva consulta o ejecucion reautentica y vincula la sesion actual. Evidencia incompleta/corrupta/revocada degrada la sugerencia a Unknown/Stale, sin generar ejecucion.

`BehaviorEvidence` se crea solo con permiso de recoleccion; una preferencia declarada puede registrarse por interaccion humana autenticada con consentimiento de persistencia distinto. La precedencia de confianza es correccion/negativa explicita vigente > preferencia explicita > inferencia condicionada a contexto. Una correccion no crea una observacion falsa. Contradicciones, fuentes derivadas y falta de soporte son visibles; un mismo episodio y sus embeddings no aportan votos independientes.

`RoutineDraft` es propuesta, no `TypedPlan` admitido. `SimulateRoutine` opera exclusivamente sobre snapshots/actuadores de prueba, no obtiene handle de actuadores reales ni permite `RootAction`; el reporte lleva `Simulated` obligatorio y nunca `DecisionId`/receipt real/Gold. Solo `ConfirmRoutine` con consentimiento y grants vigentes convierte la version congelada a un plan admitido. El broker ejecuta pasos de usuario, el Core conserva arbitraje de pasos sistemicos y todos producen receipts/terminales por su propietario. Los pasos no compensables se identifican antes de confirmar.

`CorrectPreference`, `SuppressSuggestion`, `ForgetSource`, `StopRoutine` y `UndoRoutine` tienen identidad, dedup y terminal distinto. Revocar/olvidar durante recopilacion, entrenamiento o ejecucion cancela trabajo pendiente, invalida generaciones dependientes y revalida antes de cada nuevo paso. Efectos ya confirmados permanecen en auditoria minimizada; olvidar un origen no transforma una actuacion realizada en una simulacion. `RoutineFeedback` registra aceptacion/rechazo, cambio de objetivo y resultado reportado, separado de telemetria directa.
