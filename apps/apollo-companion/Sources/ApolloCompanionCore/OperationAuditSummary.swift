import Foundation

/// Presentation of the broker's bounded, volatile decision metadata. A receipt
/// describes a broker decision, never human presence or an observed OS effect.
public enum OperationAuditSummary {
    private static func identifier(_ value: JSONValue?) -> String? {
        if let raw = value?.stringValue, !raw.isEmpty, raw.utf8.count <= 128 {
            return raw
        }
        return value?.uintValue.map(String.init)
    }

    private static func token(_ value: JSONValue?, maxBytes: Int = 80) -> String? {
        guard let raw = value?.stringValue, !raw.isEmpty,
              raw.utf8.count <= maxBytes,
              !raw.contains("\n"), !raw.contains("\r") else { return nil }
        return raw
    }

    private static func entry(_ receipt: JSONValue) -> (instance: String, line: String)? {
        guard let instance = identifier(receipt["broker_instance_id"]),
              let sequence = receipt["sequence"]?.uintValue, sequence > 0,
              let request = receipt["request_id"]?.uintValue, request > 0,
              let operation = token(receipt["operation"]),
              let decision = token(receipt["decision"]),
              let effect = token(receipt["effect"]),
              let commit = token(receipt["durable_commit"]),
              ["committed", "not-committed", "not-applicable", "unknown"].contains(commit),
              receipt["verified_user_presence"]?.boolValue == false,
              receipt["real_action_receipt"]?.boolValue == false,
              receipt["causal_proof"]?.boolValue == false
        else { return nil }
        let durableLabel: String
        switch commit {
        case "committed": durableLabel = "confirmada"
        case "not-committed": durableLabel = "no comprometida"
        case "not-applicable": durableLabel = "no aplica (lectura o permiso volátil)"
        default: durableLabel = "desconocida (commit indeterminado)"
        }
        return (instance,
                "#\(sequence) · solicitud \(request) · \(operation) · decisión: \(decision)"
                    + " · efecto declarado: \(effect) · escritura duradera: \(durableLabel)")
    }

    public static func receiptLines(_ receipt: JSONValue) -> [String] {
        guard let parsed = entry(receipt) else {
            return ["Recibo de operación incompatible: no se considera prueba de autorización ni efecto."]
        }
        return [
            "Recibo de decisión del broker (instancia \(parsed.instance)): \(parsed.line)",
            "Recibo solo informativo; no acredita presencia humana, acción real ni beneficio causal."
        ]
    }

    public static func auditLines(_ result: JSONValue) -> [String] {
        guard result["kind"]?.stringValue == "operation-audit",
              result["volatile"]?.boolValue == true,
              result["durable"]?.boolValue == false,
              result["tamper_evident"]?.boolValue == false,
              result["user_presence_verified"]?.boolValue == false,
              result["observed_effect_verified"]?.boolValue == false,
              result["core_decision_id"]?.boolValue == false,
              let instance = identifier(result["broker_instance_id"]),
              let entries = result["entries"]?.arrayValue,
              entries.count <= 32 else {
            return ["Auditoría incompatible o excesiva: no se muestran entradas como decisiones verificadas."]
        }
        var lines = [
            "Auditoría en memoria de la instancia \(instance): \(entries.count) decisiones (máximo 32).",
            "Volátil: se pierde al reiniciar el broker. No es registro duradero, presencia OS ni ejecución real."
        ]
        if entries.isEmpty { lines.append("No hay decisiones registradas en esta instancia.") }
        for receipt in entries {
            guard let item = entry(receipt), item.instance == instance else {
                return ["Auditoría incompatible: una entrada no tiene metadatos de decisión válidos."]
            }
            lines.append(item.line)
        }
        return lines
    }
}
