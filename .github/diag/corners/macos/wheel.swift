// Moves the pointer to (x, y) in global points and scrolls there: `count` pixel wheel steps of
// `dy` each, positive towards the top.
import CoreGraphics
import Foundation

let args = CommandLine.arguments
let point = CGPoint(x: Double(args[1])!, y: Double(args[2])!)
let dy = Int32(args[3])!
let count = Int(args[4])!
CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left)?
    .post(tap: .cghidEventTap)
usleep(300_000)
for _ in 0..<count {
    let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: dy, wheel2: 0, wheel3: 0)!
    event.location = point
    event.post(tap: .cghidEventTap)
    usleep(60_000)
}
