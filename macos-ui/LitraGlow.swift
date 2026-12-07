import Foundation
import Combine
import IOKit.hid

enum LitraGlow {
    enum Failure: LocalizedError {
        case multipleDevices, usb(IOReturn), noResponse

        var errorDescription: String? {
            switch self {
            case .multipleDevices: return "Connect one Litra Glow to control it."
            case .usb(let code): return "Couldn’t access Litra Glow (USB error \(code)). Reconnect its USB cable and retry."
            case .noResponse: return "Litra Glow didn’t report its state. Reconnect its USB cable and retry."
            }
        }
    }

    /// The values a control accepts: `min`, then every `step` up to `max`.
    struct Limit: Equatable {
        var min: Int, max: Int, step: Int

        func clamp(_ value: Int) -> Int {
            let bounded = Swift.min(Swift.max(value, min), max)
            let snapped = min + Int((Double(bounded - min) / Double(step)).rounded()) * step
            return snapped > max ? snapped - step : snapped
        }
    }

    struct Limits: Equatable {
        var brightness: Limit, temperature: Limit
        /// False when the light did not answer the range queries and the
        /// published Litra Glow constants are used instead.
        var reported: Bool

        // Lumens and kelvins, from the reference below.
        static let glow = Limits(brightness: Limit(min: 20, max: 250, step: 1),
                                 temperature: Limit(min: 2700, max: 6500, step: 100), reported: false)
    }

    struct State: Equatable {
        var power: Bool
        var brightness: Int // lumens
        var temperature: Int // kelvins
        var limits: Limits
    }

    struct Change: Equatable {
        var power: Bool?
        var brightness: Int?
        var temperature: Int?
        var isEmpty: Bool { self == Change() }
    }

    // Functions of HID++ feature 0x1990 (Illumination Light), which Glow
    // exposes at feature index 0x04. Commands and the Glow constants:
    // https://github.com/timrogers/litra/blob/main/src/driver.ts
    // Function list and the layout of the range replies:
    // https://lkml.iu.edu/hypermail/linux/kernel/2212.1/07246.html
    enum Function: UInt8 {
        case power = 0x0, setPower = 0x1
        case brightnessLimit = 0x2, brightness = 0x3, setBrightness = 0x4
        case temperatureLimit = 0x7, temperature = 0x8, setTemperature = 0x9
    }

    // The low nibble identifies our requests, so unrelated G HUB replies and
    // the light's own button events cannot be mistaken for our own.
    static func report(_ function: Function, _ parameters: [UInt8] = []) -> [UInt8] {
        [0x11, 0xff, 0x04, function.rawValue << 4 | 0x0b] + parameters
            + Array(repeating: 0, count: 16 - parameters.count)
    }

    static func report(power: Bool?) -> [UInt8] {
        power.map { report(.setPower, [$0 ? 1 : 0]) } ?? report(.power)
    }

    static func report(brightness: Int, within limit: Limit = Limits.glow.brightness) -> [UInt8] {
        report(.setBrightness, word(limit.clamp(brightness)))
    }

    static func report(temperature: Int, within limit: Limit = Limits.glow.temperature) -> [UInt8] {
        report(.setTemperature, word(limit.clamp(temperature)))
    }

    private static func word(_ value: Int) -> [UInt8] {
        let value = min(max(value, 0), 0xffff)
        return [UInt8(value >> 8), UInt8(value & 0xff)]
    }

    private static func word(_ report: [UInt8], at index: Int) -> Int {
        Int(report[index]) << 8 | Int(report[index + 1])
    }

    private static func answers(_ report: [UInt8], _ function: Function) -> Bool {
        report.count == 20 && report.prefix(4).elementsEqual(self.report(function).prefix(4))
    }

    static func powerState(_ report: [UInt8]) -> Bool? {
        guard answers(report, .power), report[4] <= 1 else { return nil }
        return report[4] == 1
    }

    /// The big-endian value of a `.brightness` or `.temperature` reply.
    static func value(_ report: [UInt8], _ function: Function) -> Int? {
        answers(report, function) ? word(report, at: 4) : nil
    }

