import Foundation

public struct MeetingParticipantObservation: Codable, Equatable {
  public let id: String
  public let displayName: String
  public let isLocal: Bool?

  public init(id: String, displayName: String, isLocal: Bool?) {
    self.id = id
    self.displayName = displayName
    self.isLocal = isLocal
  }
}

public struct MeetingObservation: Codable, Equatable {
  public let platform: String
  public let scopeID: String
  public let participants: [MeetingParticipantObservation]
  public let rosterVisible: Bool
  public let participantCount: Int?
  public let speakers: [SpeakerCue]
  public let speakerStatus: String
  public let source: String

  public init(
    platform: String, scopeID: String, participants: [MeetingParticipantObservation],
    speakers: [SpeakerCue], speakerStatus: String, source: String = "accessibility",
    rosterVisible: Bool = false, participantCount: Int? = nil
  ) {
    self.platform = platform
    self.scopeID = scopeID
    self.participants = participants
    self.rosterVisible = rosterVisible
    self.participantCount = participantCount
    self.speakers = speakers
    self.speakerStatus = speakerStatus
    self.source = source
  }
}

public struct SpeakerCue: Codable, Equatable {
  public let platform: String
  public let participantID: String
  public let displayName: String

  public init(platform: String, participantID: String, displayName: String) {
    self.platform = platform
    self.participantID = participantID
    self.displayName = displayName
  }
}
