import Foundation

public enum ResponseSummary {
    /// Concise structured summaries, without interpreting unknown as zero or
    /// inventing causal effects from user feedback.
    public static func lines(for result: JSONValue) -> [String] {
        guard case .object(let object) = result else { return [result.prettyJSON] }
        if object["type"]?.stringValue == "source-authority-status" {
            guard let status = SourceAuthoritySnapshot(result) else {
                return ["Consulta de permisos incompatible; no se infiere ninguna autorización."]
            }
            let receiptLines = object["operation_receipt"].map(OperationAuditSummary.receiptLines) ?? []
            return status.lines + receiptLines
        }
        let lines: [String]
        switch object["kind"]?.stringValue {
        case "machine-evidence":
            guard let evidence = MachineEvidenceSnapshot(result) else {
                return ["Evidencia técnica no interpretable: formato, procedencia o garantías incompatibles; no se considera una medición válida."]
            }
            lines = evidence.lines
        case "routine-preview", "routine-rehearsal":
            lines = routineLines(result)
        case "synthetic-routine-replay":
            lines = syntheticReplayLines(result)
        case "trial-evaluation":
            lines = trialLines(result)
        case "prospective-task-evaluation":
            lines = prospectiveTaskLines(result)
        case "trial-registered", "outcome-recorded", "prospective-task-started", "prospective-task-recovered", "prospective-task-terminal":
            lines = outcomeReceiptLines(result)
        case "broker-health":
            lines = brokerHealthLines(result)
        case "operation-audit":
            lines = OperationAuditSummary.auditLines(result)
        default:
            var fallback: [String] = []
            if let type = object["type"]?.stringValue { fallback.append("Tipo: \(type)") }
            for key in [
                "kind", "available", "reason", "missing", "observed_at", "status", "cycles",
                "daemon_epoch", "profile", "thermal", "coverage", "health",
                "advice", "imitation", "alternative", "experiment", "insufficient_evidence", "simulated",
                "baseline", "uncertainty", "potential_harm", "trial_id", "result",
                "trial_outcomes_persisted", "live_grants"
            ] {
                if let value = object[key] {
                    let brief = value.prettyJSON.replacingOccurrences(of: "\n", with: " ")
                    fallback.append("\(key): \(String(brief.prefix(240)))")
                }
            }
            if fallback.isEmpty { fallback.append("Respuesta estructurada recibida. Ver detalles.") }
            lines = fallback
        }
        guard let receipt = object["operation_receipt"] else { return lines }
        return lines + OperationAuditSummary.receiptLines(receipt)
    }

    private static func short(_ value: JSONValue?, limit: Int = 160) -> String {
        guard let value else { return "desconocido" }
        return String((value.stringValue ?? value.prettyJSON).replacingOccurrences(of: "\n", with: " ").prefix(limit))
    }

