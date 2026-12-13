// Throwaway: sends the quit Apple Event (what the Dock's Quit sends) to a pid and prints the
// wall-clock ms just before sending. With "activate", brings the app to the front instead.
import AppKit
let pid = pid_t(CommandLine.arguments[1])!
guard let app = NSRunningApplication(processIdentifier: pid) else { exit(2) }
if CommandLine.arguments.count > 2 {
    app.activate(options: [])
    exit(0)
}
let t0 = Date().timeIntervalSince1970 * 1000
print(String(format: "%.1f", t0))
fflush(stdout)
if !app.terminate() { exit(3) }
