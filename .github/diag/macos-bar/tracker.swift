import AppKit

final class Tracked: NSView {
    let label: String
    init(_ label: String, frame: NSRect) {
        self.label = label
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor(white: 0.5, alpha: 0.6).cgColor
        addTrackingArea(NSTrackingArea(
            rect: .zero,
            options: [.mouseEnteredAndExited, .mouseMoved, .activeAlways, .inVisibleRect],
            owner: self, userInfo: nil))
    }
    required init?(coder: NSCoder) { fatalError() }
    func note(_ name: String, _ event: NSEvent) {
        print("\(label) \(name) \(event.locationInWindow.x),\(event.locationInWindow.y)")
        fflush(stdout)
    }
    override func mouseEntered(with event: NSEvent) { note("mouseEntered", event) }
    override func mouseMoved(with event: NSEvent) { note("mouseMoved", event) }
    override func mouseExited(with event: NSEvent) { note("mouseExited", event) }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let height = NSScreen.screens[0].frame.height
var panels: [NSPanel] = []
for (index, label) in ["plain", "restyled"].enumerated() {
    let frame = NSRect(x: 300 + index * 200, y: Int(height) - 927 - 67, width: 108, height: 67)
    let style: NSWindow.StyleMask =
        label == "plain" ? [.borderless, .nonactivatingPanel] : [.titled, .fullSizeContentView, .nonactivatingPanel]
    let panel = NSPanel(contentRect: frame, styleMask: style, backing: .buffered, defer: false)
    let root = NSView(frame: NSRect(x: 0, y: 0, width: 108, height: 67))
    panel.contentView = root
    root.addSubview(Tracked(label, frame: root.bounds))
    if label == "restyled" { panel.styleMask = [.nonactivatingPanel] }
    panel.isOpaque = false
    panel.backgroundColor = .clear
    panel.level = .popUpMenu
    panel.acceptsMouseMovedEvents = false
    panel.setFrame(frame, display: true)
    panel.orderFrontRegardless()
    panels.append(panel)
    print("\(label) frame \(panel.frame) style \(panel.styleMask.rawValue)")
}
fflush(stdout)
app.run()