    public static func routineLines(_ result: JSONValue) -> [String] {
        let kind = result["kind"]?.stringValue
        var lines = [
            kind == "routine-rehearsal"
                ? "Ensayo estructural de rutina (sin actuar sobre el equipo)"
                : "Propuesta de rutina (no ejecutada)"
        ]
        let status = result["status"]?.stringValue ?? "desconocido"
        lines.append("Estado: \(status)")
        if result["available"]?.boolValue == false || status == "insufficient-evidence" {
            lines.append("No hay evidencia suficiente para proponer pasos.")
        }
        if let id = result["draft_id"]?.uintValue, id > 0 {
            lines.append("Borrador temporal #\(id), versión \(short(result["draft_revision"]))")
        } else {
            lines.append("Sin borrador vinculado; una ejecución posterior no queda autorizada.")
        }
        if let binding = result["preview_binding"]?.stringValue {
            lines.append("Vinculación del ensayo: \(binding == "explicit" ? "previsualización específica" : "implícita (sin ID previo)")")
        }
        if let seconds = result["expires_in_seconds"]?.uintValue {
            lines.append("Vida inicial del borrador: \(seconds) s; cambios de contexto/permiso lo invalidan.")
        }
        if let steps = result["typed_steps"]?.arrayValue {
            if steps.isEmpty { lines.append("Pasos: ninguno") }
            for (offset, step) in steps.prefix(8).enumerated() {
                let number = step["index"]?.uintValue.map(String.init) ?? String(offset + 1)
                let kind = short(step["kind"])
                let strategy = short(step["strategy"])
                let basis = short(step["basis"])
                let evidence = step["evidence_ids"]?.arrayValue?
                    .prefix(8).compactMap { $0.uintValue }.map(String.init).joined(separator: ", ") ?? ""
                lines.append("Paso \(number): \(strategy) · \(kind) · base: \(basis)"
                    + (evidence.isEmpty ? " · evidencia no indicada" : " · evidencia IDs: \(evidence)"))
                if let source = step["evidence_provenance"] {
                    lines.append("Origen de evidencia: \(short(source))")
                }
                if let estimated = step["estimated_effect"] {
                    lines.append("Efecto de este paso: \(short(estimated))")
                }
                if step["execution_available"]?.boolValue == false {
                    lines.append("Paso no ejecutable desde este Command Center.")
                }
                if let uncertainty = step["uncertainty"] {
                    lines.append("Incertidumbre del paso: \(short(uncertainty))")
                }
            }
        } else if let legacy = result["steps"]?.arrayValue {
            lines.append("Pasos del protocolo anterior (sin linaje tipado): "
                + legacy.prefix(8).map { short($0) }.joined(separator: ", "))
        }
        if let uncertainty = result["uncertainty"] {
            lines.append("Incertidumbre declarada: \(short(uncertainty))")
        } else {
            lines.append("Confianza cuantitativa: no medida; ejemplos declarados no prueban comportamiento externo.")
        }
        if let checks = result["structural_checks_passed"]?.boolValue {
            lines.append("Validaciones estructurales: \(checks ? "superadas" : "no superadas")")
        }
        if let mode = result["simulation_mode"] {
            lines.append("Modo: \(short(mode)); esto NO simula aplicaciones ni el equipo real.")
        }
        if result["environment_simulated"]?.boolValue == false {
            lines.append("El entorno real NO fue simulado.")
        }
        if result["observed_outcome"] == .null {
            lines.append("Resultado observado: ninguno.")
        }
        if let estimated = result["estimated_effect"] {
            lines.append("Efecto estimado: \(short(estimated))")
        }
        if result["execution_enabled"]?.boolValue == false {
            lines.append("Ejecución: deshabilitada.")
        }
        if result["real_action_receipt"]?.boolValue == false {
            lines.append("Recibo de acción real: no existe.")
        }
        if result["gold_evidence"]?.boolValue == false {
            lines.append("Gold/beneficio causal: no demostrado.")
        }
        return lines
    }

