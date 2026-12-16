import CoreGraphics
import Foundation
import ImageIO

public enum WatermarkBackground: Equatable, Sendable {
  case none
  case blur
  case scene(Scene)
  case image(CGImage)

  public enum Scene: String, CaseIterable, Sendable {
    case studio
    case dusk
    case daylight
  }

  public static let maxImageDataURLLength = 1_500_000
  public static let maxImagePixels = 4096

  public static func == (a: WatermarkBackground, b: WatermarkBackground) -> Bool {
    switch (a, b) {
    case (.none, .none), (.blur, .blur): return true
    case (.scene(let x), .scene(let y)): return x == y
    case (.image(let x), .image(let y)): return x === y
    default: return false
    }
  }

  public var kind: String {
    switch self {
    case .none: return "none"
    case .blur: return "blur"
    case .scene, .image: return "image"
    }
  }

  public static func decode(_ value: Any?) -> WatermarkBackground? {
    guard let object = value as? [String: Any] else { return nil }
    switch object["kind"] as? String {
    case "blur":
      return .blur
    case "image":
      if object["image"] as? String == "custom",
        let image = (object["custom"] as? String).flatMap(decodeImage)
      {
        return .image(image)
      }
      return .scene((object["image"] as? String).flatMap(Scene.init(rawValue:)) ?? .studio)
    default:
      return WatermarkBackground.none
    }
  }

  static func decodeImage(_ dataURL: String) -> CGImage? {
    guard dataURL.count <= maxImageDataURLLength,
      let prefix = ["data:image/jpeg;base64,", "data:image/png;base64,"].first(
        where: dataURL.hasPrefix),
      let data = Data(base64Encoded: String(dataURL.dropFirst(prefix.count))),
      let source = CGImageSourceCreateWithData(data as CFData, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
      image.width <= maxImagePixels, image.height <= maxImagePixels
    else { return nil }
    return image
  }
}
