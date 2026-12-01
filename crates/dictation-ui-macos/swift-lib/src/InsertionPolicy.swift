import Foundation

/// What can be read back from a text field: enough to tell whether a write changed it.
struct FieldSnapshot: Equatable {
  /// Field length in UTF-16 units.
  let length: Int
  let selectionStart: Int
  let selectionLength: Int
  /// Hash of the whole value when it was cheap to read; nil otherwise.
  let valueHash: Int?
}

/// Pure decisions behind inserting dictation, kept free of Accessibility calls so they can be
/// tested.
enum InsertionPolicy {
  /// Roles whose descendants are web content. Chromium/Electron (and some WebKit) fields
  /// answer a direct Accessibility write with success and change nothing, so those get the
  /// clipboard paste, like a person typing Command-V.
  static let webRoles: Set<String> = ["AXWebArea"]

  /// Whether the field should get the paste path without trying a direct write first.
  /// `ancestorRoles` are the roles of the field and its ancestors, field first.
  static func prefersPaste(ancestorRoles: [String], readable: Bool) -> Bool {
    // A field we can't read back can't prove a direct write landed; paste instead.
    if !readable { return true }
    return ancestorRoles.contains(where: webRoles.contains)
  }

  enum Capture: Equatable {
    /// A recognized editable field: direct write (verified) or paste into it.
    case field
    /// Some other app is frontmost but exposes no recognizable field (common in Chromium and
    /// Electron apps): remember the app and paste with Command-V, like typing it.
    case pasteOnly
    case notTrusted
    /// A password field, or secure keyboard entry is on.
    case secure
    case noField
  }

  /// The privacy pane that grants Accessibility: renamed in macOS 27.
  static func accessibilityPane(osMajor: Int) -> String {
    osMajor >= 27 ? "Device Control and Data Access" : "Accessibility"
  }

  static func notTrustedMessage(osMajor: Int) -> String {
    "Anarlog needs Accessibility permission to insert dictation. Enable it in System Settings > Privacy & Security > \(accessibilityPane(osMajor: osMajor))."
  }

  static var notTrustedMessage: String {
    notTrustedMessage(osMajor: ProcessInfo.processInfo.operatingSystemVersion.majorVersion)
  }
  static let noFieldMessage =
    "No text field is focused. Click into the field you want to dictate into, then try again."
  static let secureMessage = "Dictation is not inserted into password fields."

  static func capture(
    trusted: Bool, fieldRecognized: Bool, fieldSecure: Bool, secureInput: Bool,
    frontmostIsOtherApp: Bool
  ) -> Capture {
    guard trusted else { return .notTrusted }
    if fieldSecure || secureInput { return .secure }
    if fieldRecognized { return .field }
    return frontmostIsOtherApp ? .pasteOnly : .noField
  }

  static func message(_ capture: Capture) -> String? {
    switch capture {
    case .field, .pasteOnly: return nil
    case .notTrusted: return notTrustedMessage
    case .secure: return secureMessage
    case .noField: return noFieldMessage
    }
  }

  enum WriteCheck: Equatable {
    /// The field changed after the write: the text landed (or the app transformed it).
    case applied
    /// The field reads exactly as before: the app ignored the write.
    case unchanged
    /// The field can no longer be read; nothing can be concluded.
    case unknown
  }

  /// Text is never empty, so a write that took effect always moves the length or the
  /// selection. Any change counts as applied, so a field is never given the text twice.
  static func check(before: FieldSnapshot, after: FieldSnapshot?) -> WriteCheck {
    guard let after else { return .unknown }
    if after.length != before.length || after.selectionStart != before.selectionStart
      || after.selectionLength != before.selectionLength
    {
      return .applied
    }
    if let a = after.valueHash, let b = before.valueHash, a != b { return .applied }
    return .unchanged
  }
}
