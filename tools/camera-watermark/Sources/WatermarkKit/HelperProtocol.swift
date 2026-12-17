import Foundation

public enum HelperCommand: Equatable, Sendable {
  case activate
  case deactivate
  case enableAgent
  case disableAgent
  case check

  public static func parse(_ line: String) -> HelperCommand? {
    guard let data = line.data(using: .utf8),
      let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
      let command = object["command"] as? String
    else { return nil }
    switch command {
    case "activate": return .activate
    case "deactivate": return .deactivate
    case "enable_agent": return .enableAgent
    case "disable_agent": return .disableAgent
    case "check": return .check
    default: return nil
    }
  }
}

public enum ExtensionState: String, Sendable {
  case active
  case needsApproval = "needs_approval"
  case failed
  case removed
}

public enum HelperEvent {
  public static func line(_ event: String, _ fields: [String: Any] = [:]) -> String {
    var object = fields
    object["event"] = event
    let data =
      (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data()
    return String(decoding: data, as: UTF8.self)
  }
}