    public static func syntheticReplayLines(_ result: JSONValue) -> [String] {
        let hasShadow = ShadowWorldSummary.hasMetadata(result)
        let shadow = hasShadow ? ShadowWorldSummary(result) : nil
        if hasShadow && shadow == nil {
            return [
                "REPRODUCCIÓN FICTICIA: metadatos de estado o transición inválidos/incompatibles.",
                "No se acepta ni presenta progreso virtual; no se ejecutó ni simuló macOS.",
                "Ningún resultado humano, beneficio, causalidad o recibo de acción real queda demostrado."
            ]
        }
        var lines = [
            "REPRODUCCIÓN EN ESTADO FICTICIO: no se ejecuta ni se simula el equipo real.",
            "Modo: \(short(result["mode"])); escenario cerrado: \(short(result["fixture"]))",
            "Resultado hipotético: \(short(result["status"])); NO es un resultado observado.",
            "Borrador explícito: \(short(result["draft_id"]))",
            "Presupuesto de pasos: \(short(result["budget_steps"]))",
            "Pasos considerados hipotéticamente: \(short(result["steps_considered"]))"
        ]
        if let receipts = result["synthetic_step_receipts"]?.arrayValue {
            for item in receipts.prefix(8) {
                lines.append(
                    "Paso \(short(item["index"])) · \(short(item["strategy"])) (\(short(item["kind"])))"
                    + " — \(short(item["status"])); motivo: \(short(item["reason"]))"
                    + (item["synthetic"]?.boolValue == true ? " [sintético]" : " [sin sello sintético]")
                )
            }
            if receipts.isEmpty { lines.append("Sin pasos reproducidos en la ficción.") }
        } else {
            lines.append("No se incluyó traza tipada; no se puede afirmar progreso.")
        }
        if let shadow { lines.append(contentsOf: shadow.lines) }
        lines.append("Estado ficticio reproducido: \(result["synthetic_fixture_replayed"]?.boolValue == true ? "sí" : "no confirmado").")
        lines.append("Entorno real simulado: \(result["environment_simulated"]?.boolValue == false ? "NO" : "no confirmado").")
        lines.append("Resultado real observado: ninguno.")
        lines.append("Acción/recibo reales, Gold, causalidad y utilidad demostrada: ninguno.")
        if result["execution_enabled"]?.boolValue == true
            || result["real_action_receipt"]?.boolValue == true
            || result["gold_evidence"]?.boolValue == true
            || result["causal_proof"]?.boolValue == true
            || result["observed_outcome"] != .null
            || result["utility_estimate"] != .null {
            lines.append("AVISO: respuesta incompatible con una simulación puramente ficticia; no admitirla como evidencia.")
        }
        return lines
    }

    public static func trialLines(_ result: JSONValue) -> [String] {
        guard let evaluation = result["evaluation"] else {
            return ["Evaluación sin resultados legibles. Consultar JSON del broker."]
        }
        var lines = [
            "Evaluación descriptiva de mediciones declaradas por la persona.",
            "Los ensayos y resultados se almacenan de forma privada hasta olvidar la fuente o todo.",
            "Consultar después de reiniciar requiere un nuevo permiso Recommend para la fuente y revisión."
        ]
        lines.append("Veredicto: \(short(evaluation["verdict"]))")
        lines.append("Trial: \(short(evaluation["trial_id"])) · Métrica: \(short(evaluation["metric"]))")
        for (field, title) in [("manual", "Manual"), ("advisory", "Con consejo")] {
            if let arm = evaluation[field] {
                lines.append("\(title): n=\(short(arm["count"])), media=\(short(arm["mean"]))")
            }
        }
        lines.append("Diferencia favorable descriptiva: \(short(evaluation["descriptive_gain"]))")
        lines.append("Incertidumbre: \(short(evaluation["uncertainty"]))")
        lines.append("Soporte insuficiente: \(short(evaluation["insufficient_support"]))")
        lines.append("Perjuicio posible: \(short(evaluation["potential_harm"]))")
        lines.append("Causalidad demostrada: NO; no autoriza acciones ni promociona Gold.")
        return lines
    }

    public static func prospectiveTaskLines(_ result: JSONValue) -> [String] {
        guard ProspectiveTaskEvaluation(result) != nil,
              let evaluation = result["evaluation"] else {
            return ["Evaluación prospectiva no interpretable o incompatible: sin resultado acreditable, sin causalidad ni autorización."]
        }
        var lines = [
            "Intentos voluntarios: reloj y brazo/cohorte fijados por el broker ANTES del resultado.",
            "Estos recibos no prueban tareas independientes ni resultados observados externamente.",
            "Manual y con consejo son AUTORREPORTES, NO grupos de control causales."
        ]
        lines.append("Trial: \(short(evaluation["trial_id"])) · Intentos: \(short(evaluation["attempts"])) · Censurados: \(short(evaluation["censored"])) · Abiertos: \(short(evaluation["awaiting_terminal"]))")
        for (field, label) in [
            ("exploratory_manual", "Exploración manual"),
            ("exploratory_advisory", "Exploración con consejo"),
            ("heldout_manual", "Retenido manual"),
            ("heldout_advisory", "Retenido con consejo")
        ] {
            if let arm = evaluation[field] {
                lines.append("\(label): n=\(short(arm["count"])), media=\(short(arm["mean"]))")
            }
        }
        lines.append("Ganancia retenida: \(short(evaluation["heldout_gain"])) · SEM descriptivo: \(short(evaluation["heldout_descriptive_standard_error"]))")
        lines.append("Veredicto: \(short(evaluation["verdict"])) · Causalidad/beneficio neto/autoridad Core: NO verificados.")
        return lines
    }

