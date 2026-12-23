// Independent AppKit observer. No permissions, screen capture, audio or input logging.
import AppKit
import Foundation

guard CommandLine.arguments.count == 3,
      let seconds = Double(CommandLine.arguments[1]), (5...120).contains(seconds),
      ["awake", "wake"].contains(CommandLine.arguments[2]) else { exit(64) }
let wakeTrial = CommandLine.arguments[2] == "wake"
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
final class Probe: NSView {
    var start: TimeInterval?
    var firstWakeDraw: Double?
    var wake: TimeInterval?
    var last: TimeInterval?
    var gaps: [Double] = []
    var wakeCount = 0
    var slept = false
    var invalid = false
    override func draw(_ dirtyRect: NSRect) {
        let t = ProcessInfo.processInfo.systemUptime
        (gaps.count.isMultiple(of: 2) ? NSColor.systemTeal : .systemBlue).setFill()
        bounds.fill()
        guard let start, t >= start, window?.occlusionState.contains(.visible) == true else { return }
        if firstWakeDraw == nil, let wake { firstWakeDraw = (t - wake) * 1000 }
        if let last, gaps.count < 20_000 { gaps.append((t - last) * 1000) }
        last = t
    }
}
let window = NSPanel(contentRect: NSRect(x: 32, y: 48, width: 100, height: 24),
                     styleMask: [.nonactivatingPanel, .titled], backing: .buffered, defer: false)
window.title = "Apollo probe"
window.level = .floating
window.hidesOnDeactivate = false
window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
window.ignoresMouseEvents = true
let view = Probe(frame: window.contentView!.bounds)
window.contentView = view
window.orderFrontRegardless()
let center = NSWorkspace.shared.notificationCenter
let clock = { ProcessInfo.processInfo.systemUptime }
let launched = clock()
if !wakeTrial { view.start = launched + 1 }
let sleepToken = center.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { _ in
    if !wakeTrial || view.wakeCount != 0 { view.invalid = true }
    view.slept = true
}
let wakeToken = center.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { _ in
    view.wakeCount += 1
    guard wakeTrial && view.slept && view.wakeCount == 1 else { view.invalid = true; return }
    let t = clock()
    view.wake = t
    view.start = t
    view.needsDisplay = true
}
let timer = Timer(timeInterval: 1.0 / 60, repeats: true) { _ in
    let now = clock()
    if view.invalid || (view.start.map { now - $0 >= seconds } ?? (now - launched > 180)) {
        let gaps = view.gaps.sorted()
        guard !view.invalid, gaps.count >= Int(seconds * 10),
              !wakeTrial || view.firstWakeDraw != nil else { exit(2) }
        let value: [String: Any] = [
            "draws": gaps.count + 1, "p99_draw_gap_ms": gaps[Int(ceil(0.99 * Double(gaps.count))) - 1],
            "max_draw_gap_ms": gaps.last!, "wake_notice_to_draw_ms": view.firstWakeDraw as Any,
            "audio_underruns": NSNull()
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: value) else { exit(2) }
        print(String(decoding: data, as: UTF8.self))
        exit(0)
    } else {
        view.needsDisplay = true
    }
}
RunLoop.main.add(timer, forMode: .common)
app.run()
center.removeObserver(sleepToken)
center.removeObserver(wakeToken)
