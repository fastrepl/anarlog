import CoreAudio
import Foundation

struct OutputRoute: Equatable {
  var name: String
  var uid: String
  var transport: UInt32
  var dataSource: UInt32?

  var transportCode: String {
    String(
      bytes: [24, 16, 8, 0].map { UInt8(truncatingIfNeeded: transport >> $0) }, encoding: .ascii)
      ?? String(transport)
  }

  var isHeadphones: Bool {
    switch transport {
    case kAudioDeviceTransportTypeBuiltIn:
      return dataSource == Self.headphoneDataSource
        || uid.localizedCaseInsensitiveContains("headphone")
        || name.localizedCaseInsensitiveContains("headphone")
    case kAudioDeviceTransportTypeBluetooth, kAudioDeviceTransportTypeBluetoothLE,
      kAudioDeviceTransportTypeUSB:
      return Self.matches(Self.headphoneName, name) && !Self.matches(Self.speakerName, name)
    default:
      return false
    }
  }

  static let headphoneDataSource: UInt32 = 0x6864_706E

  private static let headphoneName = [
    #"airpods|earpods|beats|\bbose\b.*\bqc|quietcomfort|\bw[hf]-"#,
    #"headset|headphone|earbud|\bbuds|earphone"#,
  ].joined(separator: "|")
  private static let speakerName = #"speak|\bpill\b|soundlink|soundbar|homepod|sonos"#

  private static func matches(_ pattern: String, _ name: String) -> Bool {
    name.range(of: pattern, options: [.regularExpression, .caseInsensitive]) != nil
  }

  static func current() -> OutputRoute? {
    guard let device = defaultOutputDevice() else { return nil }
    return OutputRoute(
      name: string(device, kAudioObjectPropertyName) ?? "",
      uid: string(device, kAudioDevicePropertyDeviceUID) ?? "",
      transport: uint32(device, kAudioDevicePropertyTransportType) ?? 0,
      dataSource: uint32(
        device, kAudioDevicePropertyDataSource, scope: kAudioObjectPropertyScopeOutput))
  }

  static func defaultOutputDevice() -> AudioObjectID? {
    uint32(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice)
      .flatMap { $0 == kAudioObjectUnknown ? nil : $0 }
  }

  private static func address(
    _ selector: AudioObjectPropertySelector, scope: AudioObjectPropertyScope
  ) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(
      mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
  }

  fileprivate static func uint32(
    _ object: AudioObjectID, _ selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal
  ) -> UInt32? {
    var address = address(selector, scope: scope)
    guard AudioObjectHasProperty(object, &address) else { return nil }
    var value: UInt32 = 0
    var size = UInt32(MemoryLayout<UInt32>.size)
    guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value) == noErr else {
      return nil
    }
    return value
  }

  fileprivate static func string(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector)
    -> String?
  {
    var address = address(selector, scope: kAudioObjectPropertyScopeGlobal)
    var value: Unmanaged<CFString>?
    var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
    guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value) == noErr else {
      return nil
    }
    return value?.takeRetainedValue() as String?
  }
}

struct InputDevice: Equatable {
  var id: AudioObjectID
  var uid: String
  var name: String
}

extension InputDevice {
  init?(_ id: AudioObjectID) {
    guard id != kAudioObjectUnknown,
      let uid = OutputRoute.string(id, kAudioDevicePropertyDeviceUID)
    else { return nil }
    self.init(id: id, uid: uid, name: OutputRoute.string(id, kAudioObjectPropertyName) ?? "")
  }

  static func current() -> InputDevice? {
    OutputRoute.uint32(
      AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice
    ).flatMap(InputDevice.init)
  }

  static func inputs(of device: AudioObjectID) -> [AudioObjectID] {
    guard
      OutputRoute.uint32(device, kAudioDevicePropertyTransportType)
        == kAudioDeviceTransportTypeAggregate
    else { return [device] }
    var address = AudioObjectPropertyAddress(
      mSelector: kAudioAggregateDevicePropertyActiveSubDeviceList,
      mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(device, &address, 0, nil, &size) == noErr else {
      return []
    }
    var subDevices = [AudioObjectID](
      repeating: kAudioObjectUnknown, count: Int(size) / MemoryLayout<AudioObjectID>.size)
    guard AudioObjectGetPropertyData(device, &address, 0, nil, &size, &subDevices) == noErr else {
      return []
    }
    return subDevices.prefix(Int(size) / MemoryLayout<AudioObjectID>.size).filter { subDevice in
      var streams = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyStreams, mScope: kAudioObjectPropertyScopeInput,
        mElement: kAudioObjectPropertyElementMain)
      var size: UInt32 = 0
      return AudioObjectGetPropertyDataSize(subDevice, &streams, 0, nil, &size) == noErr
        && size > 0
    }
  }
}

public enum MicrophoneProcessing: String, CaseIterable, Sendable {
  case automatic
  case voice
  case voiceAdvancedDucking = "voice-advanced-ducking"
  case plain

  var advancedDucking: Bool { self == .voiceAdvancedDucking }
}

func microphoneUsesVoiceProcessing(
  on route: OutputRoute?, processing: MicrophoneProcessing = .automatic
) -> Bool {
  switch processing {
  case .automatic: return !(route?.isHeadphones ?? false)
  case .voice, .voiceAdvancedDucking: return true
  case .plain: return false
  }
}

@MainActor
final class OutputRouteWatcher {
  private var listener: AudioObjectPropertyListenerBlock?
  private var watchedDevice: AudioObjectID?
  private var defaultOutput = AudioObjectPropertyAddress(
    mSelector: kAudioHardwarePropertyDefaultOutputDevice, mScope: kAudioObjectPropertyScopeGlobal,
    mElement: kAudioObjectPropertyElementMain)
  private var dataSource = AudioObjectPropertyAddress(
    mSelector: kAudioDevicePropertyDataSource, mScope: kAudioObjectPropertyScopeOutput,
    mElement: kAudioObjectPropertyElementMain)

  func start(_ changed: @escaping @MainActor () -> Void) {
    guard listener == nil else { return }
    let listener: AudioObjectPropertyListenerBlock = { _, _ in
      Task { @MainActor [weak self] in
        guard let self, self.listener != nil else { return }
        self.followDefaultOutput()
        changed()
      }
    }
    self.listener = listener
    AudioObjectAddPropertyListenerBlock(
      AudioObjectID(kAudioObjectSystemObject), &defaultOutput, .main, listener)
    followDefaultOutput()
  }

  private func followDefaultOutput() {
    let device = OutputRoute.defaultOutputDevice()
    guard device != watchedDevice, let listener else { return }
    if let watchedDevice {
      AudioObjectRemovePropertyListenerBlock(watchedDevice, &dataSource, .main, listener)
    }
    watchedDevice = nil
    if let device, AudioObjectHasProperty(device, &dataSource),
      AudioObjectAddPropertyListenerBlock(device, &dataSource, .main, listener) == noErr
    {
      watchedDevice = device
    }
  }

  func stop() {
    guard let listener else { return }
    AudioObjectRemovePropertyListenerBlock(
      AudioObjectID(kAudioObjectSystemObject), &defaultOutput, .main, listener)
    if let watchedDevice {
      AudioObjectRemovePropertyListenerBlock(watchedDevice, &dataSource, .main, listener)
    }
    watchedDevice = nil
    self.listener = nil
  }
}
