// Lists a process's open popup-menu windows (an NSMenu opens at window level 101) and, when this
// process may use accessibility, the open context menu's item titles and frames. Global points,
// top-left origin.
//   menuwin.swift <pid>
import AppKit
import ApplicationServices
import CoreGraphics

let pid = pid_t(CommandLine.arguments[1])!
let level = Int(CGWindowLevelForKey(.popUpMenuWindow))
let windows = (CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]]) ?? []
for window in windows {
    guard (window[kCGWindowOwnerPID as String] as? Int) == Int(pid),
          (window[kCGWindowLayer as String] as? Int) == level,
          let bounds = window[kCGWindowBounds as String],
          let rect = CGRect(dictionaryRepresentation: bounds as! CFDictionary)
    else { continue }
    print("window\t\(Int(rect.minX))\t\(Int(rect.minY))\t\(Int(rect.width))\t\(Int(rect.height))")
}

func attribute(_ element: AXUIElement, _ name: String) -> AnyObject? {
    var value: AnyObject?
    return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
}

guard AXIsProcessTrusted() else {
    print("ax\tuntrusted")
    exit(0)
}
let app = AXUIElementCreateApplication(pid)
for child in (attribute(app, kAXChildrenAttribute) as? [AXUIElement]) ?? [] {
    guard (attribute(child, kAXRoleAttribute) as? String) == kAXMenuRole else { continue }
    for item in (attribute(child, kAXChildrenAttribute) as? [AXUIElement]) ?? [] {
        guard let title = attribute(item, kAXTitleAttribute) as? String, !title.isEmpty else { continue }
        var origin = CGPoint.zero
        var size = CGSize.zero
        if let value = attribute(item, kAXPositionAttribute) { AXValueGetValue(value as! AXValue, .cgPoint, &origin) }
        if let value = attribute(item, kAXSizeAttribute) { AXValueGetValue(value as! AXValue, .cgSize, &size) }
        let enabled = (attribute(item, kAXEnabledAttribute) as? Bool) ?? true
        print("item\t\(title)\t\(Int(origin.x))\t\(Int(origin.y))\t\(Int(size.width))\t\(Int(size.height))\t\(enabled)")
    }
}
