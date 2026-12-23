import AppKit
import SwiftUI

@main
struct ApolloCompanionApp: App {
    @NSApplicationDelegateAdaptor(CommandCenterDelegate.self) var delegate

    var body: some Scene {
        // The app only launches when the user opens it. It does not create an
        // NSStatusItem, background helper, hotkey monitor or second daemon.
        Settings {
            Text("Apollo Command Center")
                .font(.headline)
                .padding()
        }
    }
}

@MainActor
final class CommandCenterDelegate: NSObject, NSApplicationDelegate {
    private var panel: CommandPanel?
    private let model = CompanionViewModel()

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.regular)
        showCommandCenter()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        showCommandCenter()
        return true
    }

    private func showCommandCenter() {
        if panel == nil {
            let frame = NSRect(x: 0, y: 0, width: 930, height: 670)
            let window = CommandPanel(
                contentRect: frame,
                styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
                backing: .buffered,
                defer: false
            )
            window.title = "Apollo Command Center"
            window.titleVisibility = .visible
            window.minSize = NSSize(width: 640, height: 500)
            window.isReleasedWhenClosed = false
            window.collectionBehavior = [.fullScreenAuxiliary, .moveToActiveSpace]
            window.contentView = NSHostingView(rootView: CommandCenterView(model: model))
            window.center()
            panel = window
        }
        panel?.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }
}

final class CommandPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }

    override func cancelOperation(_ sender: Any?) {
        // Escape closes the surface; network completion does not authorize action.
        orderOut(nil)
    }
}
