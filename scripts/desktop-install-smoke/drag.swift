import CoreGraphics
import Foundation

let args = CommandLine.arguments
let source = CGEventSource(stateID: .hidSystemState)

func point(_ index: Int) -> CGPoint {
    CGPoint(x: Double(args[index])!, y: Double(args[index + 1])!)
}

func post(_ type: CGEventType, _ at: CGPoint) {
    CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: at, mouseButton: .left)!
        .post(tap: .cghidEventTap)
}

let from = point(1), to = point(3)
let steps = args.count > 5 ? Int(args[5])! : 12
post(.mouseMoved, from)
usleep(300_000)
post(.leftMouseDown, from)
usleep(250_000)
for step in 1...steps {
    let t = Double(step) / Double(steps)
    post(.leftMouseDragged, CGPoint(x: from.x + (to.x - from.x) * t, y: from.y + (to.y - from.y) * t))
    usleep(40_000)
}
usleep(300_000)
post(.leftMouseUp, to)
usleep(900_000)
