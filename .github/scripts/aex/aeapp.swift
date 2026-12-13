// Throwaway: how macOS answers a suspended quit Apple Event.
import AppKit
let mode = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "exit"
func now() -> Double { Date().timeIntervalSince1970 * 1000 }
final class H: NSObject {
    @objc func quit(_ event: NSAppleEventDescriptor, withReplyEvent reply: NSAppleEventDescriptor) {
        let m = NSAppleEventManager.shared()
        guard let id = m.suspendCurrentAppleEvent() else { print("no suspension"); fflush(stdout); return }
        print(String(format: "%.1f suspended", now())); fflush(stdout)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
            switch mode {
            case "cancel":
                m.replyAppleEvent(forSuspensionID: id).setParam(NSAppleEventDescriptor(int32: -128), forKeyword: keyErrorNumber)
                m.resume(withSuspensionID: id)
                print(String(format: "%.1f resumed cancel", now())); fflush(stdout)
            case "success":
                m.resume(withSuspensionID: id)
                print(String(format: "%.1f resumed success; exiting", now())); fflush(stdout)
                exit(0)
            case "terminate":
                print(String(format: "%.1f NSApp.terminate without resume", now())); fflush(stdout)
                NSApp.terminate(nil)
            default:
                print(String(format: "%.1f exit without resume", now())); fflush(stdout)
                exit(0)
            }
        }
    }
}
final class D: NSObject, NSApplicationDelegate {
    let h = H()
    func applicationDidFinishLaunching(_ note: Notification) {
        NSAppleEventManager.shared().setEventHandler(h, andSelector: #selector(H.quit(_:withReplyEvent:)), forEventClass: AEEventClass(kCoreEventClass), andEventID: AEEventID(kAEQuitApplication))
        print("ready"); fflush(stdout)
    }
}
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let d = D()
app.delegate = d
app.run()
