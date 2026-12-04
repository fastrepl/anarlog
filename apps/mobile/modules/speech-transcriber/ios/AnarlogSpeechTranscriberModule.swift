import BackgroundTasks
import ExpoModulesCore
import Speech
import UIKit

public class AnarlogSpeechTranscriberModule: Module {
  public func definition() -> ModuleDefinition {
    Name("AnarlogSpeechTranscriber")

    OnCreate {
      DispatchQueue.main.async {
        ContinuedTranscription.shared.activate()
      }
    }

    Function("isAvailable") { () -> Bool in
      guard #available(iOS 26.0, *) else { return false }
      return SpeechTranscriber.isAvailable
    }

    AsyncFunction("assetState") { (language: String) async -> String in
      guard #available(iOS 26.0, *) else {
        return encodeSpeechJSON(SpeechAssetState(locale: nil, status: "unsupported"))
      }
      return encodeSpeechJSON(await SpeechTranscriberEngine.shared.assetState(language: language))
    }

    AsyncFunction("downloadAssets") { (language: String) async throws in
      guard #available(iOS 26.0, *) else {
        throw SpeechTranscriberException(SpeechTranscriberEngineError.unavailable)
      }
      do {
        try await SpeechTranscriberEngine.shared.download(language: language)
      } catch {
        throw SpeechTranscriberException(error)
      }
    }

    // The job keeps its background runtime after transcribeFile returns, until
    // the app has saved the transcript and calls finishTranscription.
    AsyncFunction("transcribeFile") {
      (uri: String, language: String, job: String) async throws -> String in
      guard #available(iOS 26.0, *) else {
        throw SpeechTranscriberException(SpeechTranscriberEngineError.unavailable)
      }
      let url = uri.hasPrefix("file://") ? URL(string: uri) : URL(fileURLWithPath: uri)
      guard let url else {
        throw SpeechTranscriberException(
          SpeechTranscriberEngineError.failed("The recording couldn't be opened for transcription.")
        )
      }
      let task = Task {
        try await SpeechTranscriberEngine.shared.transcribe(url: url, language: language) {
          fraction in
          DispatchQueue.main.async {
            ContinuedTranscription.shared.update(job, fraction: fraction)
          }
        }
      }
      await MainActor.run {
        ContinuedTranscription.shared.begin(job) { task.cancel() }
      }
      do {
        return encodeSpeechJSON(try await task.value)
      } catch {
        DispatchQueue.main.async { ContinuedTranscription.shared.end(job) }
        throw SpeechTranscriberException(error)
      }
    }

    Function("finishTranscription") { (job: String) in
      DispatchQueue.main.async { ContinuedTranscription.shared.end(job) }
    }
  }
}

final class SpeechTranscriberException: Exception {
  init(_ error: Error) {
    let engineError =
      error as? SpeechTranscriberEngineError ?? .failed(error.localizedDescription)
    super.init(
      name: "SpeechTranscriberException",
      description: engineError.message,
      code: engineError.code
    )
  }
}

// Keeps on-device transcription running when the person leaves the app, under a
// BGContinuedProcessingTask whose Live Activity shows progress and can be
// cancelled. A cancelled or expired task stops the work; the recording stays
// pending and transcribes again the next time the app is active.
// All state is confined to the main queue.
private final class ContinuedTranscription {
  static let shared = ContinuedTranscription()

  private let title = "Transcribing your recording"
  private let subtitle = "On this iPhone"
  private var observers: [NSObjectProtocol] = []
  private var jobs: [String: (fraction: Double, cancel: () -> Void)] = [:]
  private var continuedTask: BGTask?
  private var submittedIdentifier: String?

  func activate() {
    guard observers.isEmpty else { return }
    observers = [
      NotificationCenter.default.addObserver(
        forName: UIApplication.willResignActiveNotification,
        object: nil,
        queue: .main
      ) { [weak self] _ in
        // Continued processing requests must be submitted while the app is
        // still in the foreground.
        guard let self, !self.jobs.isEmpty else { return }
        if #available(iOS 26.0, *) { self.submit() }
      }
    ]
  }

  func begin(_ job: String, cancel: @escaping () -> Void) {
    jobs[job] = (0, cancel)
    reportProgress()
    // Submit while the app is still in the foreground. The resign-active
    // observer can run before this job begins, and it retries a failed submit.
    if #available(iOS 26.0, *), UIApplication.shared.applicationState != .background {
      submit()
    }
  }

  func update(_ job: String, fraction: Double) {
    guard let current = jobs[job] else { return }
    jobs[job] = (max(current.fraction, fraction), current.cancel)
    reportProgress()
  }

  func end(_ job: String) {
    guard jobs.removeValue(forKey: job) != nil else { return }
    guard jobs.isEmpty else {
      reportProgress()
      return
    }
    if let identifier = submittedIdentifier {
      submittedIdentifier = nil
      BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: identifier)
    }
    finish(success: true)
  }

  @available(iOS 26.0, *)
  private func submit() {
    guard continuedTask == nil, submittedIdentifier == nil,
      let bundleIdentifier = Bundle.main.bundleIdentifier
    else { return }
    let identifier = "\(bundleIdentifier).transcription.\(UUID().uuidString)"
    let registered = BGTaskScheduler.shared.register(
      forTaskWithIdentifier: identifier,
      using: .main
    ) { [weak self] task in
      guard let self, let task = task as? BGContinuedProcessingTask else {
        task.setTaskCompleted(success: false)
        return
      }
      self.start(task)
    }
    guard registered else { return }
    let request = BGContinuedProcessingTaskRequest(
      identifier: identifier,
      title: title,
      subtitle: subtitle
    )
    request.strategy = .fail
    do {
      try BGTaskScheduler.shared.submit(request)
      submittedIdentifier = identifier
    } catch {
      submittedIdentifier = nil
    }
  }

  @available(iOS 26.0, *)
  private func start(_ task: BGContinuedProcessingTask) {
    if submittedIdentifier == task.identifier { submittedIdentifier = nil }
    guard !jobs.isEmpty else {
      task.setTaskCompleted(success: true)
      return
    }
    continuedTask = task
    task.expirationHandler = { [weak self, weak task] in
      DispatchQueue.main.async {
        // Skip if this task already finished; later jobs belong to a newer task.
        guard let self, let task, self.continuedTask === task else { return }
        self.jobs.values.forEach { $0.cancel() }
        self.finish(success: false)
      }
    }
    task.progress.totalUnitCount = 1000
    reportProgress()
  }

  private func reportProgress() {
    guard #available(iOS 26.0, *),
      let task = continuedTask as? BGContinuedProcessingTask, !jobs.isEmpty
    else { return }
    let fraction = jobs.values.map(\.fraction).reduce(0, +) / Double(jobs.count)
    task.progress.completedUnitCount = max(
      task.progress.completedUnitCount,
      Int64(fraction * Double(task.progress.totalUnitCount))
    )
  }

  private func finish(success: Bool) {
    guard let task = continuedTask else { return }
    continuedTask = nil
    if #available(iOS 26.0, *), success, let continued = task as? BGContinuedProcessingTask {
      continued.progress.completedUnitCount = continued.progress.totalUnitCount
    }
    task.setTaskCompleted(success: success)
  }
}
