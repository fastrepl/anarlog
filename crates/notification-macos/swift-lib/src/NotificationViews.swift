import Cocoa

class ShadowContainerView: NSView {
  var cornerRadius = Layout.cornerRadius

  override func layout() {
    super.layout()
    let pathRect = bounds.insetBy(dx: 0.5, dy: 0.5)
    layer?.shadowPath = CGPath(
      roundedRect: pathRect,
      cornerWidth: cornerRadius,
      cornerHeight: cornerRadius,
      transform: nil
    )
  }
}

class NotificationBackgroundView: NSView {
  let bgLayer = CALayer()
  var cornerRadius = Layout.cornerRadius {
    didSet {
      applyCornerRadius()
    }
  }

  private func applyCornerRadius() {
    layer?.cornerRadius = cornerRadius
    bgLayer.cornerRadius = cornerRadius

    if #available(macOS 11.0, *) {
      layer?.cornerCurve = .continuous
      bgLayer.cornerCurve = .continuous
    }
  }

  func makeBackgroundOpaque() {
    bgLayer.backgroundColor = NSColor(calibratedWhite: 0.92, alpha: 1.0).cgColor
    applyCornerRadius()
  }

  func makeBackgroundLiquidGlass() {
    bgLayer.backgroundColor = NSColor(calibratedWhite: 1.0, alpha: 0.24).cgColor
    applyCornerRadius()
  }

  override init(frame frameRect: NSRect) {
    super.init(frame: frameRect)
    setup()
  }

  required init?(coder: NSCoder) {
    super.init(coder: coder)
    setup()
  }

  private func setup() {
    wantsLayer = true
    layer?.masksToBounds = true

    bgLayer.backgroundColor = Colors.notificationBg
    layer?.addSublayer(bgLayer)
    layer?.borderColor = Colors.notificationLightBorder

    applyCornerRadius()
  }

  private func updateBorder() {
    let appearance = effectiveAppearance.bestMatch(
      from: [.aqua, .darkAqua, .vibrantLight, .vibrantDark])
    let isLight = appearance == .aqua || appearance == .vibrantLight
    layer?.borderWidth = isLight ? 1 / (window?.backingScaleFactor ?? 1) : 0
  }

  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    updateBorder()
  }

  override func viewDidChangeEffectiveAppearance() {
    super.viewDidChangeEffectiveAppearance()
    updateBorder()
  }

  override func viewDidChangeBackingProperties() {
    super.viewDidChangeBackingProperties()
    updateBorder()
  }

  override func layout() {
    super.layout()
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    bgLayer.frame = bounds
    CATransaction.commit()
  }
}

class ClickableView: NSView {
  var trackingArea: NSTrackingArea?
  var isHovering = false
  var onHover: ((Bool) -> Void)?
  weak var notification: NotificationInstance?

  override init(frame frameRect: NSRect) {
    super.init(frame: frameRect)
    setupView()
  }

  required init?(coder: NSCoder) {
    super.init(coder: coder)
    setupView()
  }

  private func setupView() {
    wantsLayer = true
    layer?.backgroundColor = NSColor.clear.cgColor
  }

  override func updateTrackingAreas() {
    super.updateTrackingAreas()
    for area in trackingAreas { removeTrackingArea(area) }
    trackingArea = nil

    let options: NSTrackingArea.Options = [
      .activeAlways, .mouseEnteredAndExited, .mouseMoved, .inVisibleRect, .enabledDuringMouseDrag,
    ]

    let area = NSTrackingArea(rect: bounds, options: options, owner: self, userInfo: nil)
    addTrackingArea(area)
    trackingArea = area

    updateHoverStateFromCurrentMouseLocation()
  }

  private func updateHoverStateFromCurrentMouseLocation() {
    guard let win = window else { return }
    let global = win.mouseLocationOutsideOfEventStream
    let local = convert(global, from: nil)
    let inside = bounds.contains(local)
    if inside != isHovering {
      isHovering = inside
      onHover?(inside)
    }
  }

  override func mouseEntered(with event: NSEvent) {
    super.mouseEntered(with: event)
    isHovering = true
    onHover?(true)
  }

  override func mouseExited(with event: NSEvent) {
    super.mouseExited(with: event)
    isHovering = false
    NSCursor.arrow.set()
    onHover?(false)
  }

  override func mouseMoved(with event: NSEvent) {
    super.mouseMoved(with: event)
    let location = convert(event.locationInWindow, from: nil)
    let isInside = bounds.contains(location)
    if isInside != isHovering {
      isHovering = isInside
      onHover?(isInside)
    }
  }

  override func mouseDown(with event: NSEvent) {
    alphaValue = 0.95
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { self.alphaValue = 1.0 }
    if let notification = notification {
      if notification.payload.hasOptions, let optionsButton = findOptionsButton(in: self) {
        optionsButton.showOptionsMenu()
      } else if notification.payload.hasExpandableContent {
        notification.toggleExpansion()
      } else {
        RustBridge.onCollapsedConfirm(key: notification.key)
        notification.dismiss()
      }
    }
  }

  private func findOptionsButton(in view: NSView) -> OptionsButton? {
    for subview in view.subviews {
      if let button = subview as? OptionsButton {
        return button
      }
      if let found = findOptionsButton(in: subview) {
        return found
      }
    }
    return nil
  }

  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    if window != nil { updateTrackingAreas() }
  }
}
