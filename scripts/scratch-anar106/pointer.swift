// Posts left-button CGEvents at global points (top-left origin, like System Events positions).
//   pointer.swift click <x> <y>
//   pointer.swift double <x> <y>                     two clicks, the second with click state 2
//   pointer.swift drag <x1> <y1> <x2> <y2> [steps]   down, `steps` drag events, up
//   pointer.swift move <x> <y>
//   pointer.swift scroll <x> <y> <lines>             wheel at a point; negative lines scroll down
//   pointer.swift screen                             each screen's frame and visible frame
//   pointer.swift display <w> <h>                    lists the main display's modes and switches to w x h
//   pointer.swift trust                              whether this process may use AX and post events
import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

let args = CommandLine.arguments
let source = CGEventSource(stateID: .hidSystemState)

func point(_ index: Int) -> CGPoint {
    CGPoint(x: Double(args[index])!, y: Double(args[index + 1])!)
}

func post(_ type: CGEventType, _ at: CGPoint, clicks: Int64 = 1) {
    let event = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: at, mouseButton: .left)!
    event.setIntegerValueField(.mouseEventClickState, value: clicks)
    event.post(tap: .cghidEventTap)
}

func move(_ to: CGPoint) {
    post(.mouseMoved, to)
    usleep(300_000)
}

func click(_ at: CGPoint, _ clicks: Int64) {
    post(.leftMouseDown, at, clicks: clicks)
    usleep(60_000)
    post(.leftMouseUp, at, clicks: clicks)
}

func topLeft(_ rect: NSRect, _ primaryHeight: Double) -> String {
    let top = primaryHeight - (rect.origin.y + rect.size.height)
    return "\(Int(rect.origin.x)) \(Int(top)) \(Int(rect.size.width)) \(Int(rect.size.height))"
}

switch args[1] {
case "click":
    let at = point(2)
    move(at)
    click(at, 1)
case "double":
    let at = point(2)
    move(at)
    click(at, 1)
    usleep(90_000)
    click(at, 2)
case "drag":
    let from = point(2), to = point(4)
    let steps = args.count > 6 ? Int(args[6])! : 20
    move(from)
    post(.leftMouseDown, from)
    usleep(150_000)
    for step in 1...steps {
        let t = Double(step) / Double(steps)
        post(.leftMouseDragged, CGPoint(x: from.x + (to.x - from.x) * t, y: from.y + (to.y - from.y) * t))
        usleep(25_000)
    }
    usleep(200_000)
    post(.leftMouseUp, to)
case "scroll":
    let at = point(2)
    let lines = Int32(args[4])!
    move(at)
    let step: Int32 = lines < 0 ? -3 : 3
    for _ in 0..<max(1, abs(Int(lines / step))) {
        let event = CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 1, wheel1: step, wheel2: 0, wheel3: 0)!
        event.location = at
        event.post(tap: .cghidEventTap)
        usleep(40_000)
    }
case "move":
    move(point(2))
case "screen":
    let primaryHeight = Double(NSScreen.screens.first?.frame.size.height ?? 0)
    for (index, screen) in NSScreen.screens.enumerated() {
        print("screen \(index) frame \(topLeft(screen.frame, primaryHeight)) visible \(topLeft(screen.visibleFrame, primaryHeight)) scale \(screen.backingScaleFactor)")
    }
case "display":
    let display = CGMainDisplayID()
    let options = [kCGDisplayShowDuplicateLowResolutionModes as String: true] as CFDictionary
    let modes = (CGDisplayCopyAllDisplayModes(display, options) as? [CGDisplayMode]) ?? []
    for mode in modes {
        print("mode \(mode.width)x\(mode.height) pixels \(mode.pixelWidth)x\(mode.pixelHeight) usable=\(mode.isUsableForDesktopGUI())")
    }
    let width = Int(args[2])!, height = Int(args[3])!
    if let mode = modes.first(where: { $0.width == width && $0.height == height && $0.isUsableForDesktopGUI() }) {
        var config: CGDisplayConfigRef?
        CGBeginDisplayConfiguration(&config)
        CGConfigureDisplayWithDisplayMode(config, display, mode, nil)
        print("switch to \(width)x\(height): \(CGCompleteDisplayConfiguration(config, .forSession).rawValue)")
    } else {
        print("no \(width)x\(height) mode")
    }
case "trust":
    print("AXIsProcessTrusted=\(AXIsProcessTrusted()) CGPreflightPostEventAccess=\(CGPreflightPostEventAccess())")
default:
    FileHandle.standardError.write("unknown command \(args[1])\n".data(using: .utf8)!)
    exit(2)
}
usleep(300_000)
