import AVFoundation
import AudioEngineGuard
import CoreAudio

enum MicrophoneChange: String {
  case configuration = "configuration-changed"
  case input = "input-changed"
  case output = "output-changed"
  case restarted = "audio-service-restarted"
  case stalled
}

struct MicrophoneGraph {
  var format: AVAudioFormat
  var device: InputDevice?
}

struct InputBinding: Equatable {
  var device: AudioObjectID
  var inputs: [AudioObjectID]
  var sampleRate: Double

  func carries(_ input: AudioObjectID) -> Bool { device == input || inputs == [input] }

  func records(_ graph: MicrophoneGraph) -> Bool {
    guard let input = graph.device else { return false }
    return carries(input.id) && sampleRate == graph.format.sampleRate
  }
}

func followInput(
  _ target: InputDevice, binding: () throws -> InputBinding,
  bind: (AudioObjectID) throws -> Void
) throws -> InputDevice {
  if try binding().carries(target.id) { return target }
  try bind(target.id)
  guard try binding().carries(target.id) else {
    throw CaptureError.invalid("The microphone did not open the Mac's default input")
  }
  return target
}

struct MicrophoneBackend {
  var defaultInput: @MainActor () -> InputDevice?
  var outputRoute: @MainActor () -> OutputRoute?
  var binding: @MainActor () -> InputBinding?
  var open:
    @MainActor (
      _ voiceProcessing: Bool, _ deliver: @escaping @Sendable (AVAudioPCMBuffer, Double) -> Void
    ) throws -> MicrophoneGraph
  var start: @MainActor () throws -> Void
  var isRunning: @MainActor () -> Bool
  var close: @MainActor () -> Void
  var voiceProcessingSettings:
    @MainActor () throws -> (duckingLevel: Int, advancedDucking: Bool, agc: Bool)
  var watch: @MainActor (@escaping @MainActor (MicrophoneChange) -> Void) -> @MainActor () -> Void
}

@MainActor
final class VoiceMicrophone {
  private let processing: MicrophoneProcessing
  private let backend: MicrophoneBackend
  private var graph: MicrophoneGraph?
  private var voiceProcessing: Bool?
  private var unwatch: (@MainActor () -> Void)?
  private var watchdog: Task<Void, Never>?
  private let heard = TapClock()
  private var settling = false
  private var stopped = false
  private var configurationRevision = 0
  private var quietSince = 0.0
  private var outlastedChange = false
  private var outputChanged = false
  var settleTime: Duration = .milliseconds(750)
  var stallSeconds = 2.0
  var followSeconds = 0.5

  init(processing: MicrophoneProcessing = .automatic, backend: MicrophoneBackend? = nil) {
    self.processing = processing
    self.backend = backend ?? .engine(advancedDucking: processing.advancedDucking)
  }

  var usesVoiceProcessing: Bool? { graph == nil ? nil : voiceProcessing }

  func start(deviceUID: String, output: AudioOutput) async throws {
    guard backend.defaultInput()?.uid == deviceUID else {
      throw CaptureError.invalid(
        "Choose this microphone as the Mac's default input before recording.")
    }
    settling = true
    unwatch = backend.watch { [weak self] change in self?.changed(change, output: output) }
    watchdog = Task { [weak self] in
      while !Task.isCancelled {
        try? await Task.sleep(for: .milliseconds(250))
        guard let self else { return }
        self.checkProgress(output: output)
      }
    }
    do {
      try await settle(output: output)
      settling = false
    } catch is CancellationError {
      settling = false
      stop()
      throw CancellationError()
    } catch {
      output.microphoneUnavailable(error)
      closeGraph()
      Task { [weak self] in await self?.retry(output: output, reported: true) }
    }
  }

