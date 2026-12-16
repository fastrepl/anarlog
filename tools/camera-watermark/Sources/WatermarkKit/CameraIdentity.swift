import Foundation

public enum CameraIdentity {
  public static let deviceName = "Anarlog Camera"
  public static let manufacturer = "Anarlog"
  public static let deviceUUID = UUID(uuidString: "78AA3D1F-B9DC-489A-BADC-CEBC44DC663A")!
  public static let sourceStreamUUID = UUID(uuidString: "07D66AE4-213E-4580-B02F-E11F50F1C3A8")!
  public static let sinkStreamUUID = UUID(uuidString: "36C4BA44-F80D-4876-A513-A5B0C1280E33")!

  public static let helperBundleID = "so.anarlog.camera"
  public static let extensionBundleID = "so.anarlog.camera.extension"

  public static let consumersPropertyName = "4cc_cnsm_glob_0000"
  public static let consumersSelector = fourCC("cnsm")

  public static let outputReceiptsPropertyName = "4cc_orcp_glob_0000"
  public static let outputReceiptsSelector = fourCC("orcp")
  public static let outputReceiptsValue = "sent"

  public static let width = 1280
  public static let height = 720
  public static let framesPerSecond: Int32 = 30

  public static let liveFrameMaxAge: TimeInterval = 0.5

  public static let virtualTransportType = Int32(bitPattern: fourCC("virt"))

  public static func canWrap(deviceName: String, transportType: Int32) -> Bool {
    deviceName != Self.deviceName && transportType != virtualTransportType
  }
}

public func fourCC(_ code: String) -> UInt32 {
  code.utf8.reduce(0) { ($0 << 8) | UInt32($1) }
}

public enum ConsumerList {
  public static func encode(_ signingIDs: [String]) -> String {
    signingIDs.joined(separator: "\n")
  }

  public static func decode(_ value: String) -> [String] {
    value.split(separator: "\n").map(String.init).filter { !$0.isEmpty }
  }
}
