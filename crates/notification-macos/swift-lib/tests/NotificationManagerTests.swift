import Cocoa
import XCTest

@testable import notification_bridge

@_cdecl("rust_on_collapsed_confirm")
func rustOnCollapsedConfirm(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_expanded_accept")
func rustOnExpandedAccept(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_dismiss")
func rustOnDismiss(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_collapsed_timeout")
func rustOnCollapsedTimeout(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_expanded_start_time_reached")
func rustOnExpandedStartTimeReached(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_option_selected")
func rustOnOptionSelected(_: UnsafePointer<CChar>, _: Int32) {}

@_cdecl("rust_on_footer_action")
func rustOnFooterAction(_: UnsafePointer<CChar>, _: Int32) {}

final class NotificationManagerTests: XCTestCase {
  private let manager = NotificationManager.shared

  override func setUp() {
    super.setUp()
    resetManager()
  }

  override func tearDown() {
    resetManager()
    super.tearDown()
  }

  func testCapacityEvictionShrinksBookkeepingSynchronously() {
    let notifications = (0..<manager.maxNotifications).map { makeNotification(index: $0) }
    for notification in notifications {
      manager.activeNotifications[notification.key] = notification
      manager.hoverStates[notification.key] = false
    }

    manager.manageNotificationLimit()

    XCTAssertEqual(manager.activeNotifications.count, manager.maxNotifications - 1)
    XCTAssertNil(manager.activeNotifications[notifications[0].key])
  }

  func testRemovalIsIdempotentAndDoesNotRemoveReplacementWithSameKey() {
    let original = makeNotification(index: 0, key: "meeting")
    let replacement = makeNotification(index: 1, key: "meeting")
    manager.activeNotifications[original.key] = replacement
    manager.hoverStates[original.key] = true

    XCTAssertFalse(manager.removeNotification(original))
    XCTAssertTrue(manager.activeNotifications[original.key] === replacement)
    XCTAssertTrue(manager.removeNotification(replacement))
    XCTAssertFalse(manager.removeNotification(replacement))
    XCTAssertNil(manager.activeNotifications[original.key])
    XCTAssertNil(manager.hoverStates[original.key])
  }

  func testReplacingAKeyDismissesTheExistingNotificationBeforeInsertion() {
    let original = makeNotification(index: 0, key: "meeting")
    manager.activeNotifications[original.key] = original
    manager.hoverStates[original.key] = true

    manager.dismissExistingNotification(forKey: original.key)

    XCTAssertNil(manager.activeNotifications[original.key])
    XCTAssertNil(manager.hoverStates[original.key])
  }

  func testActionButtonKeepsTitleWidth() {
    let button = CompactActionButton()
    button.title = "Open Anarlog"
    button.font = NSFont.systemFont(ofSize: Fonts.buttonSize, weight: Fonts.buttonWeight)

    let textWidth = ("Open Anarlog" as NSString).size(
      withAttributes: [.font: button.font!]
    ).width

    XCTAssertGreaterThanOrEqual(button.intrinsicContentSize.width, ceil(textWidth + 24))
    XCTAssertEqual(button.intrinsicContentSize.height, 28)
  }

  func testStartedNotificationsLingerFiveMinutesAfterStart() {
    let start = Date(timeIntervalSince1970: 1_700_000_000)

    XCTAssertEqual(
      NotificationSchedule.dismissDelay(
        afterStart: start, now: start.addingTimeInterval(2 * 60)),
      3 * 60,
      accuracy: 0.001)
    XCTAssertEqual(
      NotificationSchedule.dismissDelay(
        afterStart: start, now: start.addingTimeInterval(5 * 60)),
      0,
      accuracy: 0.001)
    XCTAssertLessThan(
      NotificationSchedule.dismissDelay(
        afterStart: start, now: start.addingTimeInterval(6 * 60)),
      0)
  }

  func testPromptStyleDecodesAndDefaultsToStandard() throws {
    let base = """
      {"key":"k","title":"Record this meeting with Anarlog?","message":"Zoom is using your microphone",
       "timeoutSeconds":30%@}
      """
    let prompt = try JSONDecoder().decode(
      NotificationPayload.self,
      from: base.replacingOccurrences(of: "%@", with: ",\"style\":\"prompt\"").data(using: .utf8)!)
    XCTAssertTrue(prompt.isPrompt)
    let standard = try JSONDecoder().decode(
      NotificationPayload.self,
      from: base.replacingOccurrences(of: "%@", with: ",\"style\":\"default\"").data(using: .utf8)!)
    XCTAssertFalse(standard.isPrompt)
    let legacy = try JSONDecoder().decode(
      NotificationPayload.self,
      from: base.replacingOccurrences(of: "%@", with: "").data(using: .utf8)!)
    XCTAssertFalse(legacy.isPrompt)
  }

  func testPromptPanelIsLargerAndGrowsForATwoLineTitle() {
    let footer = NotificationFooter(text: "Ignore Zoom?", actionLabel: "Ignore it", icon: nil)
    let standard = makePayload(title: "Are you in a meeting?", footer: footer, style: nil)
    let short = makePayload(title: "Record this meeting?", footer: footer, style: .prompt)
    let long = makePayload(
      title: "Record your meeting with Alex Rivera and Jordan Lee?",
      footer: footer, style: .prompt)

    let standardSize = manager.panelSize(for: standard)
    XCTAssertEqual(standardSize.width, manager.panelWidth())
    XCTAssertEqual(standardSize.height, manager.panelHeight(hasFooter: true))

    let shortSize = manager.panelSize(for: short)
    let longSize = manager.panelSize(for: long)
    XCTAssertEqual(shortSize.width, PromptLayout.width + manager.buttonOverhang())
    XCTAssertGreaterThan(shortSize.height, standardSize.height)
    XCTAssertGreaterThan(longSize.height, shortSize.height)

    let lineHeight = ceil(NSLayoutManager().defaultLineHeight(for: manager.promptTitleFont()))
    XCTAssertEqual(manager.promptTitleHeight(short.title), lineHeight)
    XCTAssertEqual(manager.promptTitleHeight(long.title), lineHeight * 2)
    XCTAssertEqual(
      manager.promptTitleHeight(String(repeating: "Very long event title ", count: 12)),
      lineHeight * 2)
  }

  func testPromptViewLaysOutWithoutAmbiguity() {
    let payload = makePayload(
      title: "Record this meeting with Anarlog?",
      footer: NotificationFooter(text: "Ignore Zoom?", actionLabel: "Ignore it", icon: nil),
      style: .prompt)
    let size = manager.panelSize(for: payload)
    let notification = NotificationInstance(
      payload: payload, panel: NSPanel(), clickableView: ClickableView(frame: .zero),
      creationIndex: 0)
    let host = NSView(
      frame: NSRect(
        x: 0, y: 0, width: size.width - manager.buttonOverhang(),
        height: size.height - manager.buttonOverhang()))
    let view = manager.createPromptView(notification: notification)
    host.addSubview(view)
    NSLayoutConstraint.activate([
      view.leadingAnchor.constraint(equalTo: host.leadingAnchor),
      view.trailingAnchor.constraint(equalTo: host.trailingAnchor),
      view.topAnchor.constraint(equalTo: host.topAnchor),
      view.bottomAnchor.constraint(equalTo: host.bottomAnchor),
    ])
    host.layoutSubtreeIfNeeded()
    XCTAssertFalse(view.hasAmbiguousLayout)

    let buttons = allSubviews(of: view)
    let primary = buttons.compactMap { $0 as? PromptPrimaryButton }.first
    let secondary = buttons.compactMap { $0 as? PromptSecondaryButton }.first
    XCTAssertEqual(primary?.title, "Start recording")
    XCTAssertEqual(secondary?.title, "Not now")
    // Everything fits inside the card: the footer button sits above the bottom edge.
    let footerButton = buttons.compactMap { $0 as? FooterActionButton }.first!
    let footerFrame = footerButton.convert(footerButton.bounds, to: view)
    XCTAssertGreaterThanOrEqual(footerFrame.minY, 0)
    XCTAssertLessThanOrEqual(footerFrame.maxY, view.bounds.height)
  }

  private func allSubviews(of view: NSView) -> [NSView] {
    view.subviews + view.subviews.flatMap { allSubviews(of: $0) }
  }

  private func makePayload(
    title: String, footer: NotificationFooter?, style: NotificationStyle?
  ) -> NotificationPayload {
    NotificationPayload(
      key: "prompt",
      title: title,
      message: "Zoom is using your microphone",
      timeoutSeconds: 30,
      source: nil,
      startTime: nil,
      participants: nil,
      eventDetails: nil,
      actionLabel: "Start recording",
      actionVariant: nil,
      action: nil,
      actionMenu: nil,
      options: nil,
      footer: footer,
      icon: nil,
      style: style
    )
  }

  private func makeNotification(index: Int, key: String? = nil) -> NotificationInstance {
    let payload = NotificationPayload(
      key: key ?? "notification-\(index)",
      title: "Title",
      message: "Message",
      timeoutSeconds: 0,
      source: nil,
      startTime: nil,
      participants: nil,
      eventDetails: nil,
      actionLabel: nil,
      actionVariant: nil,
      action: nil,
      actionMenu: nil,
      options: nil,
      footer: nil,
      icon: nil
    )
    return NotificationInstance(
      payload: payload,
      panel: NSPanel(),
      clickableView: ClickableView(frame: .zero),
      creationIndex: index
    )
  }

  private func resetManager() {
    for notification in manager.activeNotifications.values {
      notification.panel.close()
    }
    manager.activeNotifications.removeAll()
    manager.hoverStates.removeAll()
    manager.stopMouseMonitorsIfNeeded()
    manager.stopNativeNotificationMonitorIfNeeded()
  }
}
