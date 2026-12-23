import AppKit

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let area = NSScreen.main!.visibleFrame
let panel = NSPanel(
    contentRect: NSRect(x: 1250, y: area.minY + 300, width: 520, height: 60),
    styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
panel.isOpaque = false
panel.backgroundColor = .clear
panel.level = .popUpMenu
let root = NSView(frame: NSRect(x: 0, y: 0, width: 520, height: 60))
root.wantsLayer = true
panel.contentView = root
let dark = CommandLine.arguments[1] == "dark"
let shade: CGFloat = dark ? 0.08 : 1
let tints: [NSColor?] = [
    nil,
    NSColor(white: shade, alpha: 0.3),
    NSColor(white: shade, alpha: 0.5),
    NSColor(white: shade, alpha: 0.7),
]
var contents: [NSView] = []
for (index, tint) in tints.enumerated() {
    let glass = NSGlassEffectView(frame: NSRect(x: 10 + index * 125, y: 11, width: 100, height: 38))
    glass.style = .regular
    glass.cornerRadius = 19
    glass.tintColor = tint
    glass.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
    let icon = NSImageView(frame: NSRect(x: 0, y: 0, width: 100, height: 38))
    icon.image = NSImage(systemSymbolName: "arrow.up.left.and.arrow.down.right", accessibilityDescription: nil)
    icon.contentTintColor = .labelColor
    glass.contentView = icon
    root.addSubview(glass)
    contents.append(icon)
}
panel.orderFrontRegardless()
Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
    print("key=\(panel.isKeyWindow) active=\(app.isActive) " + contents.map { $0.effectiveAppearance.name.rawValue }.joined(separator: " "))
    fflush(stdout)
}
app.run()