    /// The range in a `.brightnessLimit` or `.temperatureLimit` reply: a
    /// capability byte, then minimum, maximum and resolution. Nil when the
    /// reply is unusable; a resolution of zero keeps the fallback's step.
    static func limit(_ report: [UInt8], _ function: Function, fallback: Limit) -> Limit? {
        guard answers(report, function) else { return nil }
        let (low, high, resolution) = (word(report, at: 5), word(report, at: 7), word(report, at: 9))
        guard low > 0, low < high, resolution <= high - low else { return nil }
        return Limit(min: low, max: high, step: resolution == 0 ? fallback.step : resolution)
    }

    /// A HID++ error reply to our request, such as an unsupported function.
    static func refused(_ report: [UInt8], _ function: Function) -> Bool {
        report.count == 20 && report.prefix(5).elementsEqual([0x11, 0xff, 0xff, 0x04, function.rawValue << 4 | 0x0b])
    }

    /// Another client's reading of the value `setter` wrote: Logitech's
    /// software reads a value back as soon as it sees any client set it.
    static func followUp(_ report: [UInt8], to setter: Function) -> Bool {
        let reading: Function
        switch setter {
        case .setPower: reading = .power
        case .setBrightness: reading = .brightness
        case .setTemperature: reading = .temperature
        default: return false
        }
        return report.count == 20 && report.prefix(3).elementsEqual([0x11, 0xff, 0x04])
            && report[3] >> 4 == reading.rawValue && report[3] & 0x0f != 0x0b
    }

    private final class Replies {
        var reports: [[UInt8]] = []
    }

    // Run on a worker: IOHIDSetReport is synchronous. Open without seizing the
    // device, allowing its physical controls and Logitech's app to coexist.
    // Applies `change`, then reads the light's state back; nil when no light
    // is connected. Pass the limits a previous call reported to skip asking.
    static func access(_ change: Change = Change(), limits known: Limits? = nil) throws -> State? {
        let manager = IOHIDManagerCreate(kCFAllocatorDefault, IOOptionBits(kIOHIDOptionsTypeNone))
        IOHIDManagerSetDeviceMatching(manager, [
            kIOHIDVendorIDKey: 0x046d,
            kIOHIDProductIDKey: 0xc900,
            kIOHIDDeviceUsagePageKey: 0xff43
        ] as CFDictionary)
        let opened = IOHIDManagerOpen(manager, IOOptionBits(kIOHIDOptionsTypeNone))
        guard opened == kIOReturnSuccess else { throw Failure.usb(opened) }
        defer { IOHIDManagerClose(manager, IOOptionBits(kIOHIDOptionsTypeNone)) }
        let devices = IOHIDManagerCopyDevices(manager) as? Set<IOHIDDevice> ?? []
        guard devices.count <= 1 else { throw Failure.multipleDevices }
        guard let device = devices.first else { return nil }

        let replies = Replies()
        let buffer = UnsafeMutablePointer<UInt8>.allocate(capacity: 64)
        let runLoop = CFRunLoopGetCurrent()!
        IOHIDDeviceRegisterInputReportCallback(device, buffer, 64, { context, result, _, _, _, bytes, length in
            guard result == kIOReturnSuccess, let context else { return }
            Unmanaged<Replies>.fromOpaque(context).takeUnretainedValue()
                .reports.append(Array(UnsafeBufferPointer(start: bytes, count: length)))
        }, Unmanaged.passUnretained(replies).toOpaque())
        IOHIDDeviceScheduleWithRunLoop(device, runLoop, CFRunLoopMode.defaultMode.rawValue)
        defer {
            IOHIDDeviceUnscheduleFromRunLoop(device, runLoop, CFRunLoopMode.defaultMode.rawValue)
            IOHIDDeviceRegisterInputReportCallback(device, buffer, 64, nil, nil)
            buffer.deallocate()
        }

        // One request at a time: send, then wait for its reply or refusal.
        // The light answers one request about every 90 ms and drops a request
        // that overlaps another client's, so an unanswered one is sent again;
        // every request here is safe to repeat.
        func exchange(_ bytes: [UInt8], _ function: Function, attempts: Int) throws -> [UInt8]? {
            for _ in 0..<attempts {
                replies.reports.removeAll()
                let result = IOHIDDeviceSetReport(device, kIOHIDReportTypeOutput, 0x11, bytes, bytes.count)
                guard result == kIOReturnSuccess else { throw Failure.usb(result) }
                let deadline = ProcessInfo.processInfo.systemUptime + 0.3
                while ProcessInfo.processInfo.systemUptime < deadline {
                    CFRunLoopRunInMode(.defaultMode, 0.05, true)
                    for reply in replies.reports {
                        if answers(reply, function) { return reply }
                        if refused(reply, function) { return nil }
                    }
                    replies.reports.removeAll()
                }
            }
            return nil
        }
        func read(_ function: Function) throws -> [UInt8] {
            guard let reply = try exchange(report(function), function, attempts: 4) else { throw Failure.noResponse }
            return reply
        }
        // The state read below is the result, so a missing or refused
        // acknowledgement is not an error by itself. After an acknowledged
        // write, let Logitech's software finish its own reading of the new
        // value: a request sent before that is the one the light drops.
        func write(_ bytes: [UInt8], _ function: Function) throws {
            guard try exchange(bytes, function, attempts: 3) != nil else { return }
            let deadline = ProcessInfo.processInfo.systemUptime + 0.12
            while !replies.reports.contains(where: { followUp($0, to: function) }),
                  ProcessInfo.processInfo.systemUptime < deadline {
                replies.reports.removeAll()
                CFRunLoopRunInMode(.defaultMode, 0.05, true)
            }
        }

        var limits = known ?? .glow
        if known == nil,
           let brightness = try exchange(report(.brightnessLimit), .brightnessLimit, attempts: 2)
               .flatMap({ limit($0, .brightnessLimit, fallback: limits.brightness) }),
           let temperature = try exchange(report(.temperatureLimit), .temperatureLimit, attempts: 2)
               .flatMap({ limit($0, .temperatureLimit, fallback: limits.temperature) }) {
            limits = Limits(brightness: brightness, temperature: temperature, reported: true)
        }

        // Power goes last so a light that is switched on starts at the
        // requested settings.
        if let brightness = change.brightness {
            try write(report(brightness: brightness, within: limits.brightness), .setBrightness)
        }
        if let temperature = change.temperature {
            try write(report(temperature: temperature, within: limits.temperature), .setTemperature)
        }
        if let power = change.power {
            try write(report(power: power), .setPower)
        }

        guard let power = powerState(try read(.power)),
              let brightness = value(try read(.brightness), .brightness),
              let temperature = value(try read(.temperature), .temperature) else { throw Failure.noResponse }
        return State(power: power, brightness: brightness, temperature: temperature, limits: limits)
    }
}

