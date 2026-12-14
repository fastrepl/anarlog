// Posts a right-button click at a global point (top-left origin, like System Events positions).
//   right.swift <x> <y> [hold-ms]   holds the button for hold-ms (default 80) before releasing
import CoreGraphics
import Foundation

let args = CommandLine.arguments
let at = CGPoint(x: Double(args[1])!, y: Double(args[2])!)
let source = CGEventSource(stateID: .hidSystemState)

func post(_ type: CGEventType, _ button: CGMouseButton) {
    CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: at, mouseButton: button)!
        .post(tap: .cghidEventTap)
}

post(.mouseMoved, .left)
usleep(300_000)
post(.rightMouseDown, .right)
usleep(UInt32(args.count > 3 ? Int(args[3])! : 80) * 1000)
post(.rightMouseUp, .right)
