public struct FeedState: Equatable, Sendable {
  public var recording: Bool
  public var consumers: [String]

  public init(recording: Bool = false, consumers: [String] = []) {
    self.recording = recording
    self.consumers = consumers
  }

  public var capturesCamera: Bool { !consumers.isEmpty }
  public var showsBadge: Bool { recording && capturesCamera }
}
