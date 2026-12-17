import Foundation

public enum WatermarkMotion {
  public static let loop: Double = 112.0 / 24.0
  public static let dotPeriod: Double = loop / 3
  public static let glowPeriod: Double = loop / 2
  public static let dotMinAlpha: Double = 0.35
  public static let glowMinStrength: Double = 0.55
  public static let imageMinAlpha: Double = 0.75

  public static func dotAlpha(at time: Double) -> Double {
    breath(time, period: dotPeriod, low: dotMinAlpha)
  }

  public static func glowStrength(at time: Double) -> Double {
    breath(time, period: glowPeriod, low: glowMinStrength)
  }

  public static func imageAlpha(at time: Double) -> Double {
    breath(time, period: glowPeriod, low: imageMinAlpha)
  }

  public static func markAccent(at time: Double, along u: Double) -> Double {
    let p = phase(time, period: loop)
    return front(u, progress: (p - 0.05) / 0.4) - front(u, progress: (p - 0.55) / 0.4)
  }

  static func phase(_ time: Double, period: Double) -> Double {
    guard time.isFinite else { return 0 }
    let p = time.truncatingRemainder(dividingBy: period) / period
    return p < 0 ? p + 1 : p
  }

  private static func breath(_ time: Double, period: Double, low: Double) -> Double {
    let wave = (1 + cos(2 * .pi * phase(time, period: period))) / 2
    return low + (1 - low) * wave
  }

  private static func front(_ u: Double, progress: Double) -> Double {
    let width = 0.8
    let position = -width + min(1, max(0, progress)) * (1 + 2 * width)
    return smoothstep((position - u) / width + 0.5)
  }

  private static func smoothstep(_ x: Double) -> Double {
    let t = min(1, max(0, x))
    return t * t * (3 - 2 * t)
  }
}
