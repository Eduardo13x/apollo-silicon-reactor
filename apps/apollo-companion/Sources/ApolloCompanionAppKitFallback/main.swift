import AppKit
import Foundation
import ApolloCompanionCore

/// Only the user's current *selection*. The actual ability to FINISH remains
/// the broker's current Learn grant and its own persisted OPEN receipt.
private struct AppKitProspectiveScope: Equatable {
    let trialID: UInt64
    let sourceID: String
    let revision: UInt64
    let task: WorkTask
    let context: WorkContext
}

private final class AppKitFormDocument: NSView {
    override var isFlipped: Bool { true }
}

/// A bounded, entirely local Spotlight-style locator. It only chooses one of
/// the five existing views; it can never construct or dispatch a broker call.
private enum AppKitSafeSearch {
    static func section(for input: String) -> Int? {
        let query = String(input.prefix(96))
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        guard !query.isEmpty else { return nil }
        let entries: [(Int, [String])] = [
            (0, ["equipo", "cobertura", "evidencia", "cpu", "memoria", "costo", "fuentes direct"]),
            (1, ["aprendizaje", "demostración", "demostracion", "consejo", "corrección", "correccion"]),
            (2, ["meta", "rutina", "ensayo", "previsualizar", "sintético", "sintetico"]),
            (3, ["resultado", "prospectivo", "recuperar", "censurar", "medición", "medicion", "evaluar"]),
            (4, ["permiso", "revocar", "olvidar", "auditoría", "auditoria", "grant"])
        ]
        return entries.first(where: { _, words in
            words.contains(where: { $0.localizedCaseInsensitiveContains(query) || query.localizedCaseInsensitiveContains($0) })
        })?.0
    }
}

/// A functional, standalone macOS 13 command window. This AppKit-only target
/// exists for Command Line Tools hosts where SwiftUI macros/XCTest are missing.
/// It uses the SAME typed, authenticated, bounded Foundation broker client.
@main
struct AppKitCompanionMain {
    static func main() {
        if CommandLine.arguments.contains("--self-check") {
            // Does not start a GUI, broker, daemon or sensor. The absence of
            // the explicitly launched user broker is an expected state.
            precondition(AppKitSafeSearch.section(for: "recuperar") == 3)
            precondition(AppKitSafeSearch.section(for: "permiso") == 4)
            precondition(AppKitSafeSearch.section(for: "sudo ejecutar") == nil)
            precondition(AppKitSafeSearch.section(for: String(repeating: "a", count: 200)) == nil)
            do {
                let reply = try UnixBrokerTransport().exchange(
                    command: BrokerCommand("health"),
                    requestID: UInt64.random(in: 1...(UInt64.max - 3)))
                print("APOLLO APPKIT SELF-CHECK: broker responded \(reply["kind"]?.stringValue ?? "unknown")")
            } catch {
                print("APOLLO APPKIT SELF-CHECK: UI runnable; broker unavailable (\(error.localizedDescription))")
            }
            return
        }
        let application = NSApplication.shared
        let controller = AppKitCommandController()
        if CommandLine.arguments.contains("--window-check") {
            controller.checkWindowLayout()
            return
        }
        application.delegate = controller
        application.setActivationPolicy(.regular)
        application.run()
    }
}

@MainActor
final class AppKitCommandController: NSObject, NSApplicationDelegate, NSTextFieldDelegate, NSSearchFieldDelegate {
    private let client = CompanionClient()
    private var routineSession = RoutineSession()
    private var window: NSWindow!
    private var controls: NSStackView!
    private var output: NSTextView!
    private var connection: NSTextField!
    private var section: NSPopUpButton!
    private let search = NSSearchField()
    private let question = NSTextField()
    private var askButton: NSButton!
    private var busy = false
    private var buttons: [NSButton] = []
    private var responseGeneration = ResponseGeneration()
    private var sessionObservers: [NSObjectProtocol] = []
    private var prospectiveScope: AppKitProspectiveScope?
    private var prospectiveAttempt: ProspectiveTaskBinding?

    private let source = NSTextField(string: "manual")
    private let revision = NSTextField(string: "1")
    private let task = NSPopUpButton()
    private let context = NSPopUpButton()
    private let strategy = NSPopUpButton()
    private let exampleOrigin = NSPopUpButton()
    private let exampleFeedback = NSPopUpButton()
    private let correction = NSPopUpButton()
    private let learn = NSButton(checkboxWithTitle: "Aprender", target: nil, action: nil)
    private let recommend = NSButton(checkboxWithTitle: "Recomendar", target: nil, action: nil)
    private let eventID = NSTextField(string: "1")
    private let eventSequence = NSTextField(string: "1")
    private let trialID = NSTextField(string: "1")
    private let metric = NSPopUpButton()
    private let gain = NSTextField(string: "100")
    private let outcomeID = NSTextField(string: "1")
    private let episodeID = NSTextField(string: "1")
    private let outcomeSequence = NSTextField(string: "1")
    private let arm = NSPopUpButton()
    private let value = NSTextField(string: "1000")
    private let prospectiveValue = NSTextField(string: "1000")
    private let syntheticFixture = NSPopUpButton()
    private let syntheticBudget = NSTextField(string: "8")
    private let syntheticCancelBefore = NSPopUpButton()

