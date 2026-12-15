import CaptureCore
import Foundation

public final class MeetingAXObserver {
  private let queue = DispatchQueue(label: "so.anarlog.meeting-capture.accessibility")
  private let timer: DispatchSourceTimer

  public init(
    processID: Int32, bundleID: String,
    receive: @escaping (MeetingAXResult, Double) -> Void
  ) {
    let reader = MeetingAXReader(processID: processID, bundleID: bundleID)
    timer = DispatchSource.makeTimerSource(queue: queue)
    timer.schedule(deadline: .now(), repeating: .seconds(1), leeway: .milliseconds(100))
    timer.setEventHandler {
      let startedAt = captureHostTime()
      let result: MeetingAXResult =
        MeetingAXAdapter.supports(bundleID: bundleID)
        ? MeetingAXAdapter.project(bundleID: bundleID, snapshot: reader.snapshot())
        : .unknown("unsupported_application")
      receive(result, startedAt)
    }
    timer.resume()
  }

  public func stop() {
    timer.cancel()
    queue.sync {}
  }

  deinit { timer.cancel() }
}
