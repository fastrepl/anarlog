import AppKit

final class Pattern: NSView {
    override var isFlipped: Bool { true }
    override var mouseDownCanMoveWindow: Bool { false }
    override func acceptsFirstMouse(for _: NSEvent?) -> Bool { true }
    override func mouseDown(with event: NSEvent) {
        print("backdrop pressed at \(NSEvent.mouseLocation)")
        fflush(stdout)
    }

    override func draw(_: NSRect) {
        let plain: [String: NSColor] = [
            "light": NSColor(white: 0.97, alpha: 1), "dark": NSColor(white: 0.1, alpha: 1),
        ]
        if let color = CommandLine.arguments.dropFirst().first.flatMap({ plain[$0] }) {
            color.setFill()
            bounds.fill()
            return
        }
        let stripes: [NSColor] = [
            .white, NSColor(srgbRed: 0.05, green: 0.09, blue: 0.25, alpha: 1),
            NSColor(srgbRed: 1.0, green: 0.62, blue: 0.1, alpha: 1), .white,
            NSColor(srgbRed: 0.1, green: 0.55, blue: 0.4, alpha: 1), .black,
        ]
        let width = 46.0
        var column = 0
        while Double(column) * width < bounds.width {
            stripes[column % stripes.count].setFill()
            NSRect(x: Double(column) * width, y: 0, width: width, height: bounds.height).fill()
            column += 1
        }
        let line = String(repeating: "Synthetic backdrop text for material checks 0123456789  ", count: 8)
        var y = 4.0
        var row = 0
        while y < bounds.height {
            let color: NSColor = row % 2 == 0 ? .systemRed : .systemGray
            line.draw(
                at: NSPoint(x: Double(row % 5) * -30, y: y),
                withAttributes: [.font: NSFont.boldSystemFont(ofSize: 13), .foregroundColor: color])
            y += 19
            row += 1
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let area = NSScreen.main!.visibleFrame
let window = NSWindow(
    contentRect: area, styleMask: [.titled], backing: .buffered, defer: false)
window.setFrame(area, display: true)
window.isMovable = false
window.title = "Synthetic backdrop"
let pattern = Pattern(frame: NSRect(origin: .zero, size: area.size))
pattern.wantsLayer = true
window.contentView = pattern
for (frame, radius) in [
    (NSRect(x: 120, y: 700, width: 100, height: 38), 19.0),
    (NSRect(x: 120, y: 200, width: 360, height: 430), 12.0),
] {
    let glass = NSGlassEffectView(frame: frame)
    glass.style = .regular
    glass.cornerRadius = radius
    pattern.addSubview(glass)
}
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
    print(
        "active=\(app.isActive) key=\(window.isKeyWindow) reduceTransparency=\(NSWorkspace.shared.accessibilityDisplayShouldReduceTransparency) appearance=\(app.effectiveAppearance.name.rawValue)"
    )
    fflush(stdout)
}
app.run()
