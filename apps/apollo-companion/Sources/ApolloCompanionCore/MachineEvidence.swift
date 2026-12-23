import Foundation

/// Human-readable, fail-closed interpretation of the broker's aggregate-only
/// projection. This is display data: it never changes machine authority.
public struct MachineEvidenceSnapshot: Sendable {
    public enum Reason: String, Sendable {
        case fresh
        case daemonUnavailable = "daemon-metrics-unavailable"
        case stale = "stale-or-unknown-timestamp"
        case modelUnavailable = "machine-understanding-unavailable"
    }

    public struct SourceCoverage: Sendable {
        public let verified: UInt64
        public let partial: UInt64
        public let unavailable: UInt64
        public let total: UInt64
        public let verifiedFraction: Double?
    }

    public struct Census: Sendable {
        public let observed: UInt64
        public let expected: UInt64
    }

    public struct TechnicalWorkerTasks: Sendable {
        public let begins: UInt64
        public let succeeded: UInt64
        public let failed: UInt64
        public let censored: UInt64
        public let pending: UInt64
        public let historical: UInt64
        public let heldoutScored: UInt64
        public let lostEvents: UInt64
        public let streamComplete: Bool
    }
    public struct JointResources: Sendable {
        public let cohortsStarted: UInt64
        public let pairs: UInt64
        public let training: UInt64
        public let heldout: UInt64
        public let censored: UInt64
        public let historicalCensored: UInt64
        public let historicalCompleted: UInt64
        public let historicalRSSWorse: UInt64
        public let historicalPressureWorse: UInt64
        public let retired: UInt64
        public let live: Bool
        public let rssModelMAEBytes: Double?
        public let rssPersistenceMAEBytes: Double?
        public let pressureModelMAE: Double?
        public let pressurePersistenceMAE: Double?
    }

    public let reason: Reason
    public let daemonAvailable: Bool
    public let modelAvailable: Bool
    public let sampleAgeMs: UInt64?
    public let daemonEpoch: UInt64?
    public let coverage: SourceCoverage?
    public let processCensus: Census?
    public let serviceCensus: Census?
    public let ownCycleUs: UInt64?
    public let ownRSSBytes: UInt64?
    public let technicalTasks: TechnicalWorkerTasks?
    public let jointResources: JointResources?

    public var fresh: Bool { reason == .fresh && daemonAvailable && modelAvailable }

