import AppKit
import Darwin
import Metal
import QuartzCore

struct Request: Decodable {
    let plan: [[String]]
    let frames: Int
    let deep_trace: Bool?
    let timer_wakeup: Bool?
}

struct TimerWakeup: Encodable, Sendable {
    let armed_ns: UInt64
    let deadline_ns: UInt64
    let fired_ns: UInt64
}

struct NativeTiming: Encodable, Sendable {
    let worker_started_at: Double
    let work_started_at: Double
    let work_finished_at: Double
    let encode_started_at: Double
    let submit_started_at: Double
    let thread_cpu_ms: Double
    let thread_priority: Int32
    let gpu_ms: Double?
    let timer_wakeup: TimerWakeup?
}

struct Frame: Encodable, Sendable {
    let id: Int
    let decision_id: Int?
    let pair: Int
    let arm: String
    let frame: Int
    let actual_qos: String?
    let checksum: UInt64?
    let requested_at: Double
    let presented_at: Double?
    let latency_ms: Double?
    let failure: String?
    var native_timing: NativeTiming? = nil
}

struct ArmReceipt: Encodable {
    let decision_id: Int
    let pair: Int
    let arm: String
    let before: Int32
    let enter: Int32?
    let restore: Int32
}

struct Capture: Encodable {
    var complete = false
    var rows: [Frame] = []
    var warmup_drops = 0
    var arm_receipts: [ArmReceipt] = []
    var failure: String?
}

// All reads and writes of the result are serialized by lock.
final class FrameResult: @unchecked Sendable {
    let ready = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var value: Frame?

    func set(_ frame: Frame) {
        lock.lock()
        defer { lock.unlock() }
        guard value == nil else { return }
        value = frame
        ready.signal()
    }

