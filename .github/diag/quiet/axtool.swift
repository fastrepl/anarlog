// Accessibility and window helper for the macOS quiet-update diag.
//   axtool trusted
//   axtool dump <pid>                       every element: depth role | title | description | value
//   axtool has <pid> <regex> <seconds>      exit 0 once an element's title/description/value matches
//   axtool press <pid> <regex> <seconds>    AXPress the first matching element
//   axtool menu <pid> <regex>               AXPress the first menu item (any menu) whose title matches
//   axtool windows <seconds> <owner-substr> print every new window of matching owners, sampled every 100 ms
import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

func attr(_ e: AXUIElement, _ name: String) -> AnyObject? {
    var value: AnyObject?
    return AXUIElementCopyAttributeValue(e, name as CFString, &value) == .success ? value : nil
}
func str(_ e: AXUIElement, _ name: String) -> String {
    guard let v = attr(e, name) else { return "" }
    if let s = v as? String { return s }
    if let n = v as? NSNumber { return n.stringValue }
    return ""
}
func children(_ e: AXUIElement) -> [AXUIElement] {
    (attr(e, kAXChildrenAttribute) as? [AXUIElement]) ?? []
}
func walk(_ e: AXUIElement, _ depth: Int = 0, _ visit: (AXUIElement, Int) -> Bool) -> Bool {
    if visit(e, depth) { return true }
    if depth > 60 { return false }
    for c in children(e) { if walk(c, depth + 1, visit) { return true } }
    return false
}
func label(_ e: AXUIElement) -> String {
    [str(e, kAXTitleAttribute), str(e, kAXDescriptionAttribute), str(e, kAXValueAttribute)]
        .filter { !$0.isEmpty }.joined(separator: " | ")
}
func matches(_ e: AXUIElement, _ re: NSRegularExpression) -> Bool {
    for s in [str(e, kAXTitleAttribute), str(e, kAXDescriptionAttribute), str(e, kAXValueAttribute)] where !s.isEmpty {
        if re.firstMatch(in: s, range: NSRange(s.startIndex..., in: s)) != nil { return true }
    }
    return false
}
func roots(_ pid: pid_t) -> [AXUIElement] {
    let app = AXUIElementCreateApplication(pid)
    var out: [AXUIElement] = []
    for name in [kAXFocusedWindowAttribute, kAXMainWindowAttribute] {
        if let w = attr(app, name) { out.append(w as! AXUIElement) }
    }
    out += (attr(app, kAXWindowsAttribute) as? [AXUIElement]) ?? []
    out += children(app).filter { str($0, kAXRoleAttribute) != (kAXMenuBarRole as String) }
    var unique: [AXUIElement] = []
    for e in out where !unique.contains(where: { CFEqual($0, e) }) { unique.append(e) }
    return unique
}
func find(_ pid: pid_t, _ re: NSRegularExpression, press: Bool) -> String? {
    var hit: String?
    for root in roots(pid) {
        _ = walk(root) { e, _ in
            guard matches(e, re) else { return false }
            if press {
                var names: CFArray?
                AXUIElementCopyActionNames(e, &names)
                let actions = (names as? [String]) ?? []
                if !actions.contains(kAXPressAction as String) { return false }
                let r = AXUIElementPerformAction(e, kAXPressAction as CFString)
                hit = "\(str(e, kAXRoleAttribute)) '\(label(e))' press=\(r.rawValue)"
            } else {
                hit = "\(str(e, kAXRoleAttribute)) '\(label(e))'"
            }
            return true
        }
        if hit != nil { break }
    }
    return hit
}
func until(_ seconds: Double, _ body: () -> String?) -> String? {
    let deadline = Date().addingTimeInterval(seconds)
    repeat {
        if let r = body() { return r }
        usleep(400_000)
    } while Date() < deadline
    return nil
}

let args = CommandLine.arguments
guard args.count >= 2 else { exit(2) }
switch args[1] {
case "trusted":
    print(AXIsProcessTrusted())
case "dump":
    let pid = pid_t(args[2])!
    // The app builds its tree after the first query; ask twice.
    _ = roots(pid).map { children($0) }
    usleep(800_000)
    for root in roots(pid) {
        _ = walk(root) { e, d in
            print(String(repeating: "  ", count: d) + str(e, kAXRoleAttribute) + " | " + label(e))
            return false
        }
    }
case "has", "press":
    let pid = pid_t(args[2])!
    let re = try! NSRegularExpression(pattern: args[3])
    let seconds = args.count > 4 ? Double(args[4])! : 0
    if let r = until(seconds, { find(pid, re, press: args[1] == "press") }) { print(r) } else { print("not found: \(args[3])"); exit(1) }
case "menu":
    let pid = pid_t(args[2])!
    let re = try! NSRegularExpression(pattern: args[3])
    let app = AXUIElementCreateApplication(pid)
    guard let bar = attr(app, kAXMenuBarAttribute) else { print("no menu bar"); exit(1) }
    var hit: String?
    _ = walk(bar as! AXUIElement) { e, _ in
        guard str(e, kAXRoleAttribute) == (kAXMenuItemRole as String), matches(e, re) else { return false }
        let r = AXUIElementPerformAction(e, kAXPressAction as CFString)
        hit = "menu item '\(label(e))' press=\(r.rawValue)"
        return true
    }
    if let hit { print(hit) } else { print("no menu item: \(args[3])"); exit(1) }
case "menuitems":
    let pid = pid_t(args[2])!
    let app = AXUIElementCreateApplication(pid)
    guard let bar = attr(app, kAXMenuBarAttribute) else { print("no menu bar"); exit(1) }
    _ = walk(bar as! AXUIElement) { e, d in
        if str(e, kAXRoleAttribute) == (kAXMenuItemRole as String) || d <= 1 { print(String(repeating: "  ", count: d) + str(e, kAXRoleAttribute) + " | " + label(e)) }
        return false
    }
case "windows":
    let seconds = Double(args[2])!
    let owner = args[3].lowercased()
    let start = Date()
    var seen = Set<String>()
    while Date().timeIntervalSince(start) < seconds {
        let t = Int(Date().timeIntervalSince(start) * 1000)
        let list = (CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as? [[String: Any]]) ?? []
        for w in list {
            let name = (w[kCGWindowOwnerName as String] as? String) ?? ""
            guard name.lowercased().contains(owner) else { continue }
            let pid = (w[kCGWindowOwnerPID as String] as? Int) ?? -1
            let num = (w[kCGWindowNumber as String] as? Int) ?? -1
            let layer = (w[kCGWindowLayer as String] as? Int) ?? 0
            let onscreen = (w[kCGWindowIsOnscreen as String] as? Bool) ?? false
            let b = (w[kCGWindowBounds as String] as? [String: Any]) ?? [:]
            let width = (b["Width"] as? NSNumber)?.intValue ?? 0
            let height = (b["Height"] as? NSNumber)?.intValue ?? 0
            let key = "\(num)/\(onscreen)/\(width)x\(height)"
            if seen.insert(key).inserted {
                print("+\(t)ms window pid=\(pid) num=\(num) owner='\(name)' layer=\(layer) onscreen=\(onscreen) \(width)x\(height)")
                fflush(stdout)
            }
        }
        usleep(100_000)
    }
default:
    exit(2)
}