    public init?(_ result: JSONValue) {
        guard result["kind"]?.stringValue == "machine-evidence",
              result["schema_version"]?.uintValue == 1,
              result["scope"]?.stringValue == "aggregate-read-only",
              result["source"]?.stringValue == "daemon-get-metrics",
              let claimedAvailable = result["available"]?.boolValue,
              let daemonAvailable = result["daemon_available"]?.boolValue,
              let modelAvailable = result["machine_understanding_available"]?.boolValue,
              let reason = Reason(rawValue: result["reason"]?.stringValue ?? ""),
              result["personal_content"]?.boolValue == false,
              result["action_authority"]?.boolValue == false,
              result["observed_user_benefit"]?.boolValue == false,
              result["causal_benefit_proven"]?.boolValue == false
        else { return nil }

        let age = result["sample_age_ms"]?.uintValue
        // An untrusted/inconsistent status must never be displayed as fresh.
        // Even when understanding is absent, a claimed live daemon needs a
        // current timestamp; otherwise the UI would mislabel stale metrics.
        if daemonAvailable && !(age.map { $0 <= 5_000 } ?? false) { return nil }
        let fresh = claimedAvailable && daemonAvailable && modelAvailable
            && reason == .fresh && (age.map { $0 <= 5_000 } ?? false)
        if reason == .fresh && !fresh { return nil }
        if claimedAvailable && !fresh { return nil }
        // The broker establishes model freshness using a *different* host
        // monotonic watermark and exact daemon epoch. A recent daemon frame
        // alone cannot renew or authenticate a stale model.
        if fresh {
            guard let modelAge = result["model_sample_age_ms"]?.uintValue,
                  modelAge <= 5_000,
                  result["model_freshness"]?.stringValue == "model-monotonic-watermark-and-epoch",
                  (result["daemon_epoch"]?.uintValue ?? 0) > 0
            else { return nil }
        }
        switch reason {
        case .fresh: break
        case .daemonUnavailable, .stale:
            guard !daemonAvailable && !modelAvailable else { return nil }
        case .modelUnavailable:
            guard daemonAvailable && !modelAvailable else { return nil }
        }

        self.reason = reason
        self.daemonAvailable = daemonAvailable
        self.modelAvailable = modelAvailable
        sampleAgeMs = age
        daemonEpoch = result["daemon_epoch"]?.uintValue.flatMap { $0 > 0 ? $0 : nil }

        let rawCoverage = fresh ? result["coverage"] : nil
        if let rawCoverage,
           let verified = Self.sourceCount(rawCoverage["sources_verified"]),
           let partial = Self.sourceCount(rawCoverage["sources_partial"]),
           let unavailable = Self.sourceCount(rawCoverage["sources_unavailable"]),
           let total = rawCoverage["sources_total"]?.uintValue,
           total > 0, total == verified + partial + unavailable {
            let fraction = Self.finiteFraction(rawCoverage["verified_source_fraction"])
            let validFraction = fraction.flatMap { value -> Double? in
                abs(value - Double(verified) / Double(total)) < 0.000_001 ? value : nil
            }
            coverage = SourceCoverage(verified: verified, partial: partial,
                                      unavailable: unavailable, total: total,
                                      verifiedFraction: validFraction)
        } else {
            coverage = nil
        }
        processCensus = fresh ? Self.census(rawCoverage?["process_census"]) : nil
        serviceCensus = fresh ? Self.census(rawCoverage?["service_census"]) : nil

        let selfModel = fresh ? result["self_model"] : nil
        if selfModel?["measurement"]?.stringValue == "apollo-runtime-own-cost-only" {
            ownCycleUs = selfModel?["own_cycle_us"]?.uintValue
            ownRSSBytes = selfModel?["own_rss_bytes"]?.uintValue
        } else {
            ownCycleUs = nil
            ownRSSBytes = nil
        }
        if fresh, let tasks = result["technical_worker_tasks"], tasks != .null {
            guard tasks["kind"]?.stringValue == "technical-launchd-scan-readonly",
                  tasks["scope"]?.stringValue == "actual-worker-begin-terminal-only",
                  tasks["independent_human_tasks_verified"]?.boolValue == false,
                  tasks["distinct_machines_verified"]?.boolValue == false,
                  tasks["causal_proof"]?.boolValue == false,
                  tasks["net_benefit_verified"]?.boolValue == false,
                  tasks["authority"]?.boolValue == false,
                  let begins = tasks["begins"]?.uintValue, begins <= 16,
                  let succeeded = tasks["succeeded"]?.uintValue, succeeded <= begins,
                  let failed = tasks["failed"]?.uintValue, failed <= begins,
                  let censored = tasks["censored"]?.uintValue, censored <= begins,
                  let pending = tasks["pending"]?.uintValue, pending <= 1,
                  let historical = tasks["restored_historical_only"]?.uintValue, historical <= 32,
                  let heldout = tasks["heldout_prequential_scored"]?.uintValue, heldout <= 8,
                  let lostEvents = tasks["event_delivery_loss_count"]?.uintValue,
                  let streamComplete = tasks["complete_event_stream"]?.boolValue,
                  streamComplete == (lostEvents == 0),
                  succeeded + failed + censored + pending <= begins,
                  heldout <= succeeded,
                  streamComplete || heldout == 0,
                  streamComplete || (tasks["heldout_model_mae_ms"] == nil || tasks["heldout_model_mae_ms"] == .null),
                  streamComplete || (tasks["heldout_persistence_mae_ms"] == nil || tasks["heldout_persistence_mae_ms"] == .null)
            else { return nil }
            technicalTasks = TechnicalWorkerTasks(
                begins: begins, succeeded: succeeded, failed: failed, censored: censored,
                pending: pending, historical: historical, heldoutScored: heldout,
                lostEvents: lostEvents, streamComplete: streamComplete)
        } else {
            technicalTasks = nil
        }
        if fresh, let pair = result["joint_resources"], pair != .null {
            guard pair["kind"]?.stringValue == "technical-joint-rss-pressure-prequential",
                  pair["scope"]?.stringValue == "bounded-500ms-sensor-age-process-host-observations",
                  pair["baseline"]?.stringValue == "observational-last-value-not-no-intervention",
                  pair["independent_task_verified"]?.boolValue == false,
                  pair["causal_proof"]?.boolValue == false,
                  pair["net_benefit_verified"]?.boolValue == false,
                  pair["core_authority"]?.boolValue == false,
                  let cohortsStarted = pair["cohorts_started"]?.uintValue,
                  let pairs = pair["pair_count"]?.uintValue, pairs <= 17,
                  let training = pair["training_resolved"]?.uintValue, training <= 8,
                  let heldout = pair["heldout_scored"]?.uintValue, heldout <= 8,
                  let censored = pair["censored"]?.uintValue, censored <= 1,
                  let historicalCensored = pair["historical_censored"]?.uintValue,
                  let historicalCompleted = pair["historical_completed"]?.uintValue,
                  let historicalRSSWorse = pair["historical_rss_model_worse"]?.uintValue,
                  let historicalPressureWorse = pair["historical_pressure_model_worse"]?.uintValue,
                  historicalRSSWorse <= historicalCompleted,
                  historicalPressureWorse <= historicalCompleted,
                  let retired = pair["retired_cohorts"]?.uintValue,
                  historicalCompleted <= cohortsStarted,
                  retired <= cohortsStarted,
                  (pairs == 0 || cohortsStarted > 0),
                  let live = pair["live"]?.boolValue,
                  let direct = pair["source_1_and_6_direct"]?.boolValue,
                  training + heldout + 1 == pairs || pairs == 0,
                  (!live || direct),
                  let rssModel = Self.nonnegativeOptional(pair["rss_model_mae_bytes"]),
                  let rssBase = Self.nonnegativeOptional(pair["rss_persistence_mae_bytes"]),
                  let pressureModel = Self.fractionOptional(pair["pressure_model_mae_fraction"]),
                  let pressureBase = Self.fractionOptional(pair["pressure_persistence_mae_fraction"]),
                  ((training == 8 && heldout == 8 && censored == 0)
                   || (rssModel == nil && rssBase == nil && pressureModel == nil && pressureBase == nil))
            else { return nil }
            jointResources = JointResources(cohortsStarted: cohortsStarted,
                pairs: pairs, training: training, heldout: heldout,
                censored: censored, historicalCensored: historicalCensored,
                historicalCompleted: historicalCompleted,
                historicalRSSWorse: historicalRSSWorse,
                historicalPressureWorse: historicalPressureWorse,
                retired: retired,
                live: live, rssModelMAEBytes: rssModel, rssPersistenceMAEBytes: rssBase,
                pressureModelMAE: pressureModel, pressurePersistenceMAE: pressureBase)
        } else {
            jointResources = nil
        }
    }

