import AVFoundation
import Foundation
import Speech

// Platform-neutral port of crates/transcribe-speechanalyzer's file transcription
// and asset handling. It only imports Foundation, AVFoundation and Speech so the
// same file also compiles for macOS.

enum SpeechTranscriberEngineError: Error {
  case unavailable
  case languageUnsupported(String)
  case assetsNotInstalled(String)
  case cancelled
  case failed(String)

  var code: String {
    switch self {
    case .unavailable: return "on_device_unavailable"
    case .languageUnsupported: return "on_device_language_unsupported"
    case .assetsNotInstalled: return "on_device_assets_missing"
    case .cancelled: return "on_device_cancelled"
    case .failed: return "on_device_failed"
    }
  }

  var message: String {
    switch self {
    case .unavailable:
      return "On-device transcription isn't available on this device."
    case .languageUnsupported(let language):
      return "On-device transcription doesn't support \(language)."
    case .assetsNotInstalled(let locale):
      return "The on-device speech model for \(locale) isn't downloaded yet."
    case .cancelled:
      return "On-device transcription was stopped before it finished."
    case .failed(let message):
      return message
    }
  }
}

struct SpeechAssetState: Codable {
  var locale: String?
  var status: String
  var progress: Double? = nil
  var totalBytes: Int64? = nil
  var completedBytes: Int64? = nil
  var error: String? = nil
}

struct SpeechWord: Codable {
  var text: String
  var start: Double
  var end: Double
}

struct SpeechFileTranscription: Codable {
  var locale: String
  var durationSeconds: Double
  var text: String
  var words: [SpeechWord]
}

func encodeSpeechJSON<T: Encodable>(_ value: T) -> String {
  guard let data = try? JSONEncoder().encode(value),
    let string = String(data: data, encoding: .utf8)
  else { return "{}" }
  return string
}

@available(iOS 26.0, macOS 26.0, *)
private func makeTranscriber(locale: Locale) -> SpeechTranscriber {
  SpeechTranscriber(
    locale: locale,
    transcriptionOptions: [],
    reportingOptions: [],
    attributeOptions: [.audioTimeRange]
  )
}

// An asset download reports byte counts once its Progress is a determinate file
// operation. Anything smaller than a megabyte is a unit count, not a size.
private func byteCounts(_ progress: Progress) -> (total: Int64, completed: Int64)? {
  guard progress.kind == .file, !progress.isIndeterminate,
    progress.totalUnitCount >= 1_000_000
  else { return nil }
  return (progress.totalUnitCount, progress.completedUnitCount)
}

