import AppKit
import Metal
import QuartzCore

func say(_ line: String) {
    print(line)
    fflush(stdout)
}

func hex(_ value: Int, _ alpha: CGFloat = 1) -> NSColor {
    NSColor(
        srgbRed: CGFloat((value >> 16) & 0xff) / 255, green: CGFloat((value >> 8) & 0xff) / 255,
        blue: CGFloat(value & 0xff) / 255, alpha: alpha)
}

struct Palette {
    let text: NSColor
    let secondary: NSColor
    let delete: NSColor
    let panel: NSColor
    let accent: NSColor
    let border: NSColor
}

let lightPalette = Palette(
    text: hex(0x1c1917), secondary: hex(0x78726d), delete: hex(0xdc2626), panel: hex(0xfafaf9),
    accent: hex(0xf0f0ef), border: hex(0xdddbd9))
let darkPalette = Palette(
    text: hex(0xfafaf9), secondary: hex(0x928c87), delete: hex(0xf87171), panel: hex(0x272321),
    accent: hex(0x44403c), border: hex(0x59544f))

func letter(_ text: String, _ x: CGFloat, _ y: CGFloat, _ size: CGFloat, _ color: NSColor) {
    text.draw(
        at: NSPoint(x: x, y: y),
        withAttributes: [.font: NSFont.systemFont(ofSize: size), .foregroundColor: color])
}

final class MetalView: NSView {
    let name: String
    let metal = CAMetalLayer()
    let device: MTLDevice
    let queue: MTLCommandQueue
    var paint: (NSRect) -> Void = { _ in }
    var moves = 0

    init(name: String, frame: NSRect, opaque: Bool) {
        self.name = name
        device = MTLCreateSystemDefaultDevice()!
        queue = device.makeCommandQueue()!
        super.init(frame: frame)
        metal.device = device
        metal.pixelFormat = .bgra8Unorm
        metal.framebufferOnly = false
        metal.isOpaque = opaque
        wantsLayer = true
        addTrackingArea(
            NSTrackingArea(
                rect: .zero, options: [.mouseMoved, .activeAlways, .inVisibleRect], owner: self,
                userInfo: nil))
    }

    required init?(coder: NSCoder) { nil }

    override func makeBackingLayer() -> CALayer { metal }
    override var mouseDownCanMoveWindow: Bool { false }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseMoved(with event: NSEvent) { moves += 1 }
    override func mouseDown(with event: NSEvent) {
        say("press \(name) \(event.locationInWindow)")
    }

    func show() -> Bool {
        let scale = window?.backingScaleFactor ?? 1
        let width = Int(bounds.width * scale)
        let height = Int(bounds.height * scale)
        metal.contentsScale = scale
        metal.drawableSize = CGSize(width: width, height: height)
        guard
            let context = CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8,
                bytesPerRow: width * 4, space: CGColorSpace(name: CGColorSpace.sRGB)!,
                bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue
                    | CGBitmapInfo.byteOrder32Little.rawValue)
        else { return false }
        context.translateBy(x: 0, y: CGFloat(height))
        context.scaleBy(x: scale, y: -scale)
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(cgContext: context, flipped: true)
        paint(bounds)
        NSGraphicsContext.restoreGraphicsState()
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: width, height: height, mipmapped: false)
        guard let texture = device.makeTexture(descriptor: descriptor), let pixels = context.data,
            let drawable = metal.nextDrawable(), let buffer = queue.makeCommandBuffer(),
            let blit = buffer.makeBlitCommandEncoder()
        else { return false }
        texture.replace(
            region: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0, withBytes: pixels,
            bytesPerRow: width * 4)
        blit.copy(from: texture, to: drawable.texture)
        blit.endEncoding()
        buffer.present(drawable)
        buffer.commit()
        buffer.waitUntilCompleted()
        return buffer.status == .completed
    }
}

final class Overlay: NSView {
    var blocks = false
    override func hitTest(_ point: NSPoint) -> NSView? { blocks ? super.hitTest(point) : nil }
}

let canvas = NSRect(x: 0, y: 0, width: 960, height: 640)
let info = NSRect(x: 436, y: 50, width: 288, height: 386)
let menu = NSRect(x: 728, y: 40, width: 224, height: 376)
let panels = [info, menu]

func native(_ rect: NSRect) -> NSRect {
    NSRect(
        x: rect.origin.x, y: canvas.height - rect.origin.y - rect.height, width: rect.width,
        height: rect.height)
}

