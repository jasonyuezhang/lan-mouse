import Foundation

@main struct LitraGlowTests {
    // assert() is compiled out of optimized builds; these checks must not be.
    static func check(_ condition: Bool, line: UInt = #line) {
        if !condition { fatalError("Litra Glow check failed at line \(line)") }
    }

    static func main() throws {
        func reply(_ start: [UInt8]) -> [UInt8] { start + Array(repeating: 0, count: 20 - start.count) }

        // Reject unrelated replies, malformed packets, and unknown power values.
        var power = reply([0x11, 0xff, 0x04, 0x0b, 1])
        check(LitraGlow.powerState(power) == true)
        power[4] = 0
        check(LitraGlow.powerState(power) == false)
        power[4] = 2
        check(LitraGlow.powerState(power) == nil)
        power[4] = 1
        power[3] = 0x1b // A write acknowledgement isn't a power-state reply.
        check(LitraGlow.powerState(power) == nil)
        power[3] = 0x01 // A different app's request.
        check(LitraGlow.powerState(power) == nil)
        check(LitraGlow.powerState([]) == nil)
        check(LitraGlow.powerState([0x11, 0xff, 0x04, 0x0b]) == nil)

        // Requests: 20 bytes, our request id in the low nibble, big-endian values.
        check(LitraGlow.report(power: nil) == reply([0x11, 0xff, 0x04, 0x0b]))
        check(LitraGlow.report(power: true) == reply([0x11, 0xff, 0x04, 0x1b, 1]))
        check(LitraGlow.report(power: false) == reply([0x11, 0xff, 0x04, 0x1b, 0]))
        check(LitraGlow.report(.brightnessLimit) == reply([0x11, 0xff, 0x04, 0x2b]))
        check(LitraGlow.report(.brightness) == reply([0x11, 0xff, 0x04, 0x3b]))
        check(LitraGlow.report(.temperatureLimit) == reply([0x11, 0xff, 0x04, 0x7b]))
        check(LitraGlow.report(.temperature) == reply([0x11, 0xff, 0x04, 0x8b]))
        check(LitraGlow.report(brightness: 135) == reply([0x11, 0xff, 0x04, 0x4b, 0x00, 0x87]))
        check(LitraGlow.report(brightness: 250) == reply([0x11, 0xff, 0x04, 0x4b, 0x00, 0xfa]))
        check(LitraGlow.report(temperature: 2700) == reply([0x11, 0xff, 0x04, 0x9b, 0x0a, 0x8c]))
        check(LitraGlow.report(temperature: 6500) == reply([0x11, 0xff, 0x04, 0x9b, 0x19, 0x64]))

        // Out-of-range values are clamped and off-step values snapped.
        check(LitraGlow.report(brightness: 0) == LitraGlow.report(brightness: 20))
        check(LitraGlow.report(brightness: -5) == LitraGlow.report(brightness: 20))
        check(LitraGlow.report(brightness: 70_000) == LitraGlow.report(brightness: 250))
        check(LitraGlow.report(temperature: 100) == LitraGlow.report(temperature: 2700))
        check(LitraGlow.report(temperature: 9000) == LitraGlow.report(temperature: 6500))
        check(LitraGlow.report(temperature: 4349) == LitraGlow.report(temperature: 4300))
        check(LitraGlow.report(temperature: 4350) == LitraGlow.report(temperature: 4400))
        let narrow = LitraGlow.Limit(min: 30, max: 400, step: 50)
        check(LitraGlow.report(brightness: 500, within: narrow) == reply([0x11, 0xff, 0x04, 0x4b, 0x01, 0x7c]))
        check(narrow.clamp(399) == 380 && narrow.clamp(54) == 30 && narrow.clamp(55) == 80)
        check(narrow.clamp(.max) == 380 && narrow.clamp(.min) == 30)

        // Value replies.
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x3b, 0x00, 0x87]), .brightness) == 135)
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x8b, 0x19, 0x64]), .temperature) == 6500)
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x8b, 0x19, 0x64]), .brightness) == nil)
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x4b, 0x00, 0x87]), .brightness) == nil) // Write acknowledgement.
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x31, 0x00, 0x87]), .brightness) == nil) // Another app's request.
        check(LitraGlow.value(reply([0x11, 0xff, 0x04, 0x10, 0x00, 0x87]), .brightness) == nil) // The light's own button event.
        check(LitraGlow.value([0x11, 0xff, 0x04, 0x3b, 0x00, 0x87], .brightness) == nil)

        // Range replies: capabilities, minimum, maximum, resolution.
        let glow = LitraGlow.Limits.glow
        check(glow.brightness == LitraGlow.Limit(min: 20, max: 250, step: 1) && !glow.reported)
        check(glow.temperature == LitraGlow.Limit(min: 2700, max: 6500, step: 100))
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x2b, 0x03, 0x00, 0x1e, 0x01, 0x90, 0x00, 0x0a]),
                              .brightnessLimit, fallback: glow.brightness) == LitraGlow.Limit(min: 30, max: 400, step: 10))
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x7b, 0x03, 0x0a, 0x8c, 0x19, 0x64, 0x00, 0x64]),
                              .temperatureLimit, fallback: glow.temperature) == glow.temperature)
        // No resolution: keep the fallback's step.
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x7b, 0x03, 0x0a, 0x8c, 0x19, 0x64]),
                              .temperatureLimit, fallback: glow.temperature) == glow.temperature)
        // Unusable: empty, inverted, a resolution wider than the range, the wrong function.
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x2b]), .brightnessLimit, fallback: glow.brightness) == nil)
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x2b, 0, 0x00, 0xfa, 0x00, 0x14, 0x00, 0x01]),
                              .brightnessLimit, fallback: glow.brightness) == nil)
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x2b, 0, 0x00, 0x14, 0x00, 0xfa, 0x01, 0x00]),
                              .brightnessLimit, fallback: glow.brightness) == nil)
        check(LitraGlow.limit(reply([0x11, 0xff, 0x04, 0x7b, 0, 0x00, 0x14, 0x00, 0xfa, 0x00, 0x01]),
                              .brightnessLimit, fallback: glow.brightness) == nil)

        // HID++ error replies name the refused request.
        check(LitraGlow.refused(reply([0x11, 0xff, 0xff, 0x04, 0x2b, 0x07]), .brightnessLimit))
        check(!LitraGlow.refused(reply([0x11, 0xff, 0xff, 0x04, 0x2b, 0x07]), .temperatureLimit))
        check(!LitraGlow.refused(reply([0x11, 0xff, 0x04, 0x2b]), .brightnessLimit))
        check(!LitraGlow.refused([0x11, 0xff, 0xff, 0x04, 0x2b], .brightnessLimit))

        // Another client's reading of a value just written, never our own.
        check(LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x3e, 0x00, 0xc8]), to: .setBrightness))
        check(LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x8e, 0x19, 0x64]), to: .setTemperature))
        check(LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x0e, 0x01]), to: .setPower))
        check(!LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x3b, 0x00, 0xc8]), to: .setBrightness)) // Our own reading.
        check(!LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x4b]), to: .setBrightness)) // The acknowledgement.
        check(!LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x8e, 0x19, 0x64]), to: .setBrightness))
        check(!LitraGlow.followUp(reply([0x11, 0xff, 0x04, 0x3e]), to: .brightness))
        check(!LitraGlow.followUp([0x11, 0xff, 0x04, 0x3e], to: .setBrightness))
        print("Litra Glow protocol checks passed")

        // Optional hardware checks; ordinary tests never change a connected light.
        let modes = Set(CommandLine.arguments).intersection(["--read", "--cycle", "--adjust"])
        guard !modes.isEmpty else { return }
        guard let original = try LitraGlow.access() else { fatalError("Connect a Litra Glow first") }
        let limits = original.limits
        print("Litra Glow power: \(original.power ? "on" : "off")")
        print("Litra Glow brightness: \(original.brightness) lm (range \(limits.brightness.min)–\(limits.brightness.max), step \(limits.brightness.step))")
        print("Litra Glow color temperature: \(original.temperature) K (range \(limits.temperature.min)–\(limits.temperature.max), step \(limits.temperature.step))")
        print(limits.reported ? "Ranges reported by the light" : "The light did not report its ranges; using Litra Glow defaults")
        let restore = LitraGlow.Change(power: original.power, brightness: original.brightness, temperature: original.temperature)
        if modes.contains("--cycle") {
            defer { _ = try? LitraGlow.access(LitraGlow.Change(power: original.power)) }
            guard try LitraGlow.access(LitraGlow.Change(power: !original.power))?.power == !original.power else { throw LitraGlow.Failure.noResponse }
            guard try LitraGlow.access(LitraGlow.Change(power: original.power))?.power == original.power else { throw LitraGlow.Failure.noResponse }
            print("Hardware on/off cycle passed; original power restored")
        }
        if modes.contains("--adjust") {
            defer { _ = try? LitraGlow.access(restore, limits: limits) }
            // Move each setting to the far end of its range, then back.
            func far(_ value: Int, _ limit: LitraGlow.Limit) -> Int { value - limit.min > limit.max - value ? limit.min : limit.max }
            let target = LitraGlow.Change(brightness: far(original.brightness, limits.brightness),
                                          temperature: far(original.temperature, limits.temperature))
            let changed = try LitraGlow.access(target, limits: limits)
            guard changed?.brightness == target.brightness, changed?.temperature == target.temperature, changed?.power == original.power else {
                print("Asked for \(target.brightness!) lm and \(target.temperature!) K; the light reports \(String(describing: changed))")
                throw LitraGlow.Failure.noResponse
            }
            guard try LitraGlow.access(restore, limits: limits) == original else { throw LitraGlow.Failure.noResponse }
            print("Hardware brightness and color temperature change passed (light was \(original.power ? "on" : "off")); original values restored")
        }
    }
}
