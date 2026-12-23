import Foundation
import Darwin

public enum CompanionQuestion: Equatable {
    case swap, status, evidence

    public init?(_ text: String) {
        guard text.utf8.prefix(513).count <= 512 else { return nil }
        let normalized = text.folding(options: [.caseInsensitive, .diacriticInsensitive],
                                      locale: Locale(identifier: "es"))
        let words = normalized.split(whereSeparator: { !$0.isLetter && !$0.isNumber })
        let tokens = Set(words)
        let phrase = " " + words.joined(separator: " ") + " "
        let topics: [(Self, Bool)] = [
            (.swap, tokens.contains("swap")),
            (.status, tokens.contains("estado") || phrase.contains(" como esta mi mac ")),
            (.evidence, tokens.contains("evidencia"))
        ]
        let matches = topics.filter { $0.1 }
        guard matches.count == 1 else { return nil }
        self = matches[0].0
    }
}

public struct SwapReading {
    public let usedBytes: UInt64
    public let at: Date

    public init?(usedBytes: UInt64, totalBytes: UInt64, at: Date) {
        guard usedBytes <= totalBytes else { return nil }
        self.usedBytes = usedBytes
        self.at = at
    }

    public static func current() -> Self? {
        var sample = xsw_usage()
        var size = MemoryLayout<xsw_usage>.size
        guard sysctlbyname("vm.swapusage", &sample, &size, nil, 0) == 0,
              size == MemoryLayout<xsw_usage>.size else { return nil }
        return Self(usedBytes: sample.xsu_used, totalBytes: sample.xsu_total, at: Date())
    }

    public static let unavailableAnswer =
        "No pude medir el swap actual en macOS. Tampoco tengo datos para decir si subió o qué lo causó."

    public var answer: String {
        let mib = usedBytes / 1_048_576
        let amount = usedBytes > 0 && mib == 0 ? "menos de 1 MiB" : "\(mib) MiB"
        let time = at.formatted(date: .abbreviated, time: .standard)
        return """
        macOS reporta \(amount) de swap en uso (\(time)).

        Con una sola muestra no puedo saber si subió ni qué lo causó. macOS puede conservar páginas en swap de una carga anterior aunque ahora haya RAM disponible. Esta lectura no permite atribuir el uso a una app.
        """
    }
}