  private func checkProgress(output: AudioOutput) {
    guard !stopped, !settling, let graph else { return }
    if voiceProcessing == false, let binding = backend.binding(), !binding.records(graph) {
      rebuild(outputChanged ? .output : .configuration, output: output)
      return
    }
    guard let last = heard.last, captureHostTime() - last > stallSeconds else { return }
    rebuild(.stalled, output: output)
  }

  private func changed(_ change: MicrophoneChange, output: AudioOutput) {
    guard !stopped else { return }
    switch change {
    case .output:
      if voiceProcessing == false { outputChanged = true }
      guard let mode = voiceProcessing,
        microphoneUsesVoiceProcessing(on: backend.outputRoute(), processing: processing) != mode
      else { return }
    case .input:
      guard voiceProcessing != true, backend.defaultInput()?.id != graph?.device?.id else {
        return
      }
    case .configuration:
      if settling, voiceProcessing == false, !outlastedChange, let graph, backend.isRunning(),
        backend.binding()?.records(graph) == true
      {
        outlastedChange = true
        quietSince = captureHostTime()
        return
      }
    case .restarted, .stalled:
      break
    }
    rebuild(change, output: output)
  }

  private func rebuild(_ reason: MicrophoneChange, output: AudioOutput) {
    configurationRevision += 1
    guard !settling else { return }
    settling = true
    output.microphoneInterrupted(reason: reason.rawValue)
    Task { await retry(output: output, reported: false) }
  }

  private func awaitEngineFollowingDefaultInput() async throws {
    let deadline = captureHostTime() + followSeconds
    while captureHostTime() < deadline, let input = backend.defaultInput(),
      let binding = backend.binding(), binding.device != input.id,
      !binding.inputs.contains(input.id)
    {
      try await Task.sleep(for: .milliseconds(20))
      guard !stopped else { throw CancellationError() }
    }
  }

  private func settle(output: AudioOutput) async throws {
    var failure: Error?
    for attempt in 1...4 {
      try Task.checkCancellation()
      guard !stopped else { throw CancellationError() }
      do {
        closeGraph()
        if voiceProcessing == false,
          !microphoneUsesVoiceProcessing(on: backend.outputRoute(), processing: processing)
        {
          try await awaitEngineFollowingDefaultInput()
        }
        let route = backend.outputRoute()
        let mode = microphoneUsesVoiceProcessing(on: route, processing: processing)
        let tap = heard.restart()
        let graph = try backend.open(mode) { [heard, output] pcm, hostTime in
          guard pcm.frameLength > 0 else { return }
          heard.mark(tap)
          output.appendMicrophone(pcm, hostTime: hostTime)
        }
        self.graph = graph
        voiceProcessing = mode
        outputChanged = false
        outlastedChange = false
        try output.microphoneConfigured(
          graph.format, device: graph.device, voiceProcessing: mode, processing: processing,
          route: route)
        let revision = configurationRevision
        try backend.start()
        quietSince = captureHostTime()
        var left = settleTime
        repeat {
          try await Task.sleep(for: left)
          guard !stopped else { throw CancellationError() }
          left = settleTime - .seconds(captureHostTime() - quietSince)
        } while left > .zero
        if backend.isRunning(), configurationRevision == revision {
          if let last = heard.last, last > quietSince {
            if mode { reportVoiceProcessing(output) }
            return
          }
          failure = CaptureError.invalid("The microphone delivered no audio")
        } else {
          failure = nil
        }
      } catch is CancellationError {
        throw CancellationError()
      } catch {
        failure = error
      }
      try output.microphoneStartupRetry(attempt: attempt, error: failure)
      if failure != nil { try await Task.sleep(for: .milliseconds(500)) }
    }
    throw failure
      ?? CaptureError.invalid("The audio device did not settle. Reconnect it and try again.")
  }

  private func retry(output: AudioOutput, reported: Bool) async {
    defer { settling = false }
    var reported = reported
    while !stopped {
      do {
        try await settle(output: output)
        output.microphoneRecovered(
          deviceUID: graph?.device?.uid, voiceProcessing: voiceProcessing ?? true)
        return
      } catch {
        guard !stopped else { return }
        if !reported { output.microphoneUnavailable(error) }
        reported = true
        closeGraph()
        try? await Task.sleep(for: .seconds(2))
      }
    }
  }

