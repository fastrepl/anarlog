// Throwaway: clicks the recording alert's button in a process by screen position.
import AppKit
let pid = Int32(CommandLine.arguments[1])!
let which = CommandLine.arguments[2]
let info = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
let rects = info.filter { ($0[kCGWindowOwnerPID as String] as? Int32) == pid }.compactMap { w -> CGRect? in
    guard let b = w[kCGWindowBounds as String] as? NSDictionary else { return nil }
    return CGRect(dictionaryRepresentation: b)
}.filter { $0.width > 100 && $0.height > 100 }
guard rects.count >= 2, let alert = rects.min(by: { $0.width * $0.height < $1.width * $1.height }) else {
    print("none windows=\(rects.count)"); exit(0)
}
let point = CGPoint(x: alert.midX, y: alert.maxY - (which == "keep" ? 29 : 63))
let src = CGEventSource(stateID: .hidSystemState)
for type in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
    CGEvent(mouseEventSource: src, mouseType: type, mouseCursorPosition: point, mouseButton: .left)?.post(tap: .cghidEventTap)
    usleep(60_000)
}
print("clicked \(Int(point.x)),\(Int(point.y)) alert=\(alert)")