@available(iOS 26.0, macOS 26.0, *)
actor SpeechTranscriberEngine {
  static let shared = SpeechTranscriberEngine()

  private var downloads: [String: AssetInstallationRequest] = [:]
  private var downloadErrors: [String: String] = [:]

  /// `supportedLocale(equivalentTo:)` echoes some unsupported tags back (it answers
  /// nl-BE for Dutch), so its answer is only trusted when `supportedLocales` has it.
  func resolveLocale(_ language: String) async -> Locale? {
    guard SpeechTranscriber.isAvailable else { return nil }
    let trimmed = language.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty,
      let candidate = await SpeechTranscriber.supportedLocale(
        equivalentTo: Locale(identifier: trimmed))
    else { return nil }
    let tag = candidate.identifier(.bcp47).lowercased()
    let supported = await SpeechTranscriber.supportedLocales
    return supported.contains { $0.identifier(.bcp47).lowercased() == tag } ? candidate : nil
  }

  func assetState(language: String) async -> SpeechAssetState {
    guard let locale = await resolveLocale(language) else {
      return SpeechAssetState(locale: nil, status: "unsupported")
    }
    let tag = locale.identifier(.bcp47)
    if let request = downloads[tag] {
      let progress = request.progress
      let bytes = byteCounts(progress)
      return SpeechAssetState(
        locale: tag,
        status: "downloading",
        progress: progress.isIndeterminate ? nil : min(1, progress.fractionCompleted),
        totalBytes: bytes?.total,
        completedBytes: bytes?.completed
      )
    }
    let transcriber = makeTranscriber(locale: locale)
    switch await AssetInventory.status(forModules: [transcriber]) {
    case .installed:
      return SpeechAssetState(locale: tag, status: "installed")
    case .downloading:
      return SpeechAssetState(locale: tag, status: "downloading")
    case .unsupported:
      return SpeechAssetState(locale: nil, status: "unsupported")
    case .supported:
      // Asking for the installation request doesn't start the download, and its
      // Progress may already carry the download size.
      let request = try? await AssetInventory.assetInstallationRequest(supporting: [transcriber])
      let bytes = request.flatMap { byteCounts($0.progress) }
      return SpeechAssetState(
        locale: tag,
        status: "not_installed",
        totalBytes: bytes?.total,
        error: downloadErrors[tag]
      )
    @unknown default:
      return SpeechAssetState(locale: tag, status: "not_installed")
    }
  }

  func download(language: String) async throws {
    guard SpeechTranscriber.isAvailable else { throw SpeechTranscriberEngineError.unavailable }
    guard let locale = await resolveLocale(language) else {
      throw SpeechTranscriberEngineError.languageUnsupported(language)
    }
    let tag = locale.identifier(.bcp47)
    guard downloads[tag] == nil else { return }
    let transcriber = makeTranscriber(locale: locale)
    downloadErrors[tag] = nil
    do {
      try await reserve(locale)
      guard
        let request = try await AssetInventory.assetInstallationRequest(supporting: [transcriber])
      else { return }
      downloads[tag] = request
      defer { downloads[tag] = nil }
      try await request.downloadAndInstall()
      // downloadAndInstall() can return after queueing, so wait for the install.
      for _ in 0..<1200 {
        switch await AssetInventory.status(forModules: [transcriber]) {
        case .installed:
          return
        case .unsupported:
          throw SpeechTranscriberEngineError.languageUnsupported(language)
        default:
          try await Task.sleep(nanoseconds: 500_000_000)
        }
      }
      throw SpeechTranscriberEngineError.failed("The speech model download didn't finish.")
    } catch {
      downloadErrors[tag] = error.localizedDescription
      throw error
    }
  }

  /// `maximumReservedLocales` is a hard cap, so release another of this app's
  /// locales to make room.
  private func reserve(_ locale: Locale) async throws {
    let tag = locale.identifier(.bcp47)
    let reserved = await AssetInventory.reservedLocales
    if reserved.contains(where: { $0.identifier(.bcp47) == tag }) { return }
    if reserved.count >= AssetInventory.maximumReservedLocales,
      let evictable = reserved.first(where: { $0.identifier(.bcp47) != tag })
    {
      _ = await AssetInventory.release(reservedLocale: evictable)
    }
    _ = try await AssetInventory.reserve(locale: locale)
  }

  /// Final results only: per-word timings exist on finalized results.
  func transcribe(
    url: URL,
    language: String,
    onProgress: @escaping @Sendable (Double) -> Void
  ) async throws -> SpeechFileTranscription {
    guard SpeechTranscriber.isAvailable else { throw SpeechTranscriberEngineError.unavailable }
    guard let locale = await resolveLocale(language) else {
      throw SpeechTranscriberEngineError.languageUnsupported(language)
    }
    let tag = locale.identifier(.bcp47)
    let transcriber = makeTranscriber(locale: locale)
    guard await AssetInventory.status(forModules: [transcriber]) == .installed else {
      throw SpeechTranscriberEngineError.assetsNotInstalled(tag)
    }

    let file: AVAudioFile
    do {
      file = try AVAudioFile(forReading: url)
    } catch {
      throw SpeechTranscriberEngineError.failed(
        "The recording couldn't be opened for transcription.")
    }
    let duration = Double(file.length) / file.processingFormat.sampleRate
    let analyzer = SpeechAnalyzer(modules: [transcriber])
    let collector = Task { () throws -> ([String], [SpeechWord]) in
      var texts: [String] = []
      var words: [SpeechWord] = []
      for try await result in transcriber.results where result.isFinal {
        texts.append(String(result.text.characters))
        for run in result.text.runs {
          guard let range = run.audioTimeRange else { continue }
          let word = String(result.text[run.range].characters)
            .trimmingCharacters(in: .whitespacesAndNewlines)
          guard !word.isEmpty else { continue }
          words.append(
            SpeechWord(
              text: word,
              start: range.start.seconds,
              end: (range.start + range.duration).seconds
            ))
        }
        if duration > 0 {
          onProgress(min(1, (result.range.start + result.range.duration).seconds / duration))
        }
      }
      return (texts, words)
    }

    do {
      try await withTaskCancellationHandler {
        _ = try await analyzer.analyzeSequence(from: file)
        try Task.checkCancellation()
        try await analyzer.finalizeAndFinishThroughEndOfInput()
      } onCancel: {
        Task { await analyzer.cancelAndFinishNow() }
      }
      let (texts, words) = try await collector.value
      onProgress(1)
      return SpeechFileTranscription(
        locale: tag,
        durationSeconds: duration,
        text: texts.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines),
        words: words
      )
    } catch {
      collector.cancel()
      if Task.isCancelled || error is CancellationError {
        throw SpeechTranscriberEngineError.cancelled
      }
      if let engineError = error as? SpeechTranscriberEngineError { throw engineError }
      throw SpeechTranscriberEngineError.failed(error.localizedDescription)
    }
  }
}