    private static func sourceCount(_ value: JSONValue?) -> UInt64? {
        guard let count = value?.uintValue, count <= UInt64(UInt16.max) else { return nil }
        return count
    }

    private static func finiteFraction(_ value: JSONValue?) -> Double? {
        let number: Double
        switch value {
        case .number(let supplied): number = supplied
        case .unsigned(let supplied): number = Double(supplied)
        case .integer(let supplied): number = Double(supplied)
        default: return nil
        }
        return number.isFinite && (0...1).contains(number) ? number : nil
    }

    private static func nonnegativeOptional(_ value: JSONValue?) -> Double?? {
        guard let value, value != .null else { return .some(nil) }
        let number: Double
        switch value {
        case .number(let n): number = n
        case .unsigned(let n): number = Double(n)
        case .integer(let n): number = Double(n)
        default: return nil
        }
        guard number.isFinite && number >= 0 && number <= Double(1 << 53) else { return nil }
        return .some(number)
    }

    private static func fractionOptional(_ value: JSONValue?) -> Double?? {
        guard let value, value != .null else { return .some(nil) }
        guard let number = finiteFraction(value) else { return nil }
        return .some(number)
    }

    private static func census(_ value: JSONValue?) -> Census? {
        guard let observed = value?["observed"]?.uintValue,
              let expected = value?["expected"]?.uintValue,
              expected > 0, observed <= expected, expected <= UInt64(UInt32.max)
        else { return nil }
        return Census(observed: observed, expected: expected)
    }

