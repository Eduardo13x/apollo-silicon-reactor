import AppKit
import Combine
import SwiftUI
import ApolloCompanionCore

private enum Screen: String, CaseIterable, Identifiable {
    case overview = "Equipo"
    case learning = "Aprendizaje"
    case routines = "Metas y rutinas"
    case experiment = "Resultados"
    case permissions = "Permisos y olvido"
    var id: String { rawValue }
    var symbol: String {
        switch self {
        case .overview: return "desktopcomputer"
        case .learning: return "brain.head.profile"
        case .routines: return "checklist"
        case .experiment: return "chart.xyaxis.line"
        case .permissions: return "lock.shield"
        }
    }
}

private struct SearchShortcut: Identifiable {
    let title: String
    let description: String
    let screen: Screen
    var id: String { title }
}

struct CommandCenterView: View {
    @ObservedObject var model: CompanionViewModel
    @State private var selection: Screen? = .overview
    @State private var sourceID = "manual"
    @State private var sourceRevision = 1
    @State private var eventID = 1
    @State private var eventSequence = 1
    @State private var task: WorkTask = .debug
    @State private var context: WorkContext = .ambiguous
    @State private var strategy: WorkStrategy = .gatherEvidence
    @State private var origin: ExampleOrigin = .userDemonstration
    @State private var feedback: ExampleFeedback = .unknown
    @State private var correctionKind = "prefer"
    @State private var learn = false
    @State private var recommend = false
    @State private var confirmForget = false
    @State private var confirmForgetAll = false
    @State private var trialID = 1
    @State private var metric: OutcomeMetric = .durationMs
    @State private var minimumPracticalGain = "100"
    @State private var outcomeID = 1
    @State private var episodeID = 1
    @State private var outcomeSequence = 1
    @State private var observedValue = "1000"
    @State private var prospectiveReportedValue = "1000"
    @State private var confirmProspectiveCensor = false
    @State private var arm: OutcomeArm = .manual
    @State private var syntheticFixture: SyntheticFixture = .nominal
    @State private var syntheticBudgetSteps = 8
    @State private var syntheticCancelBeforeStep = 0
    @State private var editorError: String?
    @State private var commandQuery = ""

    /// A strictly LOCAL Spotlight-like command locator. It selects native
    /// screens but never sends IPC, opens apps, captures content or executes.
    private var commandShortcuts: [SearchShortcut] {
        [
            SearchShortcut(title: "Cobertura y recursos Direct", description: "Datos verificados, faltantes y límites", screen: .overview),
            SearchShortcut(title: "Costo técnico de Apollo", description: "Telemetría de costo propio, no utilidad causal", screen: .overview),
            SearchShortcut(title: "Aprender de una demostración", description: "Registrar únicamente un ejemplo voluntario", screen: .learning),
            SearchShortcut(title: "Consultar consejo de una tarea", description: "Imitación como recomendación, sin Execute", screen: .learning),
            SearchShortcut(title: "Meta y preview de rutina", description: "Vista previa y ensayo sin acción", screen: .routines),
            SearchShortcut(title: "Iniciar intento prospectivo", description: "Reloj, brazo y cohorte fijados por el broker", screen: .experiment),
            SearchShortcut(title: "Evaluar resultado retenido", description: "Descriptivo, no control sin intervención", screen: .experiment),
            SearchShortcut(title: "Permisos revocables", description: "Learn, Recommend, Simulate; ningún Execute", screen: .permissions),
            SearchShortcut(title: "Olvidar fuente", description: "Retirar datos declarados con confirmación", screen: .permissions)
        ]
    }

