import Foundation

/// A query-time projection of ephemeral broker grants for the caller's exact
/// source/revision. The broker intentionally does not return a source label,
/// registered revision, persisted data or OS-presence attestation.
public struct SourceAuthoritySnapshot: Sendable, Equatable {
    public let brokerInstanceID: UInt64
    public let authorityEpoch: UInt64
    public let learn: Bool
    public let recommend: Bool
    public let simulate: Bool

    public init?(_ value: JSONValue) {
        guard case .object(var fields) = value else { return nil }
        // BrokerReply attaches the separate, optional envelope receipt after
        // verifying the IPC request ID. It is not an authority-status field.
        if let receipt = fields.removeValue(forKey: "operation_receipt"),
           receipt.objectValue == nil { return nil }
        guard Set(fields.keys) == Set([
            "type", "broker_instance_id", "authority_epoch", "learn",
            "recommend", "simulate", "execute", "volatile",
            "os_user_presence_verified"
        ]),
            fields["type"]?.stringValue == "source-authority-status",
            let brokerInstanceID = fields["broker_instance_id"]?.uintValue,
            let authorityEpoch = fields["authority_epoch"]?.uintValue,
            let learn = fields["learn"]?.boolValue,
            let recommend = fields["recommend"]?.boolValue,
            let simulate = fields["simulate"]?.boolValue,
            fields["execute"]?.boolValue == false,
            fields["volatile"]?.boolValue == true,
            fields["os_user_presence_verified"]?.boolValue == false
        else { return nil }
        self.brokerInstanceID = brokerInstanceID
        self.authorityEpoch = authorityEpoch
        self.learn = learn
        self.recommend = recommend
        self.simulate = simulate
    }

    public var lines: [String] {
        [
            "Consulta puntual · instancia del broker \(brokerInstanceID) · generación de autoridad \(authorityEpoch)",
            "Learn: \(learn ? "permitido" : "sin permiso") · Recommend: \(recommend ? "permitido" : "sin permiso") · Simulate: \(simulate ? "permitido" : "sin permiso")",
            "Execute: deshabilitado. Estado volátil en el instante de consulta; puede cambiar después de una revocación, reinicio o cambio de sesión.",
            "No confirma desbloqueo de pantalla, presencia humana, estado durable ni efectos reales."
        ]
    }
}
