// Holds the default input device open for a while, as an app in a call does, so the app under test
// can see another process on the microphone.
//
//   swift hold-mic.swift <seconds>
import AVFoundation
import Foundation

let seconds = Double(CommandLine.arguments.dropFirst().first ?? "60") ?? 60
let engine = AVAudioEngine()
let input = engine.inputNode
let format = input.inputFormat(forBus: 0)
print("input format: \(format)")
if format.channelCount == 0 {
  print("no input channels")
  exit(1)
}
input.installTap(onBus: 0, bufferSize: 1024, format: format) { _, _ in }
do {
  try engine.start()
  print("holding the microphone for \(seconds)s")
} catch {
  print("cannot start the input: \(error)")
  exit(1)
}
fflush(stdout)
RunLoop.main.run(until: Date().addingTimeInterval(seconds))