    func applicationDidFinishLaunching(_ notification: Notification) {
        createWindow()
        let notifications = NSWorkspace.shared.notificationCenter
        for event in [NSWorkspace.sessionDidResignActiveNotification,
                      NSWorkspace.sessionDidBecomeActiveNotification] {
            sessionObservers.append(notifications.addObserver(
                forName: event, object: nil, queue: .main) { [weak self] _ in
                    Task { @MainActor in self?.consoleSessionChanged() }
                })
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        let notifications = NSWorkspace.shared.notificationCenter
        for observer in sessionObservers { notifications.removeObserver(observer) }
        sessionObservers.removeAll()
    }

    private func consoleSessionChanged() {
        responseGeneration.invalidate()
        routineSession.invalidate()
        invalidateProspective()
        learn.state = .off
        recommend.state = .off
        updateSyntheticReplayControl()
        connection.stringValue = "Sesión de consola cambiada · broker sin verificar"
        output.string = "Se descartaron los recibos, recomendaciones y borradores de la sesión anterior. Revalida permisos en el broker. La notificación no demuestra desbloqueo ni presencia humana."
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    fileprivate func checkWindowLayout() {
        createWindow(present: false)
        window.contentView?.layoutSubtreeIfNeeded()
        precondition(window.contentView?.subviews.isEmpty == false && !window.isVisible)
        precondition(buttons.first?.visibleRect.isEmpty == false,
                     "The first control must be visible inside its scroll view")
        print("APOLLO APPKIT WINDOW CHECK: layout constructed without displaying a window")
    }

    private func createWindow(present: Bool = true) {
        window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 910, height: 740),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.title = "Apollo Command Center · AppKit"
        window.minSize = NSSize(width: 650, height: 530)
        window.center()
        let root = NSStackView()
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = 12
        root.translatesAutoresizingMaskIntoConstraints = false
        guard let content = window.contentView else { return }
        content.addSubview(root)
        NSLayoutConstraint.activate([
            root.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 20),
            root.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -20),
            root.topAnchor.constraint(equalTo: content.topAnchor, constant: 20),
            root.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -20)
        ])

        let heading = NSTextField(labelWithString: "APOLLO  /  Command Center")
        heading.font = .systemFont(ofSize: 23, weight: .semibold)
        root.addArrangedSubview(heading)
        let subtitle = NSTextField(labelWithString:
            "App local del usuario · consulta y aprendizaje explícito · sin actuar sobre apps o root")
        subtitle.textColor = .secondaryLabelColor
        root.addArrangedSubview(subtitle)

        question.placeholderString = "¿Cuánto swap estoy usando?"
        question.setAccessibilityLabel("Pregunta para Apollo")
        question.target = self
        question.action = #selector(askQuestion(_:))
        askButton = NSButton(title: "Preguntar", target: self, action: #selector(askQuestion(_:)))
        let questionRow = NSStackView(views: [question, askButton])
        questionRow.orientation = .horizontal
        questionRow.alignment = .centerY
        questionRow.spacing = 8
        root.addArrangedSubview(questionRow)
        questionRow.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        window.initialFirstResponder = question

        section = NSPopUpButton()
        section.addItems(withTitles: [
            "Equipo y cobertura", "Aprendizaje y feedback", "Metas y ensayo",
            "Evaluación de resultados", "Permisos y olvido"
        ])
        section.target = self
        section.action = #selector(changeSection(_:))
        root.addArrangedSubview(row("Vista", section))

        search.placeholderString = "Buscar vista segura: cobertura, aprendizaje, prospectivo, permisos…"
        search.maximumRecents = 0
        search.target = self
        search.action = #selector(navigateSafeSearch(_:))
        search.delegate = self
        search.translatesAutoresizingMaskIntoConstraints = false
        root.addArrangedSubview(row("Buscar sin ejecutar", search))

        connection = NSTextField(labelWithString: "Broker: no consultado (la app no lo inicia)")
        connection.textColor = .secondaryLabelColor
        root.addArrangedSubview(connection)

        for (menu, names) in [
            (task, WorkTask.allCases.map(\.rawValue)),
            (context, WorkContext.allCases.map(\.rawValue)),
            (strategy, WorkStrategy.allCases.map(\.rawValue)),
            (exampleOrigin, ExampleOrigin.allCases.map(\.rawValue)),
            (exampleFeedback, ExampleFeedback.allCases.map(\.rawValue)),
            (correction, ["prefer", "avoid"]),
            (metric, OutcomeMetric.allCases.map(\.rawValue)),
            (arm, OutcomeArm.allCases.map(\.rawValue)),
            (syntheticFixture, SyntheticFixture.allCases.map(\.displayName))
        ] {
            menu.addItems(withTitles: names)
        }
        syntheticCancelBefore.addItem(withTitle: "No interrumpir")
        for index in 1...8 {
            syntheticCancelBefore.addItem(withTitle: "Antes del paso \(index)")
        }
        task.selectItem(withTitle: WorkTask.debug.rawValue)
        context.selectItem(withTitle: WorkContext.ambiguous.rawValue)
        task.target = self
        context.target = self
        task.action = #selector(routineScopeChanged(_:))
        context.action = #selector(routineScopeChanged(_:))
        routineSession.select(currentRoutineScope())
        strategy.selectItem(withTitle: WorkStrategy.gatherEvidence.rawValue)
        exampleOrigin.selectItem(withTitle: ExampleOrigin.userDemonstration.rawValue)
        exampleFeedback.selectItem(withTitle: ExampleFeedback.unknown.rawValue)
        metric.selectItem(withTitle: OutcomeMetric.durationMs.rawValue)
        source.placeholderString = "Fuente declarada, no sensor"
        source.delegate = self
        revision.delegate = self
        trialID.delegate = self

        let formScroller = NSScrollView()
        formScroller.hasVerticalScroller = true
        formScroller.drawsBackground = false
        formScroller.borderType = .bezelBorder
        formScroller.translatesAutoresizingMaskIntoConstraints = false
        formScroller.heightAnchor.constraint(greaterThanOrEqualToConstant: 120).isActive = true
        let preferredFormHeight = formScroller.heightAnchor.constraint(equalToConstant: 300)
        preferredFormHeight.priority = .defaultHigh
        preferredFormHeight.isActive = true
        let formDocument = AppKitFormDocument()
        formDocument.translatesAutoresizingMaskIntoConstraints = false
        let formStack = NSStackView()
        formStack.orientation = .vertical
        formStack.alignment = .leading
        formStack.spacing = 9
        formStack.translatesAutoresizingMaskIntoConstraints = false
        formDocument.addSubview(formStack)
        NSLayoutConstraint.activate([
            formStack.leadingAnchor.constraint(equalTo: formDocument.leadingAnchor, constant: 12),
            formStack.trailingAnchor.constraint(equalTo: formDocument.trailingAnchor, constant: -12),
            formStack.topAnchor.constraint(equalTo: formDocument.topAnchor, constant: 12),
            formStack.bottomAnchor.constraint(equalTo: formDocument.bottomAnchor, constant: -12)
        ])
        formScroller.documentView = formDocument
        let clip = formScroller.contentView
        NSLayoutConstraint.activate([
            formDocument.topAnchor.constraint(equalTo: clip.topAnchor),
            formDocument.leadingAnchor.constraint(equalTo: clip.leadingAnchor),
            formDocument.widthAnchor.constraint(equalTo: clip.widthAnchor)
        ])
        root.addArrangedSubview(formScroller)
        formScroller.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        controls = formStack
        changeSection(nil)

        let outputLabel = NSTextField(labelWithString: "Respuesta")
        outputLabel.font = .systemFont(ofSize: 13, weight: .semibold)
        root.addArrangedSubview(outputLabel)
        let responseScroller = NSScrollView()
        responseScroller.hasVerticalScroller = true
        responseScroller.hasHorizontalScroller = false
        responseScroller.borderType = .bezelBorder
        responseScroller.translatesAutoresizingMaskIntoConstraints = false
        output = NSTextView()
        output.isEditable = false
        output.isSelectable = true
        output.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
        output.textColor = .labelColor
        output.isHorizontallyResizable = false
        output.isVerticallyResizable = true
        output.textContainer?.widthTracksTextView = true
        output.string = "Sin respuesta recibida. El broker no se inicia automáticamente."
        responseScroller.documentView = output
        root.addArrangedSubview(responseScroller)
        NSLayoutConstraint.activate([
            responseScroller.widthAnchor.constraint(equalTo: root.widthAnchor),
            responseScroller.heightAnchor.constraint(greaterThanOrEqualToConstant: 110)
        ])
        if present {
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        }
    }

    private func row(_ title: String, _ control: NSView) -> NSStackView {
        let label = NSTextField(labelWithString: title)
        label.alignment = .right
        label.widthAnchor.constraint(equalToConstant: 160).isActive = true
        if let field = control as? NSTextField, field.isEditable {
            field.widthAnchor.constraint(equalToConstant: 220).isActive = true
        }
        if let menu = control as? NSPopUpButton {
            menu.widthAnchor.constraint(greaterThanOrEqualToConstant: 190).isActive = true
        }
        let container = NSStackView(views: [label, control])
        container.orientation = .horizontal
        container.spacing = 12
        container.alignment = .centerY
        return container
    }

    private func add(_ title: String, _ field: NSView) {
        controls.addArrangedSubview(row(title, field))
    }

    private func button(_ title: String, _ command: String) {
        let action = NSButton(title: title, target: self, action: #selector(runCommand(_:)))
        action.identifier = NSUserInterfaceItemIdentifier(command)
        action.bezelStyle = .rounded
        buttons.append(action)
        controls.addArrangedSubview(action)
    }

    private func hint(_ content: String) {
        let label = NSTextField(wrappingLabelWithString: content)
        label.textColor = .secondaryLabelColor
        label.font = .systemFont(ofSize: 12)
        label.maximumNumberOfLines = 3
        controls.addArrangedSubview(label)
    }

    @objc private func changeSection(_ sender: Any?) {
        guard controls != nil else { return }
        // Even changing pages destroys any volatile UI receipt. A later Finish
        // is possible only through an explicit broker Open read-back.
        responseGeneration.invalidate()
        invalidateProspective()
        // Source permissions are volatile request drafts, not live grants.
        // Never carry a checked source-specific intent into another screen.
        learn.state = .off
        recommend.state = .off
        if output != nil {
            output.string = "Se cambió de vista; los recibos volátiles de la pantalla anterior quedaron invalidados. La búsqueda nunca envía IPC ni ejecuta acciones."
        }
        for view in controls.arrangedSubviews {
            controls.removeArrangedSubview(view)
            view.removeFromSuperview()
        }
        buttons.removeAll()

        add("Fuente", source)
        add("Revisión", revision)
        add("Tarea", task)
        add("Contexto", context)

        switch section.indexOfSelectedItem {
        case 0:
            hint("Solo agregados de GetMetrics; procedencia y frescura se indican expresamente. Fuentes parciales no equivalen a verificadas. Los costos de Apollo no prueban beneficio causal ni autorizan acciones.")
            button("Consultar estado del equipo", "system-status")
            button("Consultar cobertura de sensores", "machine-coverage")
            button("Consultar evidencia y procedencia (solo lectura)", "machine-evidence")
            button("Salud del broker", "health")
        case 1:
            hint("Solo ejemplos que tú declares; no se observan teclas, apps o pantalla. Requiere grant Learn previo.")
            add("ID del ejemplo", eventID)
            add("Secuencia", eventSequence)
            add("Estrategia", strategy)
            add("Origen", exampleOrigin)
            add("Feedback", exampleFeedback)
            button("Registrar demostración voluntaria", "demonstrate")
            button("Ver imitación y alternativa", "advise")
            add("Corrección", correction)
            button("Corregir preferencia", "correct")
            button("Quitar corrección", "clear-correction")
        case 2:
            hint("Los planes son descripciones. Ensayar nunca abre archivos, compra, elimina ni ejecuta acciones.")
            hint("Cuando la previsualización devuelve un ID vigente, Ensayar lo envía junto con el contexto exacto. Sin él, el ensayo es implícito y no vinculado.")
            button("Previsualizar meta", "preview-goal")
            button("Previsualizar rutina", "preview-routine")
            button("Ensayar sin cambios", "rehearse-routine")
            hint("Reproducción ficticia cerrada: requiere borrador explícito y Recommend + Simulate para todas las fuentes/revisiones que respaldan los pasos. Nunca ejecuta acciones reales.")
            add("Escenario ficticio", syntheticFixture)
            add("Presupuesto (1–8)", syntheticBudget)
            add("Cancelación ficticia antes", syntheticCancelBefore)
            button("Reproducir ficción (sin acciones)", "replay-synthetic-routine")
        case 3:
            hint("Los ensayos y resultados declarados se guardan de forma privada, sobreviven al reinicio y se eliminan al olvidar. Los permisos no sobreviven: registrar requiere Learn y evaluar exige Recommend vigente de la misma fuente/revisión. Persistir no verifica el efecto ni causalidad.")
            add("ID de ensayo", trialID)
            add("Métrica", metric)
            add("Mejora mínima", gain)
            button("Registrar ensayo antes de medir", "register-trial")
            hint("Intento prospectivo voluntario. El broker fija START, brazo, cohorte y unidad INMUTABLE. START jamás ejecuta una tarea ni acredita independencia o efecto causal. Tras un timeout de START, usa RECUPERAR; no lo repitas.")
            button("Iniciar intento prospectivo (sin acción)", "start-prospective-task")
            button("Recuperar intento OPEN del broker (solo lectura)", "recover-prospective-task")
            add("Resultado (métrica del recibo)", prospectiveValue)
            button("Finalizar intento con medición declarada", "finish-prospective-task")
            button("Censurar intento sin resultado…", "censor-prospective-task")
            button("Evaluar cohorte prospectiva descriptiva", "evaluate-prospective-task")
            hint("El recibo actual se muestra abajo. El valor null CENSURA sin asignar cero; un resultado de 16 intentos completos es solo descriptivo. Learn para START/RECOVER/FINISH, Recommend para EVALUATE. Ni un click ni esta pantalla conceden Execute.")
            add("ID del resultado", outcomeID)
            add("ID del episodio", episodeID)
            add("Secuencia", outcomeSequence)
            add("Brazo", arm)
            add("Valor observado", value)
            button("Registrar resultado reportado", "record-outcome")
            button("Evaluar frente a baseline", "evaluate-outcome")
        default:
            hint("Los checks son opciones para la próxima solicitud, no permisos activos verificados. Learn y Recommend son independientes y arrancan apagados. Revocar no borra; olvidar sí.")
            add("Permiso de aprendizaje", learn)
            add("Permiso de consejo", recommend)
            button("Conceder permisos seleccionados", "grant-source")
            button("Revocar fuente", "revoke-source")
            hint("Permiso local de simulación ficticia (solo desarrollo). Requiere Recommend para la misma fuente y revisión. No implica identidad firmada ni presencia OS. Execute está deshabilitado.")
            button("Conceder Simulate a esta revisión", "grant-simulation")
            button("Revocar solo Simulate", "revoke-simulation")
            hint("Consultar Learn/Recommend/Simulate del ID y revisión indicados; estado al instante, sin revelar datos guardados. No autoriza Execute ni presencia OS.")
            button("Consultar permisos efectivos (solo lectura)", "source-authority-status")
            hint("Auditoría volátil de hasta 32 decisiones de este proceso; metadatos solamente. No acredita efectos, ejecución ni presencia humana.")
            button("Consultar auditoría local (solo lectura)", "operation-audit")
            hint("En modo firmado estricto, olvidar está denegado hasta contar con presencia OS y protección del almacenamiento. Este diálogo es una confirmación visual, no una prueba de identidad.")
            button("Olvidar esta fuente…", "forget-source")
            button("Olvidar todo…", "forget-all")
        }
        updateSyntheticReplayControl()
        updateProspectiveControls()
    }

    @objc private func navigateSafeSearch(_ sender: Any?) {
        guard let index = AppKitSafeSearch.section(for: search.stringValue) else {
            output.string = "No encontré esa vista. Para una consulta, usa el campo Pregunta para Apollo."
            return
        }
        section.selectItem(at: index)
        search.stringValue = ""
        changeSection(nil)
    }

    @objc private func askQuestion(_ sender: Any?) {
        guard !busy else { return }
        switch CompanionQuestion(question.stringValue) {
        case .swap:
            output.string = SwapReading.current()?.answer ?? SwapReading.unavailableAnswer
        case .status:
            runOperation("system-status", asQuestion: true)
        case .evidence:
            runOperation("machine-evidence", asQuestion: true)
        case nil:
            output.string = "No reconocí una sola consulta. Pregúntame por el swap, el estado de tu Mac o la evidencia de Apollo."
        }
    }

    private func currentTask() -> WorkTask {
        WorkTask(rawValue: task.titleOfSelectedItem ?? "") ?? .debug
    }
    private func currentContext() -> WorkContext {
        WorkContext(rawValue: context.titleOfSelectedItem ?? "") ?? .ambiguous
    }
    private func currentStrategy() -> WorkStrategy {
        WorkStrategy(rawValue: strategy.titleOfSelectedItem ?? "") ?? .gatherEvidence
    }

    private func currentRoutineScope() -> RoutineScope {
        RoutineScope(task: currentTask().rawValue, context: currentContext().rawValue)
    }

    @objc private func routineScopeChanged(_ sender: Any?) {
        if routineSession.select(currentRoutineScope()) {
            responseGeneration.invalidate()
            invalidateProspective()
            output.string = "Tarea o contexto cambiado: la previsualización anterior ya no puede vincularse al ensayo."
        }
        updateSyntheticReplayControl()
    }

    func controlTextDidChange(_ notification: Notification) {
        guard let changed = notification.object as? NSTextField,
              changed === source || changed === revision || changed === trialID || changed === search else { return }
        if changed === search {
            if search.stringValue.count > 96 {
                search.stringValue = String(search.stringValue.prefix(96))
            }
            return
        }
        responseGeneration.invalidate()
        routineSession.invalidate()
        invalidateProspective()
        if changed === source || changed === revision {
            // A prechecked draft for source A/revision X must not grant B/Y
            // after changing only its editable target fields.
            learn.state = .off
            recommend.state = .off
        }
        output.string = "Fuente, revisión o ensayo editado: se descartaron recibos y borradores anteriores. El cambio no concede permisos. Si START ya persistió, solo RECUPERAR puede leerlo."
        updateSyntheticReplayControl()
    }

    private func updateSyntheticReplayControl() {
        let scope = currentRoutineScope()
        let isBound = routineSession.binding?.isCurrent(
            scope: scope, now: DispatchTime.now().uptimeNanoseconds) == true
        for button in buttons where button.identifier?.rawValue == "replay-synthetic-routine" {
            button.isEnabled = isBound && !busy
        }
    }

    private func selectedProspectiveScope() throws -> AppKitProspectiveScope {
        AppKitProspectiveScope(
            trialID: try number(trialID, name: "trial_id"),
            sourceID: try sourceName(),
            revision: try number(revision, name: "revision"),
            task: currentTask(), context: currentContext()
        )
    }

    private func invalidateProspective() {
        prospectiveAttempt = nil
        prospectiveScope = nil
        updateProspectiveControls()
    }

    private func updateProspectiveControls() {
        let current = try? selectedProspectiveScope()
        let bindingIsCurrent = prospectiveAttempt != nil && prospectiveScope == current
        for button in buttons {
            switch button.identifier?.rawValue {
            case "start-prospective-task", "recover-prospective-task":
                button.isEnabled = !busy && !bindingIsCurrent && current != nil
            case "finish-prospective-task", "censor-prospective-task":
                button.isEnabled = !busy && bindingIsCurrent
            default: break
            }
        }
    }

    private func number(_ field: NSTextField, name: String) throws -> UInt64 {
        guard let parsed = UInt64(field.stringValue), parsed > 0 else {
            throw BrokerError.serverRejected("Campo \(name): debe ser entero positivo")
        }
        return parsed
    }

    private func double(_ field: NSTextField, name: String) throws -> Double {
        guard let parsed = Double(field.stringValue), parsed.isFinite, parsed >= 0 else {
            throw BrokerError.serverRejected("Campo \(name): debe ser finito y no negativo")
        }
        return parsed
    }

    private func sourceName() throws -> String {
        let name = source.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, name.utf8.count <= 64,
              name.utf8.allSatisfy({ byte in
                  (65...90).contains(byte) || (97...122).contains(byte)
                  || (48...57).contains(byte) || byte == 45 || byte == 95 || byte == 46
              }) else { throw BrokerError.serverRejected("ID de fuente inválido") }
        return name
    }

    private func command(_ operation: String) throws -> BrokerCommand {
        if operation == "machine-evidence" { return Commands.machineEvidence() }
        if operation == "operation-audit" { return Commands.operationAudit() }
        if ["health", "system-status", "machine-coverage", "forget-all"].contains(operation) {
            return .init(operation)
        }
        let sourceID = try sourceName()
        if operation == "revoke-simulation" { return Commands.revokeSimulation(source: sourceID) }
        if ["revoke-source", "forget-source"].contains(operation) {
            return Commands.source(operation, source: sourceID)
        }
        let sourceRevision = try number(revision, name: "revision")
        let workTask = currentTask()
        let workContext = currentContext()
        switch operation {
        case "grant-source":
            guard learn.state == .on || recommend.state == .on else {
                throw BrokerError.serverRejected("Elige Learn o Recommend explícitamente")
            }
            return Commands.grant(source: sourceID, revision: sourceRevision,
                                  learn: learn.state == .on, recommend: recommend.state == .on)
        case "grant-simulation":
            return Commands.grantSimulation(source: sourceID, revision: sourceRevision)
        case "source-authority-status":
            return Commands.sourceAuthorityStatus(source: sourceID, revision: sourceRevision)
        case "demonstrate":
            let demonstrated = BehaviorExample(
                eventID: try number(eventID, name: "event_id"),
                sourceID: sourceID, sourceRevision: sourceRevision,
                sequence: try number(eventSequence, name: "secuencia"),
                task: workTask, context: workContext,
                strategy: currentStrategy(),
                origin: ExampleOrigin(rawValue: exampleOrigin.titleOfSelectedItem ?? "") ?? .userDemonstration,
                feedback: ExampleFeedback(rawValue: exampleFeedback.titleOfSelectedItem ?? "") ?? .unknown
            )
            return Commands.demonstrate(demonstrated)
        case "rehearse-routine":
            return routineSession.rehearsalCommand(scope: currentRoutineScope())
        case "replay-synthetic-routine":
            let fixtureIndex = syntheticFixture.indexOfSelectedItem
            guard SyntheticFixture.allCases.indices.contains(fixtureIndex),
                  let budget = Int(syntheticBudget.stringValue),
                  let options = SyntheticReplayOptions(
                      fixture: SyntheticFixture.allCases[fixtureIndex],
                      budgetSteps: budget,
                      cancelBeforeStep: syntheticCancelBefore.indexOfSelectedItem == 0
                          ? nil : syntheticCancelBefore.indexOfSelectedItem
                  ),
                  let command = routineSession.syntheticReplayCommand(
                      scope: currentRoutineScope(), options: options
                  ) else {
                throw BrokerError.serverRejected(
                    "Para una reproducción ficticia debes previsualizar un borrador vigente y usar presupuesto/paso de cancelación entre 1 y 8"
                )
            }
            return command
        case "advise", "preview-goal", "preview-routine":
            return Commands.task(operation, task: workTask, context: workContext)
        case "correct", "clear-correction":
            let correctionValue = BehaviorCorrection(
                sourceID: sourceID, sourceRevision: sourceRevision,
                task: workTask, context: workContext, strategy: currentStrategy(),
                kind: correction.titleOfSelectedItem ?? "prefer")
            return Commands.correct(correctionValue, clear: operation == "clear-correction")
        case "register-trial":
            let selection = OutcomeMetric(rawValue: metric.titleOfSelectedItem ?? "") ?? .durationMs
            let minimumGain = try double(gain, name: "mejora mínima")
            guard minimumGain > 0 else { throw BrokerError.serverRejected("La mejora mínima debe ser positiva") }
            let contract = TrialContract(
                trialID: try number(trialID, name: "trial_id"),
                sourceID: sourceID, sourceRevision: sourceRevision,
                task: workTask, context: workContext,
                metric: selection, minimumPracticalGain: minimumGain,
                registeredAtNs: DispatchTime.now().uptimeNanoseconds)
            return Commands.registerTrial(contract)
        case "start-prospective-task":
            guard prospectiveAttempt == nil else {
                throw BrokerError.serverRejected("Ya existe un recibo abierto en esta UI; finaliza o censura primero")
            }
            let selected = try selectedProspectiveScope()
            return Commands.startProspectiveTask(
                trialID: selected.trialID, sourceID: selected.sourceID,
                sourceRevision: selected.revision)
        case "recover-prospective-task":
            guard prospectiveAttempt == nil else {
                throw BrokerError.serverRejected("El recibo OPEN actual ya está vinculado; no se requiere recuperarlo")
            }
            let selected = try selectedProspectiveScope()
            return Commands.recoverProspectiveTask(
                trialID: selected.trialID, sourceID: selected.sourceID,
                sourceRevision: selected.revision)
        case "finish-prospective-task", "censor-prospective-task":
            guard let binding = prospectiveAttempt,
                  prospectiveScope == (try? selectedProspectiveScope()),
                  binding.matches(trialID: try number(trialID, name: "trial_id"),
                                  sourceID: sourceID, sourceRevision: sourceRevision),
                  binding.matches(task: workTask, context: workContext)
            else {
                throw BrokerError.serverRejected("No hay recibo OPEN original para el alcance seleccionado; recupera desde el broker")
            }
            let reported: Double?
            if operation == "censor-prospective-task" {
                reported = nil
            } else {
                let amount = try double(prospectiveValue, name: "valor prospectivo")
                guard (binding.metric != .qualityPercent || amount <= 100),
                      (!(binding.metric == .errorCount || binding.metric == .interruptions)
                          || amount.rounded() == amount) else {
                    throw BrokerError.serverRejected("Medición no válida para la métrica inmutable \(binding.metric.rawValue) del broker")
                }
                reported = amount
            }
            guard let terminal = binding.terminalCommand(value: reported) else {
                throw BrokerError.serverRejected("Terminal prospectivo local inválido")
            }
            return terminal
        case "evaluate-prospective-task":
            return Commands.evaluateProspectiveTask(trialID: try number(trialID, name: "trial_id"))
        case "record-outcome":
            let measurement = try double(value, name: "valor")
            let selection = OutcomeMetric(rawValue: metric.titleOfSelectedItem ?? "") ?? .durationMs
            guard selection != .qualityPercent || measurement <= 100,
                  !(selection == .errorCount || selection == .interruptions) || measurement.rounded() == measurement
            else { throw BrokerError.serverRejected("Medición fuera del dominio de la métrica") }
            let outcome = TrialOutcome(
                outcomeID: try number(outcomeID, name: "outcome_id"),
                episodeID: try number(episodeID, name: "episode_id"),
                trialID: try number(trialID, name: "trial_id"),
                sourceID: sourceID, sourceRevision: sourceRevision,
                sequence: try number(outcomeSequence, name: "secuencia"),
                observedAtNs: DispatchTime.now().uptimeNanoseconds,
                task: workTask, context: workContext,
                arm: OutcomeArm(rawValue: arm.titleOfSelectedItem ?? "") ?? .manual,
                value: measurement)
            return Commands.recordOutcome(outcome)
        case "evaluate-outcome":
            return Commands.evaluateTrial(try number(trialID, name: "trial_id"))
        default:
            throw BrokerError.serverRejected("Comando no soportado")
        }
    }

    private func confirmDestructive(_ operation: String) -> Bool {
        if operation == "censor-prospective-task" {
            let alert = NSAlert()
            alert.alertStyle = .warning
            alert.messageText = "¿Censurar este intento SIN registrar un resultado?"
            alert.informativeText = "El broker consumirá irreversiblemente esta posición original con terminal censored y valor null. No se inventará un cero ni una tarea realizada."
            alert.addButton(withTitle: "Cancelar")
            alert.addButton(withTitle: "Censurar intento")
            return alert.runModal() == .alertSecondButtonReturn
        }
        guard operation == "forget-source" || operation == "forget-all" else { return true }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = operation == "forget-all"
            ? "¿Eliminar todos los ejemplos y correcciones locales?"
            : "¿Olvidar todos los ejemplos de \(source.stringValue)?"
        alert.informativeText = "Esto borra ejemplos, preferencias, contratos y resultados almacenados de las fuentes afectadas. No revierte acciones externas."
        alert.addButton(withTitle: "Cancelar")
        alert.addButton(withTitle: "Olvidar")
        return alert.runModal() == .alertSecondButtonReturn
    }

    @objc private func runCommand(_ sender: NSButton) {
        guard let operation = sender.identifier?.rawValue else { return }
        runOperation(operation)
    }

    private func runOperation(_ operation: String, asQuestion: Bool = false) {
        guard !busy, confirmDestructive(operation) else { return }
        do {
            // Snapshot the exact user-selected scope and original binding
            // BEFORE invalidating any potentially committed mutation.
            let selectedProspective = try? selectedProspectiveScope()
            let originalTerminal = ["finish-prospective-task", "censor-prospective-task"].contains(operation)
                ? prospectiveAttempt : nil
            let payload = try command(operation)
            let mutates = ["grant-source", "revoke-source", "grant-simulation", "revoke-simulation",
                           "demonstrate", "correct", "clear-correction", "forget-source", "forget-all",
                           "register-trial", "record-outcome", "start-prospective-task",
                           "finish-prospective-task", "censor-prospective-task"]
            if mutates.contains(operation) {
                // A timeout cannot prove that a mutation was not committed.
                responseGeneration.invalidate()
                routineSession.invalidate()
            }
            if mutates.contains(operation)
                || ["health", "system-status", "machine-coverage", "machine-evidence",
                    "source-authority-status", "operation-audit"].contains(operation) {
                // A new IPC HELLO cannot prove an earlier volatile grant or
                // pending UI binding survived. Explicit recovery is safe.
                invalidateProspective()
            }
            updateSyntheticReplayControl()
            if operation == "preview-routine" || operation == "rehearse-routine"
                || operation == "replay-synthetic-routine" {
                routineSession.select(currentRoutineScope())
            }
            let submittedScope = currentRoutineScope()
            let submittedGeneration = responseGeneration.value
            busy = true
            askButton.isEnabled = false
            for button in buttons { button.isEnabled = false }
            connection.stringValue = "Consultando broker · \(operation)"
            // Clear old personalized output immediately on forget, revoke or
            // correction so an obsolete suggestion is never displayed as active.
            if mutates.contains(operation) {
                output.string = "Actualizando autoridad y validez de recomendaciones y borradores…"
            } else if operation == "source-authority-status" {
                output.string = "Consultando permisos para la fuente y revisión seleccionadas…"
            } else if ["health", "system-status", "machine-coverage", "machine-evidence", "operation-audit"].contains(operation) {
                output.string = "Consultando el broker: recibo prospectivo anterior invalidado. Cualquier intento OPEN exige recuperar de nuevo el recibo original y sus permisos."
            }
            Task {
                defer {
                    busy = false
                    askButton.isEnabled = true
                    for button in buttons { button.isEnabled = true }
                    // A completed *unrelated* request must never re-enable
                    // synthetic replay without a current explicit draft.
                    updateSyntheticReplayControl()
                    updateProspectiveControls()
                }
                do {
                    let response = try await client.call(payload)
                    guard responseGeneration.accepts(submittedGeneration) else {
                        connection.stringValue = "La selección cambió durante la consulta; respuesta anterior descartada"
                        return
                    }
                    if operation == "start-prospective-task" || operation == "recover-prospective-task" {
                        guard let selected = selectedProspective,
                              selected == (try? selectedProspectiveScope()),
                              response["kind"]?.stringValue == (operation == "start-prospective-task"
                                  ? "prospective-task-started" : "prospective-task-recovered"),
                              let binding = ProspectiveTaskBinding(response),
                              binding.matches(trialID: selected.trialID,
                                              sourceID: selected.sourceID,
                                              sourceRevision: selected.revision),
                              binding.matches(task: selected.task, context: selected.context),
                              payload.fields["trial_id"]?.uintValue == selected.trialID,
                              payload.fields["source_id"]?.stringValue == selected.sourceID,
                              payload.fields["source_revision"]?.uintValue == selected.revision
                        else { throw BrokerError.malformedReply }
                        prospectiveScope = selected
                        prospectiveAttempt = binding
                        updateProspectiveControls()
                    }
                    if operation == "finish-prospective-task" || operation == "censor-prospective-task" {
                        guard let original = originalTerminal,
                              let submitted = payload.fields["reported_value"],
                              original.validatesTerminal(response, submittedValue: submitted),
                              payload.fields["attempt_id"]?.uintValue == original.attemptID,
                              payload.fields["trial_id"]?.uintValue == original.trialID,
                              payload.fields["issued_at_ns"]?.uintValue == original.issuedAtNs,
                              payload.fields["source_id"]?.stringValue == original.sourceID,
                              payload.fields["source_revision"]?.uintValue == original.sourceRevision
                        else { throw BrokerError.malformedReply }
                    }
                    if operation == "evaluate-prospective-task" {
                        guard let evaluation = ProspectiveTaskEvaluation(response),
                              let selected = selectedProspective,
                              selected == (try? selectedProspectiveScope()),
                              evaluation.matches(trialID: selected.trialID, sourceID: selected.sourceID,
                                                 sourceRevision: selected.revision,
                                                 task: selected.task, context: selected.context),
                              evaluation.trialID == payload.fields["trial_id"]?.uintValue
                        else { throw BrokerError.malformedReply }
                    }
                    if operation == "source-authority-status" {
                        guard SourceAuthoritySnapshot(response) != nil,
                              let sourceID = payload.fields["source_id"]?.stringValue,
                              let requestedRevision = payload.fields["source_revision"]?.uintValue
                        else { throw BrokerError.malformedReply }
                        // Query scope comes from the submitted command, not a
                        // broker-echoed source (which is intentionally absent).
                        connection.stringValue = "Última consulta de permisos válida · no garantiza vigencia posterior"
                        output.string = "SOLICITUD LOCAL: \(sourceID) · revisión \(requestedRevision)\n\n"
                            + ResponseSummary.lines(for: response).joined(separator: "\n")
                        return
                    }
                    if ["grant-source", "revoke-source", "forget-source", "forget-all"].contains(operation) {
                        // Checkboxes are request drafts, not a per-source grant
                        // query; clear them so they do not look like live state.
                        learn.state = .off
                        recommend.state = .off
                    }
                    if operation == "preview-routine" || operation == "rehearse-routine"
                        || operation == "replay-synthetic-routine" {
                        guard routineSession.selectedScope == submittedScope else {
                            output.string = "La selección cambió mientras se consultaba; descarta esta respuesta y previsualiza de nuevo."
                            return
                        }
                        if operation == "preview-routine" {
                            routineSession.acceptPreview(response, scope: submittedScope)
                            updateSyntheticReplayControl()
                        }
                    }
                    connection.stringValue = "Última respuesta válida: \(operation) · no prueba sesión actual"
                    let summary = ResponseSummary.lines(for: response).joined(separator: "\n")
                    output.string = asQuestion ? summary
                        : "COMANDO: \(operation)\n\n" + summary
                            + "\n\nRESPUESTA JSON DEL BROKER:\n" + response.prettyJSON
                    if (operation == "start-prospective-task" || operation == "recover-prospective-task"),
                       let binding = prospectiveAttempt {
                        output.string += "\n\nRECIBO ORIGINAL OPEN #\(binding.attemptID) | brazo \(binding.arm) | cohorte \(binding.cohort) | MÉTRICA FIJA \(binding.metric.rawValue). No es TaskId humano, grant ni permiso de ejecución."
                    }
                    if operation == "preview-routine", let binding = routineSession.binding {
                        output.string += "\n\nSiguiente ensayo: vinculado al borrador #\(binding.draftID), vigente hasta caducidad o mutación."
                    }
                } catch {
                    let selectionChanged = !responseGeneration.accepts(submittedGeneration)
                    responseGeneration.invalidate()
                    routineSession.invalidate()
                    invalidateProspective()
                    if let brokerError = error as? BrokerError {
                        switch brokerError {
                        case .serverRejected(let code) where code == "stale-routine-preview":
                            routineSession.invalidate()
                        case .unavailable, .disconnected, .timeout, .invalidSession,
                             .incompatibleVersion, .unsafeSocket, .permissionDenied:
                            routineSession.invalidate()
                        default: break
                        }
                    }
                    updateSyntheticReplayControl()
                    connection.stringValue = "Solicitud rechazada o sin sesión verificada"
                    learn.state = .off
                    recommend.state = .off
                    output.string = selectionChanged
                        ? "La selección cambió durante la solicitud. Se descartó el error del contexto anterior; consulta los permisos nuevamente."
                        : (asQuestion ? error.localizedDescription
                            : "SOLICITUD: \(operation)\n\n\(error.localizedDescription)")
                }
            }
        } catch {
            connection.stringValue = "Validación local: petición no enviada"
            output.string = error.localizedDescription
        }
    }
}
