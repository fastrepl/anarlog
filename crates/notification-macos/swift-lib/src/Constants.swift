import Cocoa

enum Layout {
  static let notificationWidth: CGFloat = 360
  static let notificationHeight: CGFloat = 64
  static let compactFooterHeight: CGFloat = 28
  static let compactIconContainerSize: CGFloat = 36
  static let compactIconSize: CGFloat = 28
  static let expandedNotificationHeight: CGFloat = 380
  static let rightMargin: CGFloat = 24
  static let topMargin: CGFloat = 15
  static let slideInOffset: CGFloat = 10
  static let buttonOverhang: CGFloat = 8
  static let cornerRadius: CGFloat = 14
  static let liquidGlassCornerRadius: CGFloat = 22
  static let contentPaddingHorizontal: CGFloat = 12
  static let contentPaddingVertical: CGFloat = 9
  static let expandedPaddingHorizontal: CGFloat = 16
  static let expandedPaddingVertical: CGFloat = 14
  static let progressBarHeight: CGFloat = 2.5
  static let progressBarBottomOffset: CGFloat = 4.0
  static let progressBarInset: CGFloat = 12.0
}

enum Timing {
  static let slideIn: TimeInterval = 0.3
  static let expansion: TimeInterval = 0.25
  static let fadeIn: TimeInterval = 0.15
  static let dismiss: TimeInterval = 0.2
  static let buttonPress: TimeInterval = 0.08
  static let hoverFade: TimeInterval = 0.15
}

enum Fonts {
  static let titleSize: CGFloat = 14
  static let titleWeight: NSFont.Weight = .semibold
  static let bodySize: CGFloat = 11
  static let bodyWeight: NSFont.Weight = .regular
  static let buttonSize: CGFloat = 12
  static let buttonWeight: NSFont.Weight = .medium
  static let expandedTitleSize: CGFloat = 15
  static let detailLabelSize: CGFloat = 11
  static let detailValueSize: CGFloat = 12
  static let actionButtonSize: CGFloat = 13
}

enum Colors {
  static let buttonNormalBg = NSColor(calibratedWhite: 1.0, alpha: 0.42).cgColor
  static let buttonPressedBg = NSColor(calibratedWhite: 1.0, alpha: 0.62).cgColor
  static let notificationBg = NSColor(calibratedWhite: 0.92, alpha: 0.85).cgColor
  static let actionButtonBg = NSColor(calibratedWhite: 0.35, alpha: 0.95).cgColor
  static let actionButtonPressedBg = NSColor(calibratedWhite: 0.25, alpha: 0.95).cgColor
  static let actionButtonDestructiveBg = NSColor(
    calibratedRed: 0.78, green: 0.16, blue: 0.14, alpha: 0.95
  ).cgColor
  static let actionButtonDestructivePressedBg = NSColor(
    calibratedRed: 0.64, green: 0.10, blue: 0.09, alpha: 0.95
  ).cgColor
  static let compactActionButtonElapsedBg = NSColor(calibratedWhite: 0.92, alpha: 0.98).cgColor
  static let compactActionButtonRemainingBg = NSColor(calibratedWhite: 0.78, alpha: 0.98)
    .cgColor
  static let closeButtonNormalBg = NSColor(calibratedWhite: 1.0, alpha: 0.24).cgColor
  static let closeButtonHoverBg = NSColor(calibratedWhite: 1.0, alpha: 0.38).cgColor
  static let closeButtonPressedBg = NSColor(calibratedWhite: 1.0, alpha: 0.5).cgColor
  static let closeButtonBorder = NSColor.white.withAlphaComponent(0.62).cgColor
  static let progressBarBg = NSColor(calibratedRed: 0.4, green: 0.6, blue: 0.9, alpha: 0.7).cgColor
}

enum CloseButtonConfig {
  static let size: CGFloat = 22
  static let symbolPointSize: CGFloat = 9.5
  static let positionAdjustment = CGSize(width: -10, height: 10)
}

/// The meeting prompt (`NotificationStyle.prompt`): a larger, opaque, high-contrast card.
enum PromptLayout {
  static let width: CGFloat = 380
  static let cornerRadius: CGFloat = 20
  static let padding: CGFloat = 20
  static let headerHeight: CGFloat = 28
  static let headerIconSize: CGFloat = 28
  static let headerToTitle: CGFloat = 14
  static let titleToSubtitle: CGFloat = 6
  static let subtitleHeight: CGFloat = 18
  static let subtitleIconSize: CGFloat = 16
  static let textToButtons: CGFloat = 18
  static let buttonHeight: CGFloat = 38
  static let buttonSpacing: CGFloat = 10
  static let buttonHorizontalPadding: CGFloat = 20
  static let titleMaxLines = 2
  static let footerTopSpacing: CGFloat = 14
  static let footerHeight: CGFloat = 20
  static let footerBottomPadding: CGFloat = 12
}

enum PromptFonts {
  static let brandSize: CGFloat = 13
  static let titleSize: CGFloat = 19
  static let titleWeight: NSFont.Weight = .bold
  static let subtitleSize: CGFloat = 13
  static let buttonSize: CGFloat = 14
  static let footerSize: CGFloat = 11
}

/// A saturated yellow (#FFD230) with stone-900 ink (#1C1917, 13.6:1 contrast), so the prompt stands
/// out from the glass notifications.
/// Colors are explicit so the card reads the same in light and dark mode.
enum PromptColors {
  static let background = NSColor(srgbRed: 1.0, green: 0.824, blue: 0.188, alpha: 1.0)
  static let border = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 0.12)
  static let ink = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 1.0)
  static let secondaryInk = NSColor(srgbRed: 0.161, green: 0.145, blue: 0.141, alpha: 0.82)
  static let footerInk = NSColor(srgbRed: 0.267, green: 0.251, blue: 0.235, alpha: 1.0)
  static let divider = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 0.14)
  static let primaryBg = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 1.0)
  static let primaryPressedBg = NSColor(srgbRed: 0.267, green: 0.251, blue: 0.235, alpha: 1.0)
  static let primaryInk = NSColor.white
  static let secondaryBg = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 0.09)
  static let secondaryPressedBg = NSColor(srgbRed: 0.11, green: 0.098, blue: 0.09, alpha: 0.18)
}
