// Throwaway macOS probe for the hosted-runner canary: Core Audio devices, TCC preflight,
// microphone capture, a global Core Audio process tap, and an AX tree dump.
import AVFoundation
import ApplicationServices
import CoreAudio
import Foundation

setvbuf(stdout, nil, _IOLBF, 0)

func say(_ line: String) {
  print(line)
  fflush(stdout)
}

func address(
  _ selector: AudioObjectPropertySelector,
  _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal
) -> AudioObjectPropertyAddress {
  AudioObjectPropertyAddress(
    mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
}

let system = AudioObjectID(kAudioObjectSystemObject)

func deviceIDs() -> [AudioObjectID] {
  var where_ = address(kAudioHardwarePropertyDevices)
  var size: UInt32 = 0
  guard AudioObjectGetPropertyDataSize(system, &where_, 0, nil, &size) == noErr, size > 0 else {
    return []
  }
  var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
  guard AudioObjectGetPropertyData(system, &where_, 0, nil, &size, &ids) == noErr else { return [] }
  return ids
}

func text(_ id: AudioObjectID, _ selector: AudioObjectPropertySelector) -> String {
  var where_ = address(selector)
  var value: Unmanaged<CFString>?
  var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
  guard AudioObjectGetPropertyData(id, &where_, 0, nil, &size, &value) == noErr, let value else {
    return "?"
  }
  return value.takeRetainedValue() as String
}

func channels(_ id: AudioObjectID, _ scope: AudioObjectPropertyScope) -> Int {
  var where_ = address(kAudioDevicePropertyStreamConfiguration, scope)
  var size: UInt32 = 0
  guard AudioObjectGetPropertyDataSize(id, &where_, 0, nil, &size) == noErr, size > 0 else {
    return 0
  }
  let raw = UnsafeMutableRawPointer.allocate(
    byteCount: Int(size), alignment: MemoryLayout<AudioBufferList>.alignment)
  defer { raw.deallocate() }
  guard AudioObjectGetPropertyData(id, &where_, 0, nil, &size, raw) == noErr else { return 0 }
  let list = UnsafeMutableAudioBufferListPointer(raw.assumingMemoryBound(to: AudioBufferList.self))
  return list.reduce(0) { $0 + Int($1.mNumberChannels) }
}

func defaultDevice(_ selector: AudioObjectPropertySelector) -> AudioObjectID {
  var where_ = address(selector)
  var id = AudioObjectID(0)
  var size = UInt32(MemoryLayout<AudioObjectID>.size)
  AudioObjectGetPropertyData(system, &where_, 0, nil, &size, &id)
  return id
}

func name(_ id: AudioObjectID) -> String { id == 0 ? "none" : text(id, kAudioObjectPropertyName) }

func devices() {
  let ids = deviceIDs()
  say("device-count=\(ids.count)")
  for id in ids {
    say(
      "device id=\(id) name=\"\(name(id))\" uid=\"\(text(id, kAudioDevicePropertyDeviceUID))\" "
        + "in=\(channels(id, kAudioObjectPropertyScopeInput)) out=\(channels(id, kAudioObjectPropertyScopeOutput))"
    )
  }
  say("default-output=\"\(name(defaultDevice(kAudioHardwarePropertyDefaultOutputDevice)))\"")
  say("default-input=\"\(name(defaultDevice(kAudioHardwarePropertyDefaultInputDevice)))\"")
  say(
    "default-system-output=\"\(name(defaultDevice(kAudioHardwarePropertyDefaultSystemOutputDevice)))\""
  )
}

func setDefault(matching fragment: String) {
  guard let id = deviceIDs().first(where: { name($0).contains(fragment) }) else {
    say("set-default no device matches \"\(fragment)\"")
    exit(2)
  }
  var device = id
  let size = UInt32(MemoryLayout<AudioObjectID>.size)
  var selectors: [(String, AudioObjectPropertySelector)] = []
  if channels(id, kAudioObjectPropertyScopeOutput) > 0 {
    selectors += [
      ("output", kAudioHardwarePropertyDefaultOutputDevice),
      ("system-output", kAudioHardwarePropertyDefaultSystemOutputDevice),
    ]
  }
  if channels(id, kAudioObjectPropertyScopeInput) > 0 {
    selectors.append(("input", kAudioHardwarePropertyDefaultInputDevice))
  }
  for (label, selector) in selectors {
    var where_ = address(selector)
    let status = AudioObjectSetPropertyData(system, &where_, 0, nil, size, &device)
    say("set-default \(label)=\"\(name(id))\" status=\(status)")
  }
}

final class Level: @unchecked Sendable {
  private let lock = NSLock()
  private var buffers = 0
  private var samples = 0
  private var nonzero = 0
  private var peak: Float = 0
  private var squares: Double = 0

  func add(_ data: UnsafePointer<Float>, count: Int) {
    lock.lock()
    defer { lock.unlock() }
    buffers += 1
    samples += count
    for index in 0..<count {
      let value = data[index]
      if value != 0 { nonzero += 1 }
      peak = max(peak, abs(value))
      squares += Double(value * value)
    }
  }

  func report(_ label: String) {
    lock.lock()
    defer { lock.unlock() }
    let rms = samples > 0 ? (squares / Double(samples)).squareRoot() : 0
    func dbfs(_ value: Double) -> String { value > 0 ? String(format: "%.1f", 20 * log10(value)) : "-inf" }
    say(
      "\(label) buffers=\(buffers) samples=\(samples) nonzero=\(nonzero) "
        + "peak=\(String(format: "%.5f", peak)) peak_dbfs=\(dbfs(Double(peak))) "
        + "rms=\(String(format: "%.6f", rms)) rms_dbfs=\(dbfs(rms))")
  }
}

func watchdog(_ seconds: Double) {
  DispatchQueue.global().asyncAfter(deadline: .now() + seconds) {
    say("watchdog: gave up after \(Int(seconds)) s")
    exit(124)
  }
}

typealias Preflight = @convention(c) (CFString, CFDictionary?) -> Int

func preflight() {
  say("ax-trusted=\(AXIsProcessTrusted())")
  let mic = AVCaptureDevice.authorizationStatus(for: .audio)
  let micNames = [0: "notDetermined", 1: "restricted", 2: "denied", 3: "authorized"]
  say("mic-authorization=\(micNames[mic.rawValue] ?? String(mic.rawValue))")
  say("screen-capture-preflight=\(CGPreflightScreenCaptureAccess())")
  guard let handle = dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_NOW),
    let symbol = dlsym(handle, "TCCAccessPreflight")
  else {
    say("tcc-preflight unavailable")
    return
  }
  let call = unsafeBitCast(symbol, to: Preflight.self)
  for service in [
    "kTCCServiceAccessibility", "kTCCServiceMicrophone", "kTCCServiceAudioCapture",
    "kTCCServiceScreenCapture", "kTCCServiceListenEvent",
  ] {
    let result = call(service as CFString, nil)
    let meaning = result == 0 ? "granted" : result == 1 ? "denied" : "unknown"
    say("tcc-preflight \(service)=\(result) (\(meaning))")
  }
}

