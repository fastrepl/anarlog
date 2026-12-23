import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

let args = CommandLine.arguments
let pid = pid_t(args[2])!

func panel() -> CGRect? {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
    for info in list as? [[String: Any]] ?? [] {
        guard info[kCGWindowOwnerPID as String] as? pid_t == pid,
              (info[kCGWindowLayer as String] as? Int ?? 0) > 100,
              let dict = info[kCGWindowBounds as String] as? NSDictionary,
              let rect = CGRect(dictionaryRepresentation: dict),
              rect.width >= 250, rect.width <= 700, rect.height >= 40, rect.height <= 400
        else { continue }
        return rect
    }
    return nil
}

func value(_ e: AXUIElement, _ name: String) -> AnyObject? {
    var out: AnyObject?
    return AXUIElementCopyAttributeValue(e, name as CFString, &out) == .success ? out : nil
}
func text(_ e: AXUIElement, _ name: String) -> String { value(e, name) as? String ?? "" }
func kids(_ e: AXUIElement) -> [AXUIElement] { value(e, kAXChildrenAttribute) as? [AXUIElement] ?? [] }
func frame(_ e: AXUIElement) -> CGRect {
    var p = CGPoint.zero, s = CGSize.zero
    if let v = value(e, kAXPositionAttribute) { AXValueGetValue(v as! AXValue, .cgPoint, &p) }
    if let v = value(e, kAXSizeAttribute) { AXValueGetValue(v as! AXValue, .cgSize, &s) }
    return CGRect(origin: p, size: s)
}
func show(_ r: CGRect) -> String { "\(Int(r.minX)),\(Int(r.minY)),\(Int(r.width)),\(Int(r.height))" }

func walk(_ e: AXUIElement, _ depth: Int, _ visit: (AXUIElement, Int) -> Bool) -> AXUIElement? {
    if visit(e, depth) { return e }
    if depth >= 14 { return nil }
    for child in kids(e) { if let hit = walk(child, depth + 1, visit) { return hit } }
    return nil
}

let app = AXUIElementCreateApplication(pid)
AXUIElementSetMessagingTimeout(app, 5)

func panelRoot() -> AXUIElement? {
    guard let rect = panel() else { return nil }
    for at in [CGPoint(x: rect.midX, y: rect.midY), CGPoint(x: rect.minX + 60, y: rect.midY)] {
        var hit: AXUIElement?
        guard AXUIElementCopyElementAtPosition(app, Float(at.x), Float(at.y), &hit) == .success, var e = hit else { continue }
        while text(e, kAXRoleAttribute) != "AXWindow", let up = value(e, kAXParentAttribute) {
            let parent = up as! AXUIElement
            if text(parent, kAXRoleAttribute) == "AXApplication" { break }
            e = parent
        }
        return e
    }
    return (value(app, kAXWindowsAttribute) as? [AXUIElement] ?? []).first { show(frame($0)) == show(rect) }
}

func button(_ root: AXUIElement, title: String, described: String? = nil) -> AXUIElement? {
    walk(root, 0) { e, _ in
        text(e, kAXRoleAttribute) == "AXButton" && text(e, kAXTitleAttribute) == title
            && (described == nil || text(e, kAXDescriptionAttribute) == described)
    }
}

switch args[1] {
case "find":
    if let rect = panel() { print(show(rect)) }
case "dump":
    for (name, root) in [("panel", panelRoot()), ("app", Optional(app))] {
        print("== \(name)")
        guard let root else { print("none"); continue }
        _ = walk(root, 0) { e, depth in
            print(String(repeating: "  ", count: depth) + [kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXDescriptionAttribute].map { text(e, $0) }.joined(separator: " | ") + " | " + show(frame(e)))
            return false
        }
    }
case "button":
    if let root = panelRoot(), let hit = button(root, title: args[3]) { print(show(frame(hit))) }
case "trigger", "press":
    guard let root = panelRoot(), button(root, title: args[3]) != nil,
          let hit = button(root, title: "", described: args[4]) else { break }
    if args[1] == "trigger" { print(show(frame(hit))); break }
    let result = AXUIElementPerformAction(hit, kAXPressAction as CFString)
    print(result == .success || result == .cannotComplete ? "pressed" : "error \(result.rawValue)")
case "menuitem":
    let roots = [panelRoot(), app].compactMap { $0 }
    for root in roots {
        if walk(root, 0, { e, _ in text(e, kAXRoleAttribute) == "AXMenuItem" && text(e, kAXTitleAttribute) == args[3] }) != nil {
            print("open")
            break
        }
    }
default: exit(2)
}
