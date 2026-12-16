import CoreImage
import CoreVideo
import Foundation

public final class Compositor {
  public static let segmentation = "balanced"

  private let context = CIContext(options: [.cacheIntermediates: false])
  private var pool: CVPixelBufferPool?
  private let segmenter: PersonSegmenter
  private var backdrop: (key: WatermarkBackground, image: CIImage)?

  public static let segmentationInterval = 2

  public init(
    segmentation: String = Compositor.segmentation,
    segmentationInterval: Int = Compositor.segmentationInterval
  ) {
    segmenter = PersonSegmenter(
      quality: PersonSegmenter.Quality(rawValue: segmentation) ?? .balanced,
      interval: segmentationInterval)
    let attributes: [CFString: Any] = [
      kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
      kCVPixelBufferWidthKey: CameraIdentity.width,
      kCVPixelBufferHeightKey: CameraIdentity.height,
      kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
    ]
    CVPixelBufferPoolCreate(kCFAllocatorDefault, nil, attributes as CFDictionary, &pool)
  }

  public func compose(
    _ image: CIImage, overlay: WatermarkStyle?, background: WatermarkBackground = .none,
    time: Double = 0
  ) -> CVPixelBuffer? {
    guard let output = makeBuffer() else { return nil }
    let target = CGRect(x: 0, y: 0, width: CameraIdentity.width, height: CameraIdentity.height)
    let space = CGColorSpace(name: CGColorSpace.sRGB)
    let filled = Self.fill(image, target.size)
    if background == .none {
      context.render(filled, to: output, bounds: target, colorSpace: space)
    } else {
      guard let frame = makeBuffer() else { return nil }
      context.render(filled, to: frame, bounds: target, colorSpace: space)
      let camera = CIImage(cvPixelBuffer: frame)
      let mask = segmenter.mask(frame)
      let behind = self.behind(camera, background, mask: mask)
      let composed =
        mask.map {
          camera.applyingFilter(
            "CIBlendWithMask",
            parameters: [kCIInputBackgroundImageKey: behind, kCIInputMaskImageKey: $0])
        } ?? behind
      context.render(composed, to: output, bounds: target, colorSpace: space)
    }
    if let overlay {
      Watermark.withContext(on: output) { ctx, size in
        Watermark.draw(overlay, in: ctx, frame: size, time: time)
      }
    }
    return output
  }

  private func makeBuffer() -> CVPixelBuffer? {
    var buffer: CVPixelBuffer?
    if let pool { CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &buffer) }
    return buffer
  }

  static let blurRadius: Double = 0.03

  private func behind(_ camera: CIImage, _ background: WatermarkBackground, mask: CIImage?)
    -> CIImage
  {
    let extent = camera.extent
    switch background {
    case .none:
      return camera
    case .blur:
      let sigma = extent.height * Self.blurRadius
      guard let mask else {
        return camera.clampedToExtent().applyingGaussianBlur(sigma: sigma).cropped(to: extent)
      }
      let room = CIImage(color: .clear).cropped(to: extent).applyingFilter(
        "CIBlendWithMask",
        parameters: [kCIInputBackgroundImageKey: camera, kCIInputMaskImageKey: mask])
      return room.clampedToExtent().applyingGaussianBlur(sigma: sigma).cropped(to: extent)
        .unpremultiplyingAlpha().settingAlphaOne(in: extent)
    case .scene(let scene):
      return Self.fill(BackgroundScene.image(scene), extent.size)
    case .image(let image):
      if let backdrop, backdrop.key == background { return backdrop.image }
      let filled = Self.fill(CIImage(cgImage: image), extent.size)
      let image =
        context.createCGImage(filled, from: filled.extent).map { CIImage(cgImage: $0) } ?? filled
      backdrop = (background, image)
      return image
    }
  }

  static func fill(_ image: CIImage, _ size: CGSize) -> CIImage {
    let extent = image.extent
    let scale = max(size.width / extent.width, size.height / extent.height)
    let scaled = image.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
    let dx = (scaled.extent.width - size.width) / 2 + scaled.extent.minX
    let dy = (scaled.extent.height - size.height) / 2 + scaled.extent.minY
    return scaled.transformed(by: CGAffineTransform(translationX: -dx, y: -dy))
      .cropped(to: CGRect(origin: .zero, size: size))
  }

  public func png(_ frame: CVPixelBuffer, size: CGSize? = nil) -> Data? {
    var image = CIImage(cvPixelBuffer: frame)
    if let size, size.width > 0, size.height > 0 { image = Self.scaled(image, to: size) }
    guard let space = CGColorSpace(name: CGColorSpace.sRGB) else { return nil }
    return context.pngRepresentation(of: image, format: .RGBA8, colorSpace: space)
  }

  static func scaled(_ image: CIImage, to size: CGSize) -> CIImage {
    let scale = min(size.width / image.extent.width, size.height / image.extent.height)
    guard scale != 1 else { return image }
    return image.applyingFilter(
      "CILanczosScaleTransform", parameters: [kCIInputScaleKey: scale, kCIInputAspectRatioKey: 1])
  }
}