func microphone(seconds: Double) {
  watchdog(seconds + 30)
  let input = defaultDevice(kAudioHardwarePropertyDefaultInputDevice)
  say("mic-device=\"\(name(input))\"")
  guard input != 0 else {
    say("mic-error no default input device")
    exit(2)
  }
  let engine = AVAudioEngine()
  let node = engine.inputNode
  let format = node.inputFormat(forBus: 0)
  say("mic-format rate=\(format.sampleRate) channels=\(format.channelCount)")
  guard format.channelCount > 0 else {
    say("mic-error input has no channels")
    exit(2)
  }
  let level = Level()
  node.installTap(onBus: 0, bufferSize: 4096, format: format) { buffer, _ in
    guard let data = buffer.floatChannelData else { return }
    for channel in 0..<Int(buffer.format.channelCount) {
      level.add(data[channel], count: Int(buffer.frameLength))
    }
  }
  do { try engine.start() } catch {
    say("mic-error start: \(error)")
    exit(2)
  }
  Thread.sleep(forTimeInterval: seconds)
  engine.stop()
  level.report("mic")
}

func tap(seconds: Double) {
  guard #available(macOS 14.2, *) else {
    say("tap-error needs macOS 14.2")
    exit(2)
  }
  watchdog(seconds + 30)
  let description = CATapDescription(monoGlobalTapButExcludeProcesses: [])
  description.uuid = UUID()
  description.isPrivate = true
  description.muteBehavior = CATapMuteBehavior.unmuted
  var tapID = AudioObjectID(kAudioObjectUnknown)
  var status = AudioHardwareCreateProcessTap(description, &tapID)
  say("tap-create status=\(status) id=\(tapID)")
  guard status == noErr else { exit(2) }
  var formatAddress = address(kAudioTapPropertyFormat)
  var format = AudioStreamBasicDescription()
  var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
  status = AudioObjectGetPropertyData(tapID, &formatAddress, 0, nil, &size, &format)
  say(
    "tap-format status=\(status) rate=\(format.mSampleRate) channels=\(format.mChannelsPerFrame) "
      + "bits=\(format.mBitsPerChannel) flags=\(format.mFormatFlags)")
  let aggregateDescription: [String: Any] = [
    kAudioAggregateDeviceNameKey: "canary tap",
    kAudioAggregateDeviceUIDKey: "canary-tap-\(UUID().uuidString)",
    kAudioAggregateDeviceIsPrivateKey: true,
    kAudioAggregateDeviceTapAutoStartKey: true,
    kAudioAggregateDeviceTapListKey: [
      [kAudioSubTapUIDKey: description.uuid.uuidString, kAudioSubTapDriftCompensationKey: true]
    ],
  ]
  var aggregate = AudioObjectID(kAudioObjectUnknown)
  status = AudioHardwareCreateAggregateDevice(aggregateDescription as CFDictionary, &aggregate)
  say("aggregate-create status=\(status) id=\(aggregate)")
  guard status == noErr else {
    AudioHardwareDestroyProcessTap(tapID)
    exit(2)
  }
  let level = Level()
  var procID: AudioDeviceIOProcID?
  let queue = DispatchQueue(label: "canary.tap")
  say("ioproc-create calling")
  status = AudioDeviceCreateIOProcIDWithBlock(&procID, aggregate, queue) { _, input, _, _, _ in
    let buffers = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: input))
    for buffer in buffers {
      guard let data = buffer.mData else { continue }
      level.add(
        data.assumingMemoryBound(to: Float.self),
        count: Int(buffer.mDataByteSize) / MemoryLayout<Float>.size)
    }
  }
  say("ioproc-create status=\(status)")
  say("device-start calling")
  status = AudioDeviceStart(aggregate, procID)
  say("device-start status=\(status)")
  Thread.sleep(forTimeInterval: seconds)
  AudioDeviceStop(aggregate, procID)
  if let procID { AudioDeviceDestroyIOProcID(aggregate, procID) }
  AudioHardwareDestroyAggregateDevice(aggregate)
  AudioHardwareDestroyProcessTap(tapID)
  level.report("tap")
}