@MainActor final class LitraGlowController: ObservableObject {
    @Published private(set) var state: LitraGlow.State?
    @Published private(set) var busy = false
    @Published private(set) var error: String?
    // Latest values not yet sent. A dragged slider overwrites them, so the
    // light receives one request at a time and only the newest value.
    private var pending = LitraGlow.Change()

    var power: Bool? { state?.power }

    func update(power requested: Bool? = nil) async {
        await apply(LitraGlow.Change(power: requested))
    }

    func set(brightness: Int? = nil, temperature: Int? = nil) {
        guard let state else { return }
        let change = LitraGlow.Change(
            brightness: brightness.map(state.limits.brightness.clamp).flatMap { $0 == state.brightness ? nil : $0 },
            temperature: temperature.map(state.limits.temperature.clamp).flatMap { $0 == state.temperature ? nil : $0 })
        guard !change.isEmpty else { return }
        Task { await apply(change) }
    }

    private func apply(_ change: LitraGlow.Change) async {
        pending.power = change.power ?? pending.power
        pending.brightness = change.brightness ?? pending.brightness
        pending.temperature = change.temperature ?? pending.temperature
        state = state.map(showingPending)
        guard !busy else { return }
        busy = true
        defer { busy = false }
        repeat {
            let change = pending
            pending = LitraGlow.Change()
            let known = state.flatMap { $0.limits.reported ? $0.limits : nil }
            do {
                let read = try await Task.detached(priority: .userInitiated) {
                    try LitraGlow.access(change, limits: known)
                }.value
                if read == nil { pending = LitraGlow.Change() }
                state = read.map(showingPending)
                error = nil
            } catch {
                pending = LitraGlow.Change()
                state = nil
                self.error = error.localizedDescription
            }
            // Space out writes while a slider is dragged.
            if !pending.isEmpty { try? await Task.sleep(nanoseconds: 60_000_000) }
        } while !pending.isEmpty
    }

    // Keep a slider at the value being sent instead of an older reading.
    private func showingPending(_ state: LitraGlow.State) -> LitraGlow.State {
        var state = state
        state.brightness = pending.brightness ?? state.brightness
        state.temperature = pending.temperature ?? state.temperature
        return state
    }
}
