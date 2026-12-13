// Prints an image's mean luma (0-255), so titlebar-check.sh can tell a dark-appearance shot from a
// light one.
//
//   swift luma.swift <png>
import CoreGraphics
import Foundation
import ImageIO

let url = URL(fileURLWithPath: CommandLine.arguments[1])
guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
  let image = CGImageSourceCreateImageAtIndex(source, 0, nil)
else {
  FileHandle.standardError.write("cannot read \(url.path)\n".data(using: .utf8)!)
  exit(1)
}
let side = 64
var pixels = [UInt8](repeating: 0, count: side * side * 4)
let context = CGContext(
  data: &pixels, width: side, height: side, bitsPerComponent: 8, bytesPerRow: side * 4,
  space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
context.interpolationQuality = .medium
context.draw(image, in: CGRect(x: 0, y: 0, width: side, height: side))
var total = 0.0
for i in stride(from: 0, to: pixels.count, by: 4) {
  total += 0.2126 * Double(pixels[i]) + 0.7152 * Double(pixels[i + 1]) + 0.0722 * Double(pixels[i + 2])
}
print(Int(total / Double(side * side)))