  private func reportVoiceProcessing(_ output: AudioOutput) {
    do {
      let settings = try backend.voiceProcessingSettings()
      output.microphoneVoiceProcessing(
        duckingLevel: settings.duckingLevel, advancedDucking: settings.advancedDucking,
        agc: settings.agc)
    } catch {
      output.microphoneVoiceProcessingUnreadable(error)
    }
  }

  private func closeGraph() {
    backend.close()
    graph = nil
  }

  func stop() {
    stopped = true
    watchdog?.cancel()
    watchdog = nil
    unwatch?()
    unwatch = nil
    closeGraph()
  }
}

private final class TapClock: @unchecked Sendable {
  private let lock = NSLock()
  private var tap = 0
  private var time: Double?

  var last: Double? { lock.withLock { time } }

  func restart() -> Int {
    lock.withLock {
      tap += 1
      time = nil
      return tap
    }
  }

  func mark(_ tap: Int) {
    let now = captureHostTime()
    lock.withLock {
      if tap == self.tap { time = now }
    }
  }
}

extension MicrophoneBackend {
  @MainActor
  static func engine(advancedDucking: Bool) -> MicrophoneBackend {
    let microphone = EngineMicrophone(advancedDucking: advancedDucking)
    return MicrophoneBackend(
      defaultInput: { InputDevice.current() },
      outputRoute: { OutputRoute.current() },
      binding: { try? microphone.binding() },
      open: { try microphone.open(voiceProcessing: $0, deliver: $1) },
      start: { try microphone.engine.guardedStart() },
      isRunning: { microphone.engine.isRunning },
      close: { microphone.clear() },
      voiceProcessingSettings: { try microphone.voiceProcessingSettings() },
      watch: { microphone.watch($0) })
  }
}

@MainActor
private final class EngineMicrophone {
  let engine = AVAudioEngine()
  private let advancedDucking: Bool
  private var voiceProcessing: Bool?
  private var tapped = false
  private var silence: AVAudioSourceNode?

  init(advancedDucking: Bool) {
    self.advancedDucking = advancedDucking
  }

  func open(
    voiceProcessing enabled: Bool,
    deliver: @escaping @Sendable (AVAudioPCMBuffer, Double) -> Void
  ) throws -> MicrophoneGraph {
    clear()
    try useVoiceProcessing(enabled)
    let input = try engine.guardedInputNode()
    let bound = enabled ? nil : try followDefaultInput(input)
    if enabled {
      let format = try microphoneFormat(input)
      let silence = AVAudioSourceNode(format: format) { isSilence, _, _, buffers in
        isSilence.pointee = true
        for buffer in UnsafeMutableAudioBufferListPointer(buffers) {
          if let data = buffer.mData { memset(data, 0, Int(buffer.mDataByteSize)) }
        }
        return noErr
      }
      try engine.guardedAttach(silence)
      self.silence = silence
      try engine.guardedConnect(silence, to: engine.outputNode, format: format)
    }
    let format = try microphoneFormat(input)
    try input.guardedInstallTap(onBus: 0, bufferSize: 1024, format: format) { pcm, time in
      guard time.isHostTimeValid else { return }
      deliver(pcm, AVAudioTime.seconds(forHostTime: time.hostTime))
    }
    tapped = true
    return MicrophoneGraph(format: format, device: enabled ? InputDevice.current() : bound)
  }