    func get() -> Frame? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

func finish(_ result: Capture) -> Never {
    if let data = try? JSONEncoder().encode(result) {
        FileHandle.standardOutput.write(data)
    }
    exit(0)
}

func fail(_ reason: String) -> Never {
    finish(Capture(failure: reason))
}

func measuredQos() -> String {
    switch qos_class_self() {
    case QOS_CLASS_DEFAULT: return "default"
    case QOS_CLASS_USER_INITIATED: return "user-initiated"
    default: return "unexpected"
    }
}

func currentThreadPriority() -> Int32? {
    var tid: UInt64 = 0
    guard pthread_threadid_np(nil, &tid) == 0 else { return nil }
    var info = proc_threadinfo()
    let size = Int32(MemoryLayout<proc_threadinfo>.size)
    guard proc_pidinfo(getpid(), PROC_PIDTHREADID64INFO, tid, &info, size) == size else { return nil }
    return info.pth_curpri
}

guard getuid() != 0 else { fail("non-root-only") }
guard let request = try? JSONDecoder().decode(
    Request.self, from: FileHandle.standardInput.readDataToEndOfFile()
), request.plan.count == 12, request.frames == 6,
      request.plan.allSatisfy({ $0.sorted() == ["control", "treatment"] })
else { fail("invalid-plan") }

typealias NativeQoS = @convention(c) (Int32) -> Int32
let nativeQoS: NativeQoS?
switch CommandLine.arguments.count {
case 1:
    nativeQoS = nil
case 2:
    guard let library = dlopen(CommandLine.arguments[1], RTLD_NOW | RTLD_LOCAL),
          let symbol = dlsym(library, "apollo_presentation_qos")
    else { fail("apollo-actuator-load-failed") }
    nativeQoS = unsafeBitCast(symbol, to: NativeQoS.self)
default:
    fail("invalid-arguments")
}
if let nativeQoS, nativeQoS(0) != 0 { fail("native-baseline-unverified") }

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
guard let screen = NSScreen.main, let device = MTLCreateSystemDefaultDevice(),
      let commandQueue = device.makeCommandQueue()
else { fail("no-display-or-metal") }

let visible = screen.visibleFrame
let rect = NSRect(x: visible.maxX - 268, y: visible.minY + 20, width: 248, height: 124)
let window = NSWindow(
    contentRect: rect, styleMask: [.borderless], backing: .buffered, defer: false
)
window.ignoresMouseEvents = true
window.level = .floating
window.collectionBehavior = [.transient, .ignoresCycle]
let layer = CAMetalLayer()
layer.device = device
layer.pixelFormat = .bgra8Unorm
layer.framebufferOnly = true
layer.presentsWithTransaction = false
layer.drawableSize = CGSize(width: 248, height: 124)
window.contentView?.wantsLayer = true
window.contentView?.layer = layer
window.orderFrontRegardless()

let control = DispatchQueue(label: "apollo.trial.control", qos: .default)
let treatment = DispatchQueue(label: "apollo.trial.treatment", qos: .userInitiated)
let initialThermal = ProcessInfo.processInfo.thermalState
guard initialThermal == .nominal || initialThermal == .fair else { fail("thermal-guard") }

func sample(id: Int, pair: Int, arm: String, frame: Int, decision: Int? = nil) -> Frame {
    let result = FrameResult()
    let started = CACurrentMediaTime()
    let useDispatchTreatment = nativeQoS == nil && arm == "treatment"
    let queue = useDispatchTreatment ? treatment : control
    let qos: DispatchQoS = useDispatchTreatment ? .userInitiated : .default
    let work: @Sendable (TimerWakeup?) -> Void = { timerWakeup in
        let trace = request.deep_trace == true && decision != nil
        let workerStarted = trace ? CACurrentMediaTime() : 0
        let actual = measuredQos()
        let expected = useDispatchTreatment ? "user-initiated" : "default"
        let policy = nativeQoS?(decision != nil && arm == "treatment" ? 3 : 0) ?? 0
        guard actual == expected, policy == 0 else {
            result.set(Frame(id: id, decision_id: decision, pair: pair, arm: arm, frame: frame,
                             actual_qos: actual, checksum: nil,
                             requested_at: started, presented_at: nil, latency_ms: nil,
                             failure: policy == 0 ? "qos-readback-mismatch" : "native-readback:\(policy)"))
            return
        }

        // The checksum is visible in the rendered color so this work cannot
        // be elided. Both arms do exactly the same work for a frame index.
        let priority = trace ? currentThreadPriority() : nil
        let workStarted = trace ? CACurrentMediaTime() : 0
        let cpuStart = trace ? clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) : 0
        var state = UInt64(frame + 1)
        for step in 0..<700_000 {
            state = (state ^ UInt64(step)) &* 6364136223846793005 &+ 1
        }
        let cpuEnd = trace ? clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) : 0
        let workFinished = trace ? CACurrentMediaTime() : 0
        let checksum = state
        DispatchQueue.main.async {
            let encodeStarted = trace ? CACurrentMediaTime() : 0
            @Sendable func complete(
                _ failure: String?, _ time: Double? = nil, _ timing: NativeTiming? = nil
            ) {
                result.set(Frame(id: id, decision_id: decision, pair: pair, arm: arm, frame: frame,
                                 actual_qos: actual, checksum: checksum,
                                 requested_at: started, presented_at: time,
                                 latency_ms: time.map { ($0 - started) * 1000.0 },
                                 failure: failure, native_timing: timing))
            }
            if trace && (priority == nil || cpuStart == 0 || cpuEnd < cpuStart) {
                complete("native-thread-telemetry-unavailable")
                return
            }
            guard ProcessInfo.processInfo.thermalState == initialThermal else {
                complete("thermal-state-changed")
                return
            }
            guard window.isVisible, window.occlusionState.contains(.visible) else {
                complete("test-window-not-visible")
                return
            }
            guard let drawable = layer.nextDrawable(), let command = commandQueue.makeCommandBuffer()
            else {
                complete("drawable-unavailable")
                return
            }
            let pass = MTLRenderPassDescriptor()
            let color = pass.colorAttachments[0]!
            color.texture = drawable.texture
            color.loadAction = .clear
            color.storeAction = .store
            let tint = Double(checksum & 255) / 255.0
            color.clearColor = MTLClearColorMake(tint, 0.3, 1.0 - tint, 1.0)
            guard let encoder = command.makeRenderCommandEncoder(descriptor: pass) else {
                complete("render-encoder-unavailable")
                return
            }
            encoder.endEncoding()
            let submitStarted = trace ? CACurrentMediaTime() : 0
            drawable.addPresentedHandler { presented in
                let time = presented.presentedTime
                let latency = (time - started) * 1000.0
                if time > 0, latency.isFinite, latency > 0, latency <= 1500 {
                    let timing = priority.map { threadPriority in
                        let gpuStart = command.gpuStartTime
                        let gpuEnd = command.gpuEndTime
                        let gpuMs = (gpuEnd - gpuStart) * 1000
                        return NativeTiming(
                            worker_started_at: workerStarted, work_started_at: workStarted,
                            work_finished_at: workFinished, encode_started_at: encodeStarted,
                            submit_started_at: submitStarted,
                            thread_cpu_ms: Double(cpuEnd - cpuStart) / 1_000_000,
                            thread_priority: threadPriority,
                            gpu_ms: gpuStart > 0 && gpuMs.isFinite && gpuMs > 0 ? gpuMs : nil,
                            timer_wakeup: timerWakeup
                        )
                    }
                    complete(nil, time, timing)
                } else {
                    complete("not-presented")
                }
            }
            command.addCompletedHandler { buffer in
                if buffer.status == .error { complete("metal-command-failed") }
            }
            command.present(drawable)
            command.commit()
        }
    }
    if request.timer_wakeup == true && decision != nil {
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let armed = DispatchTime.now().uptimeNanoseconds
        let deadline = armed + 8_000_000
        timer.schedule(deadline: DispatchTime(uptimeNanoseconds: deadline), leeway: .milliseconds(2))
        timer.setEventHandler(qos: qos, flags: .enforceQoS) {
            let fired = DispatchTime.now().uptimeNanoseconds
            timer.cancel()
            work(TimerWakeup(armed_ns: armed, deadline_ns: deadline, fired_ns: fired))
        }
        timer.activate()
    } else {
        queue.async(qos: qos, flags: .enforceQoS) { work(nil) }
    }
    if result.ready.wait(timeout: .now() + .milliseconds(1600)) == .success,
       let observed = result.get() {
        return observed
    }
    return Frame(id: id, decision_id: decision, pair: pair, arm: arm, frame: frame, actual_qos: nil,
                 checksum: nil, requested_at: started, presented_at: nil,
                 latency_ms: nil, failure: "presentation-timeout")
}

DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + .seconds(1)) {
    var capture = Capture()
    for arm in ["control", "treatment"] {
        var warmup = sample(id: 0, pair: -1, arm: arm, frame: 0)
        // A startup drawable can be discarded by the compositor. Warmup is
        // not an analyzed arm; never retry or replace an analyzed frame.
        for _ in 0..<2 where warmup.failure == "not-presented" {
            capture.warmup_drops += 1
            Thread.sleep(forTimeInterval: 0.3)
            warmup = sample(id: 0, pair: -1, arm: arm, frame: 0)
        }
        if let failure = warmup.failure {
            capture.failure = "warmup:" + failure
            finish(capture)
        }
        Thread.sleep(forTimeInterval: 0.3)
    }
    for (pair, order) in request.plan.enumerated() {
        for arm in order {
            let decision = nativeQoS.map { _ in capture.arm_receipts.count + 1 }
            let before = nativeQoS?(0) ?? 0
            let enter: Int32? = before == 0 ? (nativeQoS?(arm == "treatment" ? 1 : 0) ?? 0) : nil
            var failure: String? = enter == 0 ? nil : "native-enter:\(enter ?? before)"
            for frame in 0..<request.frames {
                guard failure == nil else { break }
                let observed = sample(id: capture.rows.count + 1, pair: pair, arm: arm,
                                      frame: frame, decision: decision)
                capture.rows.append(observed)
                failure = observed.failure
                Thread.sleep(forTimeInterval: 0.05)
            }
            if let nativeQoS, let decision {
                let restore = nativeQoS(arm == "treatment" ? 2 : 0)
                capture.arm_receipts.append(ArmReceipt(decision_id: decision, pair: pair, arm: arm,
                                                       before: before, enter: enter, restore: restore))
                if restore != 0 { failure = "native-restore:\(restore)" }
            }
            if let failure {
                capture.failure = failure
                finish(capture)
            }
            Thread.sleep(forTimeInterval: 0.3)
        }
    }
    capture.complete = true
    finish(capture)
}

app.run()