func drawNote(_ kind: String) {
    let dark = kind.hasPrefix("dark")
    let ink = dark ? hex(0xfafaf9) : hex(0x1c1917)
    switch kind {
    case "blue": hex(0x1d4ed8).setFill()
    case "orange": hex(0xf59e0b).setFill()
    default: (dark ? hex(0x1f1c19) : hex(0xfafaf9)).setFill()
    }
    canvas.fill()
    if kind == "blue" || kind == "orange" { return }
    if kind == "stripes" {
        hex(0x000000).setFill()
        for column in 0..<60 {
            NSRect(x: CGFloat(column) * 16, y: 0, width: 8, height: canvas.height).fill()
        }
        return
    }
    if kind == "split" {
        hex(0x14110f).setFill()
        NSRect(x: 396, y: 0, width: 330, height: canvas.height).fill()
    }
    letter("Roadmap review", 24, 60, 28, ink)
    letter("Dec 1, 2026, 9:00 AM", 24, 100, 13, ink)
    if kind.hasSuffix("dense") {
        let line = String(
            repeating: "Synthetic note text about the launch plan and next steps. ", count: 4)
        for row in 0..<24 { letter(line, 24, 136 + CGFloat(row) * 20, 14, ink) }
    } else {
        for (row, item) in ["Weekly team sync", "Project kickoff", "Daily standup"].enumerated() {
            letter(item, 24, 140 + CGFloat(row) * 32, 14, ink)
        }
    }
}

func drawPanel(_ index: Int, at origin: NSPoint, _ palette: Palette, opaque: Bool, marks: Bool) {
    let rect = NSRect(origin: origin, size: panels[index].size)
    if opaque {
        let shape = NSBezierPath(roundedRect: rect.insetBy(dx: 0.5, dy: 0.5), xRadius: 20, yRadius: 20)
        palette.panel.setFill()
        shape.fill()
        palette.border.setStroke()
        shape.stroke()
    }
    let x = rect.origin.x
    let y = rect.origin.y
    if marks {
        for (slot, color) in [palette.text, palette.secondary, palette.delete].enumerated() {
            color.setFill()
            NSRect(x: x + 24 + CGFloat(slot) * 40, y: y + 24, width: 24, height: 24).fill()
        }
        return
    }
    if index == 0 {
        letter("Dec 1, 2026 9:00 AM", x + 20, y + 24, 14, palette.secondary)
        letter("Add participants", x + 48, y + 78, 14, palette.secondary)
        letter("Match with recording", x + 20, y + 136, 14, palette.text)
        letter("Choose the recording from this meeting", x + 20, y + 164, 12, palette.secondary)
        letter("to use its speaker names.", x + 20, y + 180, 12, palette.secondary)
        letter("Roadmap review with Maya", x + 28, y + 226, 14, palette.text)
        letter("Dec 1, 2026 9:00 AM to 9:30 AM", x + 28, y + 248, 12, palette.secondary)
        letter("Speakers: Maya Chen", x + 28, y + 268, 12, palette.secondary)
        letter("Untitled", x + 28, y + 312, 14, palette.text)
    } else {
        let rows = [
            "Meeting info", "Version history", "Start listening", "Upload audio",
            "Upload transcript", "Move to", "Export", "Open in New Window",
        ]
        palette.accent.setFill()
        NSBezierPath(
            roundedRect: NSRect(x: x + 9, y: y + 9, width: rect.width - 18, height: 32), xRadius: 11,
            yRadius: 11
        ).fill()
        for (row, label) in rows.enumerated() {
            letter(label, x + 44, y + 16 + CGFloat(row) * 36, 14, palette.text)
        }
        letter("Delete", x + 44, y + 330, 14, palette.delete)
    }
}

let role = CommandLine.arguments[1]
let commandPath = CommandLine.arguments[2]

final class Commands {
    private var applied = ""

    func next() -> [String]? {
        guard let raw = try? String(contentsOfFile: commandPath, encoding: .utf8) else { return nil }
        let line = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if line.isEmpty || line == applied { return nil }
        applied = line
        return line.components(separatedBy: " ")
    }
}

@MainActor
final class Outer {
    let window: NSWindow
    let commands = Commands()

    init() {
        window = NSWindow(
            contentRect: NSScreen.main!.visibleFrame, styleMask: [.borderless], backing: .buffered,
            defer: false)
        window.backgroundColor = .black
        window.orderFrontRegardless()
    }

    func tick() {
        guard let words = commands.next() else { return }
        window.backgroundColor = words[1] == "green" ? hex(0x00ff00) : hex(0xff00ff)
        window.display()
        say("settled \(words[0]) outer \(words[1])")
    }
}