  private func followDefaultInput(_ input: AVAudioInputNode) throws -> InputDevice {
    guard let target = InputDevice.current() else {
      throw CaptureError.invalid("No microphone is available")
    }
    guard let unit = input.audioUnit else { return target }
    return try followInput(target, binding: { try binding(input) }) { device in
      var id = device
      let status = AudioUnitSetProperty(
        unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id,
        UInt32(MemoryLayout<AudioObjectID>.size))
      guard status == noErr else {
        throw CoreAudioError(call: "Opening the default input", status: status)
      }
    }
  }

  func binding() throws -> InputBinding {
    try binding(engine.guardedInputNode())
  }

  private func binding(_ input: AVAudioInputNode) throws -> InputBinding {
    guard let unit = input.audioUnit else {
      throw CaptureError.invalid("The microphone has no input unit")
    }
    let device = try boundDevice(unit)
    return InputBinding(
      device: device, inputs: InputDevice.inputs(of: device),
      sampleRate: try input.guardedInputFormat(forBus: 0).sampleRate)
  }

  private func boundDevice(_ unit: AudioUnit) throws -> AudioObjectID {
    var id = AudioObjectID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout<AudioObjectID>.size)
    let status = AudioUnitGetProperty(
      unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id, &size)
    guard status == noErr else {
      throw CoreAudioError(call: "Reading the microphone's device", status: status)
    }
    return id
  }

  private func useVoiceProcessing(_ enabled: Bool) throws {
    guard enabled != voiceProcessing else { return }
    voiceProcessing = nil
    try engine.guardedInputNode().guardedSetVoiceProcessing(
      enabled, advancedDucking: advancedDucking)
    voiceProcessing = enabled
  }

  private func microphoneFormat(_ input: AVAudioInputNode) throws -> AVAudioFormat {
    let side =
      voiceProcessing == true
      ? try input.guardedOutputFormat(forBus: 0) : try input.guardedInputFormat(forBus: 0)
    guard
      let format = AVAudioFormat(standardFormatWithSampleRate: side.sampleRate, channels: 1),
      format.sampleRate > 0
    else {
      throw CaptureError.invalid("The microphone has no usable audio format")
    }
    return format
  }

  func voiceProcessingSettings() throws -> (duckingLevel: Int, advancedDucking: Bool, agc: Bool) {
    var ducking = AVAudioVoiceProcessingOtherAudioDuckingConfiguration()
    var agc: ObjCBool = false
    try engine.guardedInputNode().guardedReadVoiceProcessing(ducking: &ducking, agc: &agc)
    return (ducking.duckingLevel.rawValue, ducking.enableAdvancedDucking.boolValue, agc.boolValue)
  }

  func clear() {
    try? engine.guardedStop()
    if tapped {
      try? engine.guardedInputNode().guardedRemoveTap(onBus: 0)
      tapped = false
    }
    if let silence {
      try? engine.guardedDetach(silence)
      self.silence = nil
    }
  }

  func watch(_ changed: @escaping @MainActor (MicrophoneChange) -> Void) -> @MainActor () -> Void {
    let observer = NotificationCenter.default.addObserver(
      forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
    ) { _ in
      Task { @MainActor in changed(.configuration) }
    }
    let route = OutputRouteWatcher()
    route.start { changed(.output) }
    let system = AudioObjectID(kAudioObjectSystemObject)
    let watched: [(AudioObjectPropertySelector, MicrophoneChange)] = [
      (kAudioHardwarePropertyDefaultInputDevice, .input),
      (kAudioHardwarePropertyServiceRestarted, .restarted),
    ]
    let listeners = watched.map { selector, change in
      let listener: AudioObjectPropertyListenerBlock = { _, _ in
        Task { @MainActor in changed(change) }
      }
      var address = AudioObjectPropertyAddress(
        mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain)
      AudioObjectAddPropertyListenerBlock(system, &address, .main, listener)
      return (address, listener)
    }
    return {
      NotificationCenter.default.removeObserver(observer)
      route.stop()
      for (address, listener) in listeners {
        var address = address
        AudioObjectRemovePropertyListenerBlock(system, &address, .main, listener)
      }
    }
  }
}