func attribute(_ element: AXUIElement, _ key: String) -> String? {
  var value: CFTypeRef?
  guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success, let value
  else { return nil }
  if let string = value as? String { return string }
  if let number = value as? NSNumber { return number.stringValue }
  return nil
}

func axDump(pid: Int32, seconds: Double, path: String) {
  watchdog(seconds + 60)
  let app = AXUIElementCreateApplication(pid)
  AXUIElementSetMessagingTimeout(app, 5)
  var best: [[String: Any]] = []
  var polls: [Int] = []
  let deadline = Date().addingTimeInterval(seconds)
  while Date() < deadline {
    var nodes: [[String: Any]] = []
    func walk(_ element: AXUIElement, _ depth: Int) {
      guard nodes.count < 5000, depth < 64 else { return }
      var node: [String: Any] = ["depth": depth]
      for (key, attr) in [
        ("role", "AXRole"), ("subrole", "AXSubrole"), ("title", "AXTitle"),
        ("description", "AXDescription"), ("identifier", "AXIdentifier"), ("value", "AXValue"),
      ] {
        if let value = attribute(element, attr) { node[key] = value }
      }
      nodes.append(node)
      var children: CFTypeRef?
      guard
        AXUIElementCopyAttributeValue(element, kAXChildrenAttribute as CFString, &children)
          == .success,
        let list = children as? [AXUIElement]
      else { return }
      for child in list { walk(child, depth + 1) }
    }
    walk(app, 0)
    polls.append(nodes.count)
    say("ax-poll \(polls.count): \(nodes.count) nodes")
    if nodes.count > best.count { best = nodes }
    if polls.count >= 3, nodes.count > 1, polls.suffix(3).allSatisfy({ $0 == nodes.count }) { break }
    Thread.sleep(forTimeInterval: 2)
  }
  let identified = best.filter { ($0["identifier"] as? String)?.isEmpty == false }
  say("ax-nodes=\(best.count) with-identifier=\(identified.count) polls=\(polls)")
  let report: [String: Any] = ["pid": pid, "polls": polls, "nodes": best]
  if let data = try? JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted]) {
    FileManager.default.createFile(atPath: path, contents: data)
  }
}

let arguments = CommandLine.arguments
switch arguments.count > 1 ? arguments[1] : "" {
case "devices": devices()
case "set-default" where arguments.count > 2: setDefault(matching: arguments[2])
case "preflight": preflight()
case "mic": microphone(seconds: Double(arguments.count > 2 ? arguments[2] : "5") ?? 5)
case "tap": tap(seconds: Double(arguments.count > 2 ? arguments[2] : "5") ?? 5)
case "ax-dump" where arguments.count > 3:
  axDump(
    pid: Int32(arguments[2]) ?? 0, seconds: Double(arguments.count > 4 ? arguments[4] : "90") ?? 90,
    path: arguments[3])
default:
  say("usage: canary-probe devices | set-default NAME | preflight | mic SECONDS | tap SECONDS | ax-dump PID OUT.json [SECONDS]")
  exit(64)
}
