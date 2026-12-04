import Cocoa
import SwiftRs
import XCTest

@testable import swift_lib

final class WebEditorInsertionTests: XCTestCase {
  // Opt in on a Mac with Accessibility access and an installed Chromium binary.
  @MainActor
  func testDictationReachesWebEditorThroughItsPasteHandler() throws {
    guard let binary = ProcessInfo.processInfo.environment["ANARLOG_TEST_CHROMIUM_BINARY"] else {
      throw XCTSkip("Set ANARLOG_TEST_CHROMIUM_BINARY to run the interactive paste test.")
    }
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: directory) }
    let page = directory.appendingPathComponent("editor.html")
    try """
    <title>Dictation fixture</title><div role="textbox" contenteditable="true" id="dictation-fixture" autofocus
    onpaste="document.title=event.clipboardData.getData('text/plain')"></div>
    """.write(to: page, atomically: true, encoding: .utf8)
    let browser = Process()
    browser.executableURL = URL(fileURLWithPath: binary)
    browser.arguments = [
      "--user-data-dir=\(directory.path)/profile", "--no-first-run", "--no-default-browser-check",
      "--disable-background-networking", "--force-renderer-accessibility",
      "--app=\(page.absoluteString)",
    ]
    try browser.run()
    defer {
      if browser.isRunning {
        browser.terminate()
        browser.waitUntilExit()
      }
    }
    let app = AXUIElementCreateApplication(browser.processIdentifier)
    func attribute(_ node: AXUIElement, _ key: String) -> CFTypeRef? {
      var value: CFTypeRef?
      AXUIElementCopyAttributeValue(node, key as CFString, &value)
      return value
    }
    func waitFor(_ predicate: () -> Bool) -> Bool {
      let deadline = Date().addingTimeInterval(10)
      repeat {
        if predicate() { return true }
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
      } while Date() < deadline
      return false
    }
    var captured = ""
    let ready = waitFor {
      guard NSWorkspace.shared.frontmostApplication?.processIdentifier == browser.processIdentifier,
        let field = attribute(app, kAXFocusedUIElementAttribute)
      else { return false }
      guard attribute(field as! AXUIElement, "AXDOMIdentifier") as? String == "dictation-fixture"
      else { return false }
      AXUIElementSetAttributeValue(
        field as! AXUIElement, kAXFocusedAttribute as CFString, kCFBooleanTrue)
      captured = captureDictationTarget().toString()
      return captured.hasPrefix("ok:")
    }
    XCTAssertTrue(ready, captured)
    guard ready else { return }
    let token = SRString(String(captured.dropFirst(3)))
    let marker = UUID().uuidString
    XCTAssertEqual(insertDictationText(target: token, text: SRString(marker)).toString(), "")
    let pastedGeneration = NSPasteboard.general.changeCount
    XCTAssertTrue(
      waitFor {
        guard let window = attribute(app, kAXFocusedWindowAttribute) else { return false }
        return (attribute(window as! AXUIElement, kAXTitleAttribute) as? String)?.contains(marker)
          == true
      })
    XCTAssertTrue(waitFor { NSPasteboard.general.changeCount != pastedGeneration })
  }
}