    private static func outcomeReceiptLines(_ result: JSONValue) -> [String] {
        var lines = ["Recibo del broker: \(short(result["kind"]))"]
        if let attempt = result["attempt"] {
            lines.append("Intento: \(short(attempt["attempt_id"])) · Brazo fijado: \(short(attempt["arm"])) · Cohorte fijada: \(short(attempt["cohort"])) · Estado: \(short(attempt["terminal"]))")
            lines.append("Registro de inicio/cierre por reloj del broker; NO certifica tarea independiente ni beneficio causal.")
        }
        let persistent = result["persistent"]?.boolValue ?? result["persisted"]?.boolValue
        if persistent == true {
            lines.append("Guardado en almacenamiento privado duradero del broker: sobrevive al reinicio hasta olvidar la fuente o todo.")
            lines.append("Los permisos Learn/Recommend NO se restauran al reiniciar; deben concederse de nuevo.")
        } else if persistent == false {
            lines.append("Este recibo NO confirma persistencia. Verifica la versión/estado del broker.")
        } else {
            lines.append("Persistencia no indicada en el recibo; verificar salud/versión del broker.")
        }
        if let origin = result["source"] ?? result["measurement_source"] {
            lines.append("Procedencia: \(short(origin))")
        }
        if let verified = result["observed_effect_verified"]?.boolValue, !verified {
            lines.append("No se verificó el efecto observado independientemente del reporte humano.")
        }
        lines.append("Persistir una declaración no verifica su exactitud, eficacia ni causalidad.")
        return lines
    }

    private static func brokerHealthLines(_ result: JSONValue) -> [String] {
        var lines = [
            "Estado del broker: \(short(result["status"]))",
            "Permisos reportados durante esta consulta (pueden cambiar): \(short(result["live_grants"]))"
        ]
        if result["console_session"]?.stringValue == "primary-eligible-at-dispatch-not-unlock-proof"
            && result["screen_unlock_verified"]?.boolValue == false
            && result["user_presence_verified"]?.boolValue == false {
            lines.append("Sesión de consola primaria elegible al consultar; NO acredita pantalla desbloqueada ni presencia o consentimiento humano.")
        }
        if result["trial_outcomes_persisted"]?.boolValue == true {
            lines.append("Ensayos y resultados: almacenamiento privado duradero hasta olvidar fuente/todo.")
            lines.append("Reiniciar el broker NO restaura permisos Learn/Recommend.")
        } else {
            lines.append("Persistencia de ensayos/resultados no confirmada por este broker.")
        }
        if let count = result["recommend_visible_trials"] {
            lines.append("Ensayos visibles con Recommend vigente: \(short(count))")
        }
        if let count = result["recommend_visible_outcomes"] {
            lines.append("Resultados visibles con Recommend vigente: \(short(count))")
        }
        if result["recommend_visible_trials"] != nil || result["recommend_visible_outcomes"] != nil {
            lines.append("Los conteos visibles dependen del permiso Recommend; 0 no demuestra que el almacenamiento esté vacío.")
        }
        lines.append("Datos reportados por la persona, no verificados independientemente ni prueba causal.")
        return lines
    }
}