    public var lines: [String] {
        var lines = [
            "Evidencia técnica agregada del daemon (GetMetrics), solo lectura.",
            "Estado: \(statusText)",
            "Procedencia: daemon-get-metrics; no incluye procesos identificables, fuentes individuales ni información personal.",
            "Muestra: \(sampleAgeMs.map { "\($0) ms de antigüedad al consultar" } ?? "fecha desconocida")",
            "Epoch del daemon: \(daemonEpoch.map(String.init) ?? "desconocido"); no identifica una persona ni un dispositivo."
        ]
        if fresh, let coverage {
            lines.append("Fuentes con estado: \(coverage.total) · verificadas \(coverage.verified), parciales \(coverage.partial), no disponibles \(coverage.unavailable).")
            if let fraction = coverage.verifiedFraction {
                lines.append(String(format: "Proporción verificada entre fuentes con estado: %.1f%%; NO es cobertura total de la máquina.", fraction * 100))
            } else {
                lines.append("Proporción verificada: desconocida (sin fracción coherente reportada).")
            }
        } else {
            lines.append("Cobertura y estados de fuentes: desconocidos; 0 no equivale a cobertura completa.")
        }
        if let processCensus {
            lines.append("Procesos: \(processCensus.observed) observados de \(processCensus.expected) esperados (agregado, no inventario individual).")
        } else {
            lines.append("Cobertura del censo de procesos: desconocida.")
        }
        if let serviceCensus {
            lines.append("Servicios: \(serviceCensus.observed) observados de \(serviceCensus.expected) esperados (agregado).")
        } else {
            lines.append("Cobertura del censo de servicios: desconocida.")
        }
        if let ownCycleUs { lines.append("Costo de Apollo: \(ownCycleUs) µs por ciclo reportados (telemetría operativa).") }
        if let ownRSSBytes { lines.append("Costo de Apollo: \(ownRSSBytes) bytes RSS reportados (telemetría operativa).") }
        if ownCycleUs == nil && ownRSSBytes == nil {
            lines.append("Costo operacional de Apollo: no disponible en esta muestra.")
        }
        if let technicalTasks {
            lines.append("Tareas TÉCNICAS del recolector read-only: iniciadas \(technicalTasks.begins), correctas \(technicalTasks.succeeded), fallidas \(technicalTasks.failed), censuradas \(technicalTasks.censored), pendientes \(technicalTasks.pending).")
            if !technicalTasks.streamComplete {
                lines.append("Cobertura DESCONOCIDA: \(technicalTasks.lostEvents) eventos de transporte técnico perdidos. Se censuró la cohorte y no hay puntaje prospectivo válido.")
            } else {
                lines.append("Sin pérdida reportada por la cola local (NO acredita tareas externas completas). Retenido técnico puntuado: \(technicalTasks.heldoutScored).")
            }
            lines.append("Historia no activa: \(technicalTasks.historical). NO son tareas de usuario, máquinas independientes ni un control causal sin intervención.")
        } else {
            lines.append("Recibos de tarea técnica real: sin cobertura acreditada en esta muestra.")
        }
        if let jointResources {
            lines.append("RSS proceso + presión host: pares \(jointResources.pairs), entrenamiento \(jointResources.training)/8, retenidos \(jointResources.heldout)/8; censurados \(jointResources.censored), históricos censurados \(jointResources.historicalCensored).")
            lines.append("Cohortes técnicas iniciadas \(jointResources.cohortsStarted), completadas históricas \(jointResources.historicalCompleted); modelo peor que persistencia: RSS \(jointResources.historicalRSSWorse), presión \(jointResources.historicalPressureWorse). No acredita beneficio.")
            if let model = jointResources.rssModelMAEBytes, let baseline = jointResources.rssPersistenceMAEBytes {
                lines.append(String(format: "RSS MAE modelo %.0f bytes vs persistencia %.0f bytes (observacional, NO causal).", model, baseline))
            }
            if let model = jointResources.pressureModelMAE, let baseline = jointResources.pressurePersistenceMAE {
                lines.append(String(format: "Presión MAE modelo %.4f vs persistencia %.4f (fracción, NO causal).", model, baseline))
            }
            lines.append("Esta cohorte NO acredita tareas humanas independientes, ahorro, autorización Core ni control sin intervención.")
        }
        lines.append("Limitaciones: métricas agregadas y cobertura parcial; no son mediciones de beneficio del usuario ni evidencia causal.")
        lines.append("No captura datos personales, no prueba mejoras y no otorga permisos ni ejecuta acciones.")
        return lines
    }

    private var statusText: String {
        switch reason {
        case .fresh: return "muestra reciente y modelo disponible"
        case .daemonUnavailable: return "métricas del daemon no disponibles"
        case .stale: return "muestra obsoleta, futura o con fecha desconocida"
        case .modelUnavailable: return "daemon disponible; modelo de comprensión no disponible"
        }
    }
}
