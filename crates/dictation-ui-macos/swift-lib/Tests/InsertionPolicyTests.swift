import XCTest

@testable import swift_lib

final class InsertionPolicyTests: XCTestCase {
  private let before = FieldSnapshot(
    length: 10, selectionStart: 4, selectionLength: 0, valueHash: 1)

  func testUnchangedFieldMeansTheWriteWasIgnored() {
    XCTAssertEqual(InsertionPolicy.check(before: before, after: before), .unchanged)
  }

  func testAnyChangeCountsAsApplied() {
    let longer = FieldSnapshot(length: 15, selectionStart: 9, selectionLength: 0, valueHash: 2)
    XCTAssertEqual(InsertionPolicy.check(before: before, after: longer), .applied)
    let caretOnly = FieldSnapshot(length: 10, selectionStart: 7, selectionLength: 0, valueHash: 1)
    XCTAssertEqual(InsertionPolicy.check(before: before, after: caretOnly), .applied)
    let valueOnly = FieldSnapshot(length: 10, selectionStart: 4, selectionLength: 0, valueHash: 3)
    XCTAssertEqual(InsertionPolicy.check(before: before, after: valueOnly), .applied)
  }

  func testReplacingASelectionOfEqualLengthIsApplied() {
    let selected = FieldSnapshot(length: 10, selectionStart: 2, selectionLength: 3, valueHash: nil)
    let replaced = FieldSnapshot(length: 10, selectionStart: 5, selectionLength: 0, valueHash: nil)
    XCTAssertEqual(InsertionPolicy.check(before: selected, after: replaced), .applied)
  }

  func testUnreadableAfterWriteIsUnknownSoNothingIsPasted() {
    XCTAssertEqual(InsertionPolicy.check(before: before, after: nil), .unknown)
  }

  func testWebContentAndUnreadableFieldsPreferPaste() {
    XCTAssertTrue(
      InsertionPolicy.prefersPaste(
        ancestorRoles: ["AXTextArea", "AXGroup", "AXWebArea"], readable: true))
    XCTAssertTrue(InsertionPolicy.prefersPaste(ancestorRoles: ["AXTextField"], readable: false))
    XCTAssertFalse(
      InsertionPolicy.prefersPaste(
        ancestorRoles: ["AXTextArea", "AXScrollArea", "AXWindow", "AXApplication"], readable: true))
  }

  func testCaptureDecisions() {
    func capture(
      trusted: Bool = true, recognized: Bool = false, secure: Bool = false,
      secureInput: Bool = false, other: Bool = true
    ) -> InsertionPolicy.Capture {
      InsertionPolicy.capture(
        trusted: trusted, fieldRecognized: recognized, fieldSecure: secure,
        secureInput: secureInput, frontmostIsOtherApp: other)
    }
    XCTAssertEqual(capture(trusted: false, recognized: true), .notTrusted)
    XCTAssertEqual(capture(recognized: true), .field)
    XCTAssertEqual(capture(), .pasteOnly)
    XCTAssertEqual(capture(other: false), .noField)
    XCTAssertEqual(capture(secure: true), .secure)
    XCTAssertEqual(capture(secureInput: true), .secure)
  }
}
