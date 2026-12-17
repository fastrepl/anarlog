import Foundation

public struct ProtectedOutput: Sendable {
  public static let maxAge: TimeInterval = 1
  static let maxInFlight = 64

  private struct Frame {
    let sequence: UInt64
    let backgroundID: String
    let hidesRoom: Bool
  }

  public private(set) var nextSequence: UInt64
  private var inFlight: [Frame] = []
  private var lastOut: (frame: Frame, at: TimeInterval)?

  public init(firstSequence: UInt64 = UInt64.random(in: 1 << 40..<1 << 52)) {
    nextSequence = firstSequence
  }

  public mutating func enqueued(backgroundID: String, hidesRoom: Bool) {
    inFlight.append(Frame(sequence: nextSequence, backgroundID: backgroundID, hidesRoom: hidesRoom))
    if inFlight.count > Self.maxInFlight { inFlight.removeFirst(inFlight.count - Self.maxInFlight) }
    nextSequence += 1
  }

  public mutating func sent(_ sequence: UInt64, at time: TimeInterval) {
    guard let index = inFlight.firstIndex(where: { $0.sequence == sequence }) else { return }
    lastOut = (inFlight[index], time)
    inFlight.removeFirst(index + 1)
  }

  public static let sequenceNumberKey: CFString? = dlsym(
    UnsafeMutableRawPointer(bitPattern: -2), "kCMIOSampleBufferAttachmentKey_SequenceNumber"
  ).map { $0.assumingMemoryBound(to: CFString.self).pointee }

  public mutating func reset() {
    inFlight.removeAll()
    lastOut = nil
  }

  public func hidesRoom(for backgroundID: String, now: TimeInterval) -> Bool {
    guard !backgroundID.isEmpty, let lastOut else { return false }
    return lastOut.frame.backgroundID == backgroundID && lastOut.frame.hidesRoom
      && now - lastOut.at <= Self.maxAge
  }
}