@MainActor
final class Stage {
    let app: NSApplication
    let window: NSWindow
    let note = MetalView(name: "note", frame: canvas, opaque: true)
    let foreground = MetalView(name: "foreground", frame: canvas, opaque: false)
    let overlay = Overlay(frame: canvas)
    let commands = Commands()
    var glasses: [NSGlassEffectView] = []
    var probes: [NSView] = []
    var embedded: [MetalView] = []
    var summary = ""

    init(app: NSApplication) {
        self.app = app
        window = NSWindow(
            contentRect: NSRect(x: 400, y: 200, width: canvas.width, height: canvas.height),
            styleMask: [.titled], backing: .buffered, defer: false)
        window.title = "Synthetic note"
        window.isMovable = false
        let root = NSView(frame: canvas)
        root.wantsLayer = true
        window.contentView = root
        root.addSubview(note)
        overlay.wantsLayer = true
        root.addSubview(overlay)
        for (index, rect) in panels.enumerated() {
            let inner = NSRect(origin: .zero, size: rect.size)
            let glass = NSGlassEffectView(frame: native(rect))
            glass.style = .regular
            glass.cornerRadius = 20
            let probe = NSView(frame: inner)
            glass.contentView = probe
            overlay.addSubview(glass)
            glasses.append(glass)
            probes.append(probe)
            embedded.append(MetalView(name: "embedded\(index)", frame: inner, opaque: false))
        }
        overlay.addSubview(foreground)
        window.makeKeyAndOrderFront(nil)
        window.orderFrontRegardless()
        app.activate(ignoringOtherApps: true)
        let content = window.contentRect(forFrameRect: window.frame)
        let top = NSScreen.screens[0].frame.height - content.origin.y - content.height
        say(
            "content \(Int(content.origin.x)) \(Int(top)) \(Int(content.width)) \(Int(content.height)) scale \(window.backingScaleFactor) gpu \(note.device.name)"
        )
    }

    func tick() {
        if let words = commands.next() { apply(words) }
    }

    func apply(_ words: [String]) {
        let theme = words[1]
        let mode = words[2]
        let kind = words[3]
        let inside = words[4] == "inside"
        let marks = words[6] == "marks"
        let palette = theme == "dark" ? darkPalette : lightPalette
        let appearance = NSAppearance(named: theme == "dark" ? .darkAqua : .aqua)
        app.appearance = appearance
        overlay.blocks = words[5] == "block"
        let hole = mode == "hole"
        window.isOpaque = !hole
        window.backgroundColor = hole ? NSColor.clear : NSColor.windowBackgroundColor
        note.isHidden = hole
        foreground.isHidden = inside
        for (index, glass) in glasses.enumerated() {
            glass.isHidden = mode == "none" || mode == "opaque"
            glass.appearance = appearance
            let wanted: NSView = inside ? embedded[index] : probes[index]
            if glass.contentView !== wanted { glass.contentView = wanted }
            embedded[index].paint = { _ in
                drawPanel(index, at: .zero, palette, opaque: false, marks: marks)
            }
        }
        note.paint = { _ in drawNote(kind) }
        foreground.paint = { _ in
            for index in panels.indices {
                drawPanel(
                    index, at: panels[index].origin, palette, opaque: mode == "opaque", marks: marks)
            }
        }
        window.contentView?.layoutSubtreeIfNeeded()
        var drawn: [String] = []
        if !hole { drawn.append("note=\(note.show())") }
        if inside {
            for view in embedded { drawn.append("\(view.name)=\(view.show())") }
        } else {
            drawn.append("foreground=\(foreground.show())")
        }
        summary = "\(words.joined(separator: " ")) | \(drawn.joined(separator: " "))"
        _ = Timer.scheduledTimer(withTimeInterval: 2, repeats: false) { _ in
            MainActor.assumeIsolated { self.settle() }
        }
    }

    func settle() {
        let seen = glasses.map { $0.contentView?.effectiveAppearance.name.rawValue ?? "none" }
        let reduced = NSWorkspace.shared.accessibilityDisplayShouldReduceTransparency
        say(
            "settled \(summary) | glass=\(seen.joined(separator: ",")) key=\(window.isKeyWindow) active=\(app.isActive) reduceTransparency=\(reduced) moves=\(note.moves)"
        )
    }
}

MainActor.assumeIsolated {
    let app = NSApplication.shared
    let tick: @MainActor @Sendable () -> Void
    if role == "outer" {
        app.setActivationPolicy(.accessory)
        let outer = Outer()
        tick = { outer.tick() }
    } else {
        app.setActivationPolicy(.regular)
        let stage = Stage(app: app)
        tick = { stage.tick() }
    }
    _ = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
        MainActor.assumeIsolated { tick() }
    }
    app.run()
}
