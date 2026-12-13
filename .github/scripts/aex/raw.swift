// Throwaway: can a test dispatch a quit event to a handler that suspends it, then read the reply?
import AppKit
var suspended: NSAppleEventManager.SuspensionID?
final class H: NSObject {
    @objc func quit(_ event: NSAppleEventDescriptor, withReplyEvent reply: NSAppleEventDescriptor) {
        suspended = NSAppleEventManager.shared().suspendCurrentAppleEvent()
        print("suspended:", suspended != nil, "reply type:", reply.descriptorType)
    }
}
let h = H()
let m = NSAppleEventManager.shared()
m.setEventHandler(h, andSelector: #selector(H.quit(_:withReplyEvent:)), forEventClass: AEEventClass(kCoreEventClass), andEventID: AEEventID(kAEQuitApplication))
for errn: Int32? in [-128, nil] {
    let target = NSAppleEventDescriptor(processIdentifier: getpid())
    let event = NSAppleEventDescriptor(eventClass: AEEventClass(kCoreEventClass), eventID: AEEventID(kAEQuitApplication), targetDescriptor: target, returnID: AEReturnID(kAutoGenerateReturnID), transactionID: AETransactionID(kAnyTransactionID))
    let reply = NSAppleEventDescriptor(eventClass: AEEventClass(kCoreEventClass), eventID: AEEventID(kAEAnswer), targetDescriptor: target, returnID: AEReturnID(kAutoGenerateReturnID), transactionID: AETransactionID(kAnyTransactionID))
    var ev = event.aeDesc!.pointee
    var rp = reply.aeDesc!.pointee
    let status = m.dispatchRawAppleEvent(&ev, withRawReply: &rp, handlerRefCon: UnsafeMutableRawPointer(bitPattern: 1)!)
    print("dispatch status:", status)
    guard let id = suspended else { print("nothing suspended"); continue }
    let r = m.replyAppleEvent(forSuspensionID: id)
    if let errn { r.setParam(NSAppleEventDescriptor(int32: errn), forKeyword: keyErrorNumber) }
    let seen = r.paramDescriptor(forKeyword: keyErrorNumber)?.int32Value
    m.resume(withSuspensionID: id)
    suspended = nil
    var code: Int32 = 0
    var actual = 0
    var type: DescType = 0
    let got = AEGetParamPtr(&rp, keyErrorNumber, typeSInt32, &type, &code, MemoryLayout<Int32>.size, &actual)
    print("errn before resume:", seen as Any, "after resume from raw reply: status", got, "code", code)
}
print("done")