    private var matchingShortcuts: [SearchShortcut] {
        let query = commandQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return [] }
        return commandShortcuts.filter {
            $0.title.localizedCaseInsensitiveContains(query)
                || $0.description.localizedCaseInsensitiveContains(query)
        }.prefix(5).map { $0 }
    }

    var body: some View {
        NavigationSplitView {
            List(selection: $selection) {
                ForEach(Screen.allCases) { page in
                    Label(page.rawValue, systemImage: page.symbol)
                        .tag(page)
                }
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 175, ideal: 200, max: 230)
        } detail: {
            VStack(spacing: 0) {
                header
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: 22) {
                        switch selection ?? .overview {
                        case .overview: overview
                        case .learning: learningPage
                        case .routines: routinesPage
                        case .experiment: experimentPage
                        case .permissions: permissionsPage
                        }
                    }
                    .padding(24)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .accessibilityIdentifier("command-center-content")
            }
        }
        .frame(minWidth: 640, minHeight: 500)
        .task { await model.refresh() }
        .onChange(of: selection) { _ in
            learn = false
            recommend = false
            model.screenChanged()
        }
        .onChange(of: task) { newValue in
            model.selectRoutineScope(task: newValue, context: context)
        }
        .onChange(of: context) { newValue in
            model.selectRoutineScope(task: task, context: newValue)
        }
        .onChange(of: sourceID) { _ in
            learn = false
            recommend = false
            model.sourceSelectionChanged()
        }
        .onChange(of: sourceRevision) { _ in
            learn = false
            recommend = false
            model.sourceSelectionChanged()
        }
        .onChange(of: trialID) { _ in
            model.selectProspectiveScope(trialID: UInt64(trialID), source: sourceID,
                                         revision: UInt64(sourceRevision), task: task, context: context)
        }
        .onChange(of: model.result(.permissions)) { receipt in
            if ["source-grant", "source-revoked"].contains(receipt?["kind"]?.stringValue ?? "") {
                // Draft checkboxes, never a live-authority display.
                learn = false
                recommend = false
            }
        }
        .onChange(of: model.result(.forget)) { receipt in
            if ["source-forgotten", "memory-forgotten"].contains(receipt?["kind"]?.stringValue ?? "") {
                learn = false
                recommend = false
            }
        }
        .onChange(of: model.connected) { connected in
            if !connected {
                learn = false
                recommend = false
            }
        }
        .onReceive(NSWorkspace.shared.notificationCenter.publisher(
            for: NSWorkspace.sessionDidResignActiveNotification)) { _ in
            model.consoleSessionChanged()
        }
        .onReceive(NSWorkspace.shared.notificationCenter.publisher(
            for: NSWorkspace.sessionDidBecomeActiveNotification)) { _ in
            model.consoleSessionChanged()
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 10) {
          HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text(selection?.rawValue ?? "Apollo")
                    .font(.title2.bold())
                Text("Local · lectura y aprendizaje explícito · sin automatización")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            if model.busy {
                ProgressView().controlSize(.small).accessibilityLabel("Consultando broker")
            }
            Label(model.connected ? "Última consulta válida" : "Sesión no verificada",
                  systemImage: model.connected ? "checkmark.circle" : "exclamationmark.circle")
                .font(.caption)
                .foregroundColor(model.connected ? .green : .secondary)
            Button {
                Task { await model.refresh() }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .help("Consultar nuevamente el broker local")
            .disabled(model.busy)
            .accessibilityIdentifier("refresh-broker")
          }
          TextField("Buscar acción segura, cobertura, meta o permiso…", text: $commandQuery)
              .textFieldStyle(.roundedBorder)
              .accessibilityIdentifier("command-center-search")
              .onSubmit {
                  if let first = matchingShortcuts.first {
                      selection = first.screen
                      commandQuery = ""
                  }
              }
              .onChange(of: commandQuery) { value in
                  if value.count > 96 { commandQuery = String(value.prefix(96)) }
              }
          if !matchingShortcuts.isEmpty {
              VStack(alignment: .leading, spacing: 4) {
                  ForEach(matchingShortcuts) { shortcut in
                      Button {
                          selection = shortcut.screen
                          commandQuery = ""
                      } label: {
                          HStack {
                              Text(shortcut.title).font(.callout.bold())
                              Spacer()
                              Text(shortcut.description).font(.caption).foregroundStyle(.secondary)
                          }
                      }
                      .buttonStyle(.plain)
                      .accessibilityIdentifier("shortcut-\(shortcut.screen.id)")
                  }
              }
              .padding(10)
              .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
          }
          if !commandQuery.isEmpty && matchingShortcuts.isEmpty {
              Text("Sin función local registrada. La búsqueda no recopila datos ni ejecuta comandos.")
                  .font(.caption).foregroundStyle(.secondary)
          }
        }
        .padding(.horizontal, 22)
        .padding(.vertical, 14)
        .background(.regularMaterial)
    }

    private var overview: some View {
        VStack(alignment: .leading, spacing: 18) {
            lead("Comprensión del equipo", subtitle: "Hechos observables desde el broker, sin pedir permisos de administrador.")
            resultCard("Estado técnico", result: model.result(.system))
            resultCard("Cobertura y ausencia de sensores", result: model.result(.coverage))
            Button("Consultar evidencia técnica agregada") {
                Task { await model.send(Commands.machineEvidence(), to: .evidence) }
            }
            .disabled(model.busy)
            .accessibilityIdentifier("read-machine-evidence")
            resultCard("Procedencia, cobertura y costo de Apollo", result: model.result(.evidence))
            resultCard("Salud del broker", result: model.result(.health))
            Text("Los agregados provienen de GetMetrics y pueden estar desactualizados o incompletos. Las fuentes parciales no están verificadas. El costo de Apollo es telemetría operativa; una estimación o simulación no demuestra beneficios ni autoriza acciones.")
                .font(.footnote)
                .foregroundStyle(.secondary)
            errorCard
        }
    }

    private var learningPage: some View {
        VStack(alignment: .leading, spacing: 18) {
            lead("Enseñar una estrategia", subtitle: "Registra únicamente los campos que tú declares. No observa ventanas, teclado, micrófono ni pantalla.")
            taskContextFields
            GroupBox("Demostración explícita") {
                VStack(alignment: .leading, spacing: 12) {
                    LabeledContent("Fuente autorizada") {
                        Text(sourceID).foregroundStyle(.secondary)
                    }
                    Stepper("ID del ejemplo: \(eventID)", value: $eventID, in: 1...Int.max)
                    Stepper("Secuencia de fuente: \(eventSequence)", value: $eventSequence, in: 1...Int.max)
                    Picker("Estrategia", selection: $strategy) {
                        ForEach(WorkStrategy.allCases) { Text($0.rawValue).tag($0) }
                    }
                    Picker("Origen", selection: $origin) {
                        ForEach(ExampleOrigin.allCases) { Text($0 == .apolloSuggested ? "Sugerido por Apollo (no preferencia espontánea)" : "Demostración voluntaria").tag($0) }
                    }
                    Picker("¿Te ayudó?", selection: $feedback) {
                        ForEach(ExampleFeedback.allCases) { Text($0.rawValue).tag($0) }
                    }
                    HStack {
                        Button("Registrar demostración") {
                            let example = BehaviorExample(
                                eventID: UInt64(eventID), sourceID: sourceID,
                                sourceRevision: UInt64(sourceRevision), sequence: UInt64(eventSequence),
                                task: task, context: context, strategy: strategy,
                                origin: origin, feedback: feedback)
                            Task { await model.send(Commands.demonstrate(example), to: .demonstration) }
                        }
                        .disabled(model.busy || sourceID.isEmpty)
                        .accessibilityIdentifier("submit-demonstration")
                        Text("Requiere grant Learn vigente. No se habilita automáticamente.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                .padding(10)
            }
            resultCard("Recibo del broker", result: model.result(.demonstration))
            GroupBox("Consejo, alternativa y evidencia") {
                VStack(alignment: .leading, spacing: 12) {
                    Button("Consultar imitación y alternativa") {
                        Task { await model.send(Commands.task("advise", task: task, context: context), to: .advice) }
                    }.disabled(model.busy)
                    Text("Las alternativas son hipótesis: la respuesta no demuestra ahorro ni autoriza ejecución.")
                        .font(.caption).foregroundStyle(.secondary)
                    resultCard("Recomendación con origen", result: model.result(.advice))
                }
                .padding(10)
            }
            GroupBox("Corregir lo aprendido") {
                VStack(alignment: .leading, spacing: 12) {
                    Picker("Corrección expresa", selection: $correctionKind) {
                        Text("Prefiero esta estrategia").tag("prefer")
                        Text("Evita esta estrategia").tag("avoid")
                    }
                    HStack {
                        Button("Aplicar corrección") { submitCorrection(clear: false) }
                        Button("Quitar corrección") { submitCorrection(clear: true) }
                    }
                    .disabled(model.busy || sourceID.isEmpty)
                    resultCard("Resultado de corrección", result: model.result(.correction))
                }
                .padding(10)
            }
            errorCard
        }
    }

    private var routinesPage: some View {
        VStack(alignment: .leading, spacing: 18) {
            lead("Metas y rutinas", subtitle: "Previsualización y ensayo sin efectos. Ejecutar permanece deshabilitado.")
            taskContextFields
            HStack {
                Button("Previsualizar meta") {
                    Task { await model.send(Commands.task("preview-goal", task: task, context: context), to: .goal) }
                }
                Button("Previsualizar rutina") {
                    Task { await model.previewRoutine(task: task, context: context) }
                }
                Button("Ensayar sin cambios") {
                    Task { await model.rehearseRoutine(task: task, context: context) }
                }
            }.disabled(model.busy)
            Text(model.activeDraftID.map { "El próximo ensayo se vinculará al borrador #\($0)." }
                 ?? "Sin borrador vigente: el ensayo utilizará la modalidad heredada implícita y sin vinculación.")
                .font(.caption).foregroundStyle(.secondary)
            resultCard("Meta / objetivo propuesto", result: model.result(.goal))
            resultCard("Pasos sugeridos (no ejecutados)", result: model.result(.routine))
            resultCard("Ensayo estructural — sin simulación del entorno", result: model.result(.rehearsal))
            Text("La comprobación estructural no simula el entorno, no mide efectos ni genera recibos reales o autoridad para actuar.")
                .font(.footnote).foregroundStyle(.secondary)
            GroupBox("Reproducción ficticia de una rutina") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Requiere Recommend y un permiso local Simulate por cada fuente y revisión que aporte evidencia al borrador. Solo escenarios sintéticos predefinidos en memoria; no representa aplicaciones, archivos ni hardware reales. Fallar, cancelar y completar son resultados hipotéticos.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Picker("Escenario", selection: $syntheticFixture) {
                        ForEach(SyntheticFixture.allCases) { scenario in
                            Text(scenario.displayName).tag(scenario)
                        }
                    }
                    Stepper("Máximo de pasos ficticios: \(syntheticBudgetSteps)",
                            value: $syntheticBudgetSteps, in: 1...8)
                    Picker("Inyectar cancelación sintética", selection: $syntheticCancelBeforeStep) {
                        Text("No interrumpir").tag(0)
                        ForEach(1...8, id: \.self) { step in
                            Text("Antes del paso \(step)").tag(step)
                        }
                    }
                    Button("Reproducir escenario sintético (sin acciones)") {
                        Task {
                            await model.replaySynthetic(
                                task: task, context: context, fixture: syntheticFixture,
                                budgetSteps: syntheticBudgetSteps,
                                cancelBeforeStep: syntheticCancelBeforeStep == 0 ? nil : syntheticCancelBeforeStep
                            )
                        }
                    }
                    .disabled(model.busy || model.activeDraftID == nil)
                    .accessibilityIdentifier("synthetic-replay")
                    if model.activeDraftID == nil {
                        Text("Requiere previsualizar primero un borrador explícito vigente; nunca crea una rutina implícita.")
                            .font(.caption).foregroundStyle(.orange)
                    }
                    resultCard("Traza ficticia por paso (no ejecución real)", result: model.result(.syntheticReplay))
                }
                .padding(10)
            }
            errorCard
        }
    }

    private var experimentPage: some View {
        VStack(alignment: .leading, spacing: 18) {
            lead("Evaluación de resultados", subtitle: "Solo mediciones introducidas por ti; compara trabajo manual y consejo. No hay captura ni cálculo causal automático.")
            Text("Los contratos y resultados declarados se conservan en almacenamiento privado del broker, incluso tras reiniciarlo, hasta olvidar la fuente o todo. Los permisos NO se restauran: requiere Learn vigente para registrar y Recommend vigente para evaluar esa misma fuente/revisión. Conservar una declaración no demuestra su efecto ni causalidad.")
                .font(.footnote).foregroundStyle(.orange)
            taskContextFields
            GroupBox("1. Predeclarar prueba y métrica") {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Elige la variable primaria y el efecto mínimo significativo antes de introducir resultados.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Stepper("ID de prueba: \(trialID)", value: $trialID, in: 1...Int.max)
                    Picker("Métrica", selection: $metric) {
                        ForEach(OutcomeMetric.allCases) { Text($0.rawValue).tag($0) }
                    }
                    LabeledContent("Dirección aceptada") {
                        Text(metric.direction).foregroundStyle(.secondary)
                    }
                    HStack {
                        Text("Mejora mínima (misma unidad)")
                        TextField("Cantidad positiva", text: $minimumPracticalGain)
                            .frame(width: 150).textFieldStyle(.roundedBorder)
                    }
                    Button("Registrar prueba antes de medir") {
                        guard let value = Double(minimumPracticalGain), value > 0, value.isFinite else {
                            editorError = "La mejora mínima debe ser positiva y finita."
                            return
                        }
                        editorError = nil
                        let trial = TrialContract(
                            trialID: UInt64(trialID), sourceID: sourceID, sourceRevision: UInt64(sourceRevision),
                            task: task, context: context, metric: metric, minimumPracticalGain: value,
                            registeredAtNs: DispatchTime.now().uptimeNanoseconds
                        )
                        Task { await model.send(Commands.registerTrial(trial), to: .trial) }
                    }.disabled(model.busy)
                    resultCard("Registro del ensayo", result: model.result(.trial))
                }.padding(10)
            }
            GroupBox("2. Intentos prospectivos con reloj y asignación del broker") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Primero registra la prueba y concede Learn para esta fuente. El broker asigna Manual / Con consejo y Exploración / Retenido ANTES del resultado. La persona debe realizar la actividad y reportar el resultado expresamente. Ni el intento ni la medición demuestran identidad independiente, una condición causal sin intervención o permiso para ejecutar.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Button("Iniciar intento voluntario (sin ejecución automática)") {
                        editorError = nil
                        Task {
                            await model.startProspectiveTask(
                                trialID: UInt64(trialID), source: sourceID,
                                revision: UInt64(sourceRevision), task: task, context: context)
                        }
                    }
                    .disabled(model.busy || sourceID.isEmpty || sourceID.utf8.count > 64
                              || model.prospectiveAttempt != nil)
                    .accessibilityIdentifier("prospective-start")
                    resultCard("Recibo de inicio original y cohorte preasignada", result: model.result(.prospectiveStart))
                    Button("Recuperar intento abierto desde el broker (solo lectura)") {
                        editorError = nil
                        Task {
                            await model.recoverProspectiveTask(
                                trialID: UInt64(trialID), source: sourceID,
                                revision: UInt64(sourceRevision), task: task, context: context)
                        }
                    }
                    .disabled(model.busy || model.prospectiveAttempt != nil
                              || sourceID.isEmpty || sourceID.utf8.count > 64)
                    .accessibilityIdentifier("prospective-recover")
                    resultCard("Recibo OPEN recuperado; requiere Learn vigente", result: model.result(.prospectiveRecovery))
                    Text("Úsalo solo si se perdió la respuesta al iniciar. Consulta el intento persistido actual; NO repite START, restaura permisos ni recupera intentos censurados.")
                        .font(.footnote).foregroundStyle(.secondary)
                    if let active = model.prospectiveAttempt,
                       active.matches(trialID: UInt64(trialID), sourceID: sourceID,
                                      sourceRevision: UInt64(sourceRevision)) {
                        Text("Intento #\(active.attemptID) · \(active.arm) · \(active.cohort) · MÉTRICA FIJA: \(active.metric.rawValue). Solo un recibo temporal; NO es identidad de tarea humana certificada.")
                            .font(.callout.bold())
                            .textSelection(.enabled)
                        HStack {
                            Text("Resultado declarado (\(active.metric.rawValue), según contrato persistido)")
                            TextField("Medición no negativa", text: $prospectiveReportedValue)
                                .textFieldStyle(.roundedBorder)
                                .frame(width: 150)
                        }
                        HStack {
                            Button("Cerrar intento con mi resultado") {
                                guard let value = Double(prospectiveReportedValue),
                                      value.isFinite, value >= 0,
                                      (active.metric != .qualityPercent || value <= 100),
                                      (active.metric != .errorCount && active.metric != .interruptions || value.rounded() == value)
                                else {
                                    editorError = "La medición debe ser finita, válida para la métrica y no negativa."
                                    return
                                }
                                editorError = nil
                                Task { await model.finishProspectiveTask(value: value) }
                            }
                            .accessibilityIdentifier("prospective-finish")
                            Button("Censurar intento, sin inventar resultado", role: .destructive) {
                                confirmProspectiveCensor = true
                            }
                            .confirmationDialog("¿Cerrar este intento SIN asignarle un resultado favorable?", isPresented: $confirmProspectiveCensor) {
                                Button("Censurar el intento", role: .destructive) {
                                    Task { await model.finishProspectiveTask(value: nil) }
                                }
                            }
                            .accessibilityIdentifier("prospective-censor")
                        }
                        .disabled(model.busy)
                    } else {
                        Text("Ningún intento vigente vinculado a esta selección; la app no puede suponer que un registro anterior sigue autorizado.")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                    resultCard("Cierre o censura original", result: model.result(.prospectiveTerminal))
                    Button("Evaluar cohorte prospectiva (solo lectura)") {
                        model.selectProspectiveScope(trialID: UInt64(trialID), source: sourceID,
                                                    revision: UInt64(sourceRevision), task: task, context: context)
                        Task { await model.send(Commands.evaluateProspectiveTask(trialID: UInt64(trialID)),
                                                to: .prospectiveEvaluation) }
                    }
                    .disabled(model.busy || sourceID.isEmpty)
                    .accessibilityIdentifier("prospective-evaluate")
                    resultCard("Exploración/retención, censura y comparación descriptiva", result: model.result(.prospectiveEvaluation))
                    Text("Un brazo manual autorreportado NO demuestra un control causal sin Apollo. Los 16 intentos deben tener terminal completo para permitir una diferencia descriptiva, nunca una atribución causal o autorización Core.")
                        .font(.footnote).foregroundStyle(.orange)
                }.padding(10)
            }
            GroupBox("3. Registrar un resultado histórico declarado (no prospectivo)") {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Registra una medición real posterior a la prueba. El broker no toma un ensayo simulado como observación.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Stepper("ID del resultado: \(outcomeID)", value: $outcomeID, in: 1...Int.max)
                    Stepper("ID del episodio: \(episodeID)", value: $episodeID, in: 1...Int.max)
                    Stepper("Secuencia: \(outcomeSequence)", value: $outcomeSequence, in: 1...Int.max)
                    Picker("Brazo de comparación", selection: $arm) {
                        Text("Realizado manualmente").tag(OutcomeArm.manual)
                        Text("Solo con consejo de Apollo").tag(OutcomeArm.advisory)
                    }
                    HStack {
                        Text("Medición realizada (\(metric.rawValue))")
                        TextField("Valor real", text: $observedValue)
                            .frame(width: 150).textFieldStyle(.roundedBorder)
                    }
                    Button("Registrar resultado") {
                        guard let value = Double(observedValue), value >= 0, value.isFinite else {
                            editorError = "El valor observado debe ser no negativo y finito."
                            return
                        }
                        editorError = nil
                        let outcome = TrialOutcome(
                            outcomeID: UInt64(outcomeID), episodeID: UInt64(episodeID),
                            trialID: UInt64(trialID), sourceID: sourceID,
                            sourceRevision: UInt64(sourceRevision), sequence: UInt64(outcomeSequence),
                            observedAtNs: DispatchTime.now().uptimeNanoseconds,
                            task: task, context: context, arm: arm, value: value
                        )
                        Task { await model.send(Commands.recordOutcome(outcome), to: .outcome) }
                    }.disabled(model.busy)
                    resultCard("Recibo del resultado", result: model.result(.outcome))
                }.padding(10)
            }
            GroupBox("4. Evaluar resultados históricos sin atribuir causalidad") {
                VStack(alignment: .leading, spacing: 12) {
                    Stepper("ID de prueba: \(trialID)", value: $trialID, in: 1...Int.max)
                    Button("Evaluar resultados declarados") {
                        Task { await model.send(Commands.evaluateTrial(UInt64(trialID)), to: .evaluation) }
                    }.disabled(model.busy)
                    resultCard("Baseline, soporte, incertidumbre y daño potencial", result: model.result(.evaluation))
                }.padding(10)
            }
            if let editorError {
                Text(editorError).foregroundStyle(.red).font(.footnote)
            }
            errorCard
        }
    }

    private var permissionsPage: some View {
        VStack(alignment: .leading, spacing: 18) {
            lead("Permisos locales", subtitle: "Learn, Recommend y Simulate son autorizaciones distintas. Se pierden al reiniciar el broker.")
            GroupBox("Fuente declarada") {
                VStack(alignment: .leading, spacing: 12) {
                    TextField("ID de fuente", text: $sourceID)
                        .textFieldStyle(.roundedBorder)
                        .accessibilityIdentifier("source-id")
                    Stepper("Revisión de fuente: \(sourceRevision)", value: $sourceRevision, in: 1...Int.max)
                    Toggle("Solicitar permiso para aprender ejemplos voluntarios", isOn: $learn)
                    Toggle("Solicitar permiso para recomendar usando esta fuente", isOn: $recommend)
                    Text("Son opciones para una petición nueva, no el estado real de permisos. Un recibo confirma la decisión de esa solicitud; el permiso puede haber caducado o haberse revocado por cambio de sesión.")
                        .font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button("Conceder permisos seleccionados") {
                            Task {
                                await model.send(
                                    Commands.grant(source: sourceID, revision: UInt64(sourceRevision), learn: learn, recommend: recommend),
                                    to: .permissions
                                )
                            }
                        }
                        .disabled(model.busy || sourceID.isEmpty || sourceID.utf8.count > 64 || (!learn && !recommend))
                        .accessibilityIdentifier("grant-source")
                        Button("Revocar esta fuente") {
                            Task { await model.send(Commands.source("revoke-source", source: sourceID), to: .permissions) }
                        }.disabled(model.busy || sourceID.isEmpty)
                    }
                    resultCard("Recibo de permiso", result: model.result(.permissions))
                }
                .padding(10)
            }
            GroupBox("Simulate · reproducción ficticia") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Permiso local de simulación ficticia (solo desarrollo). Requiere Recommend vigente para exactamente esta fuente y revisión. No comprueba identidad firmada, presencia del usuario ni consentimiento del sistema operativo. No habilita Execute.")
                        .font(.footnote).foregroundStyle(.secondary)
                    HStack {
                        Button("Conceder Simulate para esta revisión") {
                            Task {
                                await model.send(
                                    Commands.grantSimulation(source: sourceID, revision: UInt64(sourceRevision)),
                                    to: .simulationPermission)
                            }
                        }
                        .disabled(model.busy || sourceID.isEmpty || sourceID.utf8.count > 64)
                        .accessibilityIdentifier("grant-simulation")
                        Button("Revocar Simulate") {
                            Task {
                                await model.send(Commands.revokeSimulation(source: sourceID),
                                                 to: .simulationPermission)
                            }
                        }
                        .disabled(model.busy || sourceID.isEmpty)
                        .accessibilityIdentifier("revoke-simulation")
                    }
                    Text("Estas opciones envían solicitudes al broker; los recibos son históricos, no prueban autoridad vigente. Revocar Simulate conserva Learn/Recommend, pero invalida los borradores vinculados.")
                        .font(.caption).foregroundStyle(.secondary)
                    Label("Execute deshabilitado · ninguna acción real", systemImage: "hand.raised")
                        .font(.callout).foregroundStyle(.secondary)
                    resultCard("Decisión de Simulate y recibo", result: model.result(.simulationPermission))
                }.padding(10)
            }
            GroupBox("Consultar permisos efectivos · solo lectura") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Consulta los permisos volátiles Learn, Recommend y Simulate para exactamente el ID y revisión indicados arriba. Un resultado describe el instante de consulta; no acredita autoridad futura ni descubre si hay datos guardados.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Button("Consultar permisos de esta fuente y revisión") {
                        Task {
                            await model.querySourceAuthority(source: sourceID,
                                                            revision: UInt64(sourceRevision))
                        }
                    }
                    .disabled(model.busy || sourceID.isEmpty || sourceID.utf8.count > 64)
                    .accessibilityIdentifier("source-authority-status")
                    if let result = model.result(.authorityStatus),
                       let scope = model.authorityScope,
                       SourceAuthoritySnapshot(result) != nil {
                        Text("Solicitud comprobada: \(scope.source) · revisión \(scope.revision)")
                            .font(.callout.bold())
                            .textSelection(.enabled)
                        ForEach(Array(ResponseSummary.lines(for: result).enumerated()), id: \.offset) { entry in
                            Text(entry.element).font(.callout).textSelection(.enabled)
                        }
                    } else {
                        Text("Sin consulta vigente para la selección. Se descartarán resultados tras cambiar fuente, revisión, contexto o sesión.")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                }.padding(10)
            }
            GroupBox("Auditoría de operaciones del broker · solo lectura") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Últimas 32 decisiones como máximo, solo metadatos de esta instancia. El historial es volátil: desaparece al reiniciar y no es una prueba de presencia, ejecución ni efecto real.")
                        .font(.footnote).foregroundStyle(.secondary)
                    Button("Consultar auditoría local") {
                        Task { await model.send(Commands.operationAudit(), to: .operationAudit) }
                    }
                    .disabled(model.busy)
                    .accessibilityIdentifier("operation-audit")
                    resultCard("Decisiones registradas en memoria", result: model.result(.operationAudit))
                }.padding(10)
            }
            GroupBox("Olvidar no es deshacer") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Revocar impide nuevos usos de la fuente, pero conserva su historial privado. Olvidar borra ejemplos, correcciones, contratos de ensayo y resultados relacionados. En un broker con identidad firmada estricta, olvidar queda denegado hasta disponer de presencia OS y protección del almacenamiento. La confirmación visual no es una autorización de seguridad.")
                        .font(.footnote).foregroundStyle(.secondary)
                    HStack {
                        Button("Olvidar esta fuente", role: .destructive) { confirmForget = true }
                            .confirmationDialog("¿Olvidar todos los datos derivados de \(sourceID)?", isPresented: $confirmForget) {
                                Button("Olvidar fuente", role: .destructive) {
                                    Task { await model.send(Commands.source("forget-source", source: sourceID), to: .forget) }
                                }
                            }
                        Button("Olvidar todas mis fuentes", role: .destructive) { confirmForgetAll = true }
                            .confirmationDialog("¿Eliminar todas las fuentes del modelo local?", isPresented: $confirmForgetAll) {
                                Button("Olvidar todo", role: .destructive) {
                                    Task { await model.send(.init("forget-all"), to: .forget) }
                                }
                            }
                    }
                    .disabled(model.busy)
                    resultCard("Resultado de olvido", result: model.result(.forget))
                }
                .padding(10)
            }
            errorCard
        }
    }

    private var taskContextFields: some View {
        HStack(spacing: 18) {
            Picker("Tarea", selection: $task) {
                ForEach(WorkTask.allCases) { Text($0.rawValue).tag($0) }
            }.frame(maxWidth: 300)
            Picker("Contexto", selection: $context) {
                ForEach(WorkContext.allCases) { Text($0.rawValue).tag($0) }
            }.frame(maxWidth: 300)
        }
    }

    private func submitCorrection(clear: Bool) {
        let correction = BehaviorCorrection(
            sourceID: sourceID, sourceRevision: UInt64(sourceRevision),
            task: task, context: context, strategy: strategy, kind: correctionKind
        )
        Task { await model.send(Commands.correct(correction, clear: clear), to: .correction) }
    }

    private func lead(_ title: String, subtitle: String) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(title).font(.title3.bold())
            Text(subtitle).font(.subheadline).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func resultCard(_ title: String, result: JSONValue?) -> some View {
        GroupBox(title) {
            VStack(alignment: .leading, spacing: 8) {
                if let result {
                    if !model.connected {
                        Text("Última respuesta recibida; puede estar obsoleta porque el broker está desconectado.")
                            .font(.caption).foregroundStyle(.orange)
                    }
                    ForEach(Array(ResponseSummary.lines(for: result).enumerated()), id: \.offset) { entry in
                        Text(entry.element).font(.callout).textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    DisclosureGroup("Ver JSON exacto del broker") {
                        Text(result.prettyJSON)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                } else {
                    Text("Sin evidencia recibida. Consulta el broker; no se inventan datos.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder private var errorCard: some View {
        if let error = model.lastError {
            Label(error, systemImage: "exclamationmark.triangle")
                .foregroundStyle(.orange)
                .fixedSize(horizontal: false, vertical: true)
                .padding()
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color.secondary.opacity(0.10), in: RoundedRectangle(cornerRadius: 12))
                .accessibilityIdentifier("broker-error")
        }
    }
}
