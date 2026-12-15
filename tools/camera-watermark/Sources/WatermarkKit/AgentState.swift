import Foundation

public enum AgentFiles {
  public static let label = "so.anarlog.camera.agent"
  public static var plistName: String { "\(label).plist" }

  public static var directory: URL {
    FileManager.default.homeDirectoryForCurrentUser
      .appendingPathComponent("Library/Application Support/so.anarlog.camera", isDirectory: true)
  }
  public static var state: URL { directory.appendingPathComponent("state.json") }
  public static var status: URL { directory.appendingPathComponent("status.json") }

  public static func write(_ data: Data, to url: URL) {
    try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    try? data.write(to: url, options: .atomic)
  }
}

public struct AgentState: Equatable, Sendable {
  public var enabled: Bool
  public var recording: Bool
  public var ownerPID: Int32
  public var style: WatermarkStyle
  public var background: WatermarkBackground
  public var backgroundID: String
  public var cameraRequest: Double

  public init(
    enabled: Bool = false, recording: Bool = false, ownerPID: Int32 = 0,
    style: WatermarkStyle = .badge, background: WatermarkBackground = .none,
    backgroundID: String = "",
    cameraRequest: Double = 0
  ) {
    self.enabled = enabled
    self.recording = recording
    self.ownerPID = ownerPID
    self.style = style
    self.background = background
    self.backgroundID = backgroundID
    self.cameraRequest = cameraRequest
  }

  public static func decode(_ data: Data?) -> AgentState {
    guard let data, let object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    else { return AgentState() }
    return AgentState(
      enabled: object["enabled"] as? Bool ?? false,
      recording: object["recording"] as? Bool ?? false,
      ownerPID: (object["owner_pid"] as? NSNumber)?.int32Value ?? 0,
      style: WatermarkStyle.decode(object["style"]) ?? .badge,
      background: WatermarkBackground.decode(object["background"]) ?? .none,
      backgroundID: object["background_id"] as? String ?? "",
      cameraRequest: (object["camera_request"] as? NSNumber)?.doubleValue ?? 0)
  }

  public func records(isAlive: (Int32) -> Bool) -> Bool {
    enabled && recording && ownerPID > 0 && isAlive(ownerPID)
  }
}
