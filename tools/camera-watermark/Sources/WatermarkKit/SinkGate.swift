import Foundation

public struct SinkGate: Sendable {
  public static var helperSigningID: String { CameraIdentity.helperBundleID }

  public enum Decision: Equatable, Sendable {
    case accept
    case notHelper
    case notOurTeam
    case busy
  }

  public let teamID: String?
  public private(set) var writer: UUID?

  public init(teamID: String?) {
    self.teamID = teamID.flatMap { $0.isEmpty ? nil : $0 }
  }

  public mutating func admit(client: UUID, signingID: String?, clientTeamID: String?) -> Decision {
    guard signingID == Self.helperSigningID else { return .notHelper }
    guard let teamID, clientTeamID == teamID else { return .notOurTeam }
    if let writer, writer != client { return .busy }
    writer = client
    return .accept
  }

  public mutating func release(_ client: UUID?) {
    if client == nil || client == writer { writer = nil }
  }
}

public enum SignedClient {
  public static func signingID(pid: pid_t) -> String? {
    guard isValidlySigned(pid: pid) else { return nil }
    return string(pid: pid, op: csOpsIdentity)
  }

  public static func teamID(pid: pid_t) -> String? {
    guard isValidlySigned(pid: pid) else { return nil }
    return string(pid: pid, op: csOpsTeamID)
  }

  public static func verifiedTeam(pid: pid_t, expected team: String?) -> String? {
    guard let team, isValidlySigned(pid: pid, requiring: csRuntime),
      string(pid: pid, op: csOpsIdentity) == SinkGate.helperSigningID,
      string(pid: pid, op: csOpsTeamID) == team
    else { return nil }
    return team
  }

  private static let csOpsStatus: UInt32 = 0
  private static let csOpsIdentity: UInt32 = 11
  private static let csOpsTeamID: UInt32 = 14
  private static let csValid: UInt32 = 0x1
  private static let csAdhoc: UInt32 = 0x2
  private static let csRuntime: UInt32 = 0x10000
  private static let csLinkerSigned: UInt32 = 0x20000

  private static func isValidlySigned(pid: pid_t, requiring required: UInt32 = 0) -> Bool {
    var flags: UInt32 = 0
    guard csops(pid, csOpsStatus, &flags, MemoryLayout<UInt32>.size) == 0 else { return false }
    return flags & csValid != 0 && flags & (csAdhoc | csLinkerSigned) == 0
      && flags & required == required
  }

  private static func string(pid: pid_t, op: UInt32) -> String? {
    var buffer = [UInt8](repeating: 0, count: 1024)
    guard csops(pid, op, &buffer, buffer.count) == 0 else { return nil }
    let text = String(decoding: buffer.dropFirst(8).prefix { $0 != 0 }, as: UTF8.self)
    return text.isEmpty ? nil : text
  }
}

@_silgen_name("csops")
private func csops(
  _ pid: pid_t, _ ops: UInt32, _ useraddr: UnsafeMutableRawPointer?, _ usersize: Int
)
  -> Int32
