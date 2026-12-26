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

  func testLocalizedLabelsReachControlsAndCountdowns() throws {
    let labels = """
      {"openAnarlog":"Anarlog 열기","accept":"수락","options":"옵션","createNewNote":"새 노트",
       "showLess":"접기","close":"닫기","what":"내용:","timeZone":"시간대:","who":"참석자:",
       "location":"장소:","started":"시작됨","startingSoon":"곧 시작",
       "startingInMinutes":["1분 후 시작","2분 후 시작"],"beginsIn":"{time} 후 시작",
       "stopListeningInSeconds":["0초 후 중지","1초 후 중지","2초 후 중지"]}
      """
    func instance(_ fields: String) throws -> NotificationInstance {
      let json =
        #"{"key":"k","title":"T","message":"M","icon":{"type":"hidden"},"labels":\#(labels),\#(fields)}"#
      let payload = try JSONDecoder().decode(NotificationPayload.self, from: Data(json.utf8))
      return NotificationInstance(
        payload: payload, panel: NSPanel(), clickableView: ClickableView(frame: .zero),
        creationIndex: 0)
    }
    func texts(_ view: NSView) -> [String] {
      let own = (view as? NSButton)?.title ?? (view as? NSTextField)?.stringValue
      return [own].compactMap { $0 } + view.subviews.flatMap(texts)
    }

    let stop = try instance(
      #""timeoutSeconds":2,"actionLabel":"중지","actionVariant":"destructive","countdown":"stop_listening""#
    )
    XCTAssertEqual(
      texts(manager.createNotificationView(notification: stop)), ["T", "2초 후 중지", "중지"])
    XCTAssertEqual(stop.payload.stopCountdownText(0.4), "1초 후 중지")

    let plainStop = try instance(
      #""timeoutSeconds":2,"actionLabel":"Stop","actionVariant":"destructive""#)
    XCTAssertFalse(plainStop.payload.showsStopCountdown)

    let options = try instance(#""timeoutSeconds":2,"options":["Design sync"]"#)
    XCTAssertEqual(texts(manager.createNotificationView(notification: options)), ["T", "M", "옵션"])

    XCTAssertEqual(stop.payload.labels.compactSchedule(61), "2분 후 시작")
    XCTAssertEqual(stop.payload.labels.compactSchedule(600), "곧 시작")
    XCTAssertEqual(stop.payload.labels.compactSchedule(0), "시작됨")
    XCTAssertEqual(stop.payload.labels.expandedSchedule(75), "1:15 후 시작")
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
      countdown: nil,
      options: nil,
      footer: nil,
      icon: nil,
      labels: NotificationLabels(
        openAnarlog: "Open Anarlog", accept: "Accept", options: "Options",
        createNewNote: "Create New Note...", showLess: "Show less", close: "Close",
        what: "What:", timeZone: "Invitee Time Zone:", who: "Who:", location: "Where:",
        started: "Started", startingSoon: "Starting soon", startingInMinutes: [],
        beginsIn: "Begins in {time}", stopListeningInSeconds: []
      )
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
