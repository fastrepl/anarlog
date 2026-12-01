import Cocoa

/// The meeting prompt (`NotificationStyle.prompt`): the Anarlog mark, a bold question, which app
/// holds the microphone, a dark "Start recording" pill beside "Not now", and the optional
/// "Ignore <app>" footer set small underneath.
extension NotificationManager {
  func createPromptView(notification: NotificationInstance) -> NSView {
    let payload = notification.payload
    let root = NSView()
    root.translatesAutoresizingMaskIntoConstraints = false
    let padding = PromptLayout.padding

    let header = NSStackView()
    header.orientation = .horizontal
    header.alignment = .centerY
    header.spacing = 8
    header.translatesAutoresizingMaskIntoConstraints = false
    if let logo = promptLogoView() {
      header.addArrangedSubview(logo)
    }
    let brand = promptLabel(
      "Anarlog",
      font: NSFont.systemFont(ofSize: PromptFonts.brandSize, weight: .semibold),
      color: PromptColors.ink
    )
    header.addArrangedSubview(brand)
    root.addSubview(header)

    let titleLabel = NSTextField(wrappingLabelWithString: payload.title)
    titleLabel.font = promptTitleFont()
    titleLabel.textColor = PromptColors.ink
    titleLabel.maximumNumberOfLines = PromptLayout.titleMaxLines
    titleLabel.lineBreakMode = .byWordWrapping
    titleLabel.cell?.truncatesLastVisibleLine = true
    titleLabel.isSelectable = false
    titleLabel.preferredMaxLayoutWidth = PromptLayout.width - padding * 2
    titleLabel.translatesAutoresizingMaskIntoConstraints = false
    root.addSubview(titleLabel)

    var constraints: [NSLayoutConstraint] = [
      header.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
      header.trailingAnchor.constraint(lessThanOrEqualTo: root.trailingAnchor, constant: -padding),
      header.topAnchor.constraint(equalTo: root.topAnchor, constant: padding),
      header.heightAnchor.constraint(equalToConstant: PromptLayout.headerHeight),

      titleLabel.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
      titleLabel.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -padding),
      titleLabel.topAnchor.constraint(
        equalTo: header.bottomAnchor, constant: PromptLayout.headerToTitle),
      titleLabel.heightAnchor.constraint(equalToConstant: promptTitleHeight(payload.title)),
    ]

    var textBottom = titleLabel.bottomAnchor
    let message = payload.message.trimmingCharacters(in: .whitespacesAndNewlines)
    if !message.isEmpty {
      let subtitle = NSStackView()
      subtitle.orientation = .horizontal
      subtitle.alignment = .centerY
      subtitle.spacing = 6
      subtitle.translatesAutoresizingMaskIntoConstraints = false
      if let appIcon = createNotificationIconView(for: payload.icon, fallbackToDefault: false) {
        appIcon.layer?.shadowOpacity = 0
        NSLayoutConstraint.activate([
          appIcon.widthAnchor.constraint(equalToConstant: PromptLayout.subtitleIconSize),
          appIcon.heightAnchor.constraint(equalToConstant: PromptLayout.subtitleIconSize),
        ])
        subtitle.addArrangedSubview(appIcon)
      }
      let subtitleLabel = promptLabel(
        message,
        font: NSFont.systemFont(ofSize: PromptFonts.subtitleSize, weight: .medium),
        color: PromptColors.secondaryInk
      )
      subtitle.addArrangedSubview(subtitleLabel)
      root.addSubview(subtitle)
      constraints += [
        subtitle.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
        subtitle.trailingAnchor.constraint(
          lessThanOrEqualTo: root.trailingAnchor, constant: -padding),
        subtitle.topAnchor.constraint(
          equalTo: titleLabel.bottomAnchor, constant: PromptLayout.titleToSubtitle),
        subtitle.heightAnchor.constraint(equalToConstant: PromptLayout.subtitleHeight),
      ]
      textBottom = subtitle.bottomAnchor
    }

    let primary = PromptPrimaryButton()
    primary.configure(label: payload.actionLabel ?? "Start recording")
    primary.notification = notification
    let secondary = PromptSecondaryButton()
    secondary.configure(label: payload.dismissLabel ?? "Not now")
    secondary.notification = notification

    let buttons = NSStackView(views: [primary, secondary])
    buttons.orientation = .horizontal
    buttons.distribution = .fillEqually
    buttons.spacing = PromptLayout.buttonSpacing
    buttons.translatesAutoresizingMaskIntoConstraints = false
    root.addSubview(buttons)
    constraints += [
      buttons.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
      buttons.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -padding),
      buttons.topAnchor.constraint(equalTo: textBottom, constant: PromptLayout.textToButtons),
      buttons.heightAnchor.constraint(equalToConstant: PromptLayout.buttonHeight),
    ]

    if let footer = payload.footer {
      let divider = NSView()
      divider.wantsLayer = true
      divider.layer?.backgroundColor = PromptColors.divider.cgColor
      divider.translatesAutoresizingMaskIntoConstraints = false
      root.addSubview(divider)

      let footerLabel = promptLabel(
        footer.text,
        font: NSFont.systemFont(ofSize: PromptFonts.footerSize, weight: .regular),
        color: PromptColors.footerInk
      )
      footerLabel.translatesAutoresizingMaskIntoConstraints = false
      root.addSubview(footerLabel)

      let footerButton = FooterActionButton()
      footerButton.notification = notification
      footerButton.layer?.shadowOpacity = 0
      footerButton.attributedTitle = promptButtonTitle(
        footer.actionLabel,
        font: NSFont.systemFont(ofSize: PromptFonts.footerSize, weight: .semibold),
        color: PromptColors.ink
      )
      footerButton.translatesAutoresizingMaskIntoConstraints = false
      footerButton.setContentHuggingPriority(.required, for: .horizontal)
      footerButton.setContentCompressionResistancePriority(.required, for: .horizontal)
      root.addSubview(footerButton)

      constraints += [
        divider.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
        divider.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -padding),
        divider.topAnchor.constraint(
          equalTo: buttons.bottomAnchor, constant: PromptLayout.footerTopSpacing),
        divider.heightAnchor.constraint(equalToConstant: 1),

        footerLabel.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: padding),
        footerLabel.centerYAnchor.constraint(equalTo: footerButton.centerYAnchor),
        footerLabel.trailingAnchor.constraint(
          lessThanOrEqualTo: footerButton.leadingAnchor, constant: -8),

        footerButton.trailingAnchor.constraint(
          equalTo: root.trailingAnchor, constant: -(padding - 10)),
        footerButton.topAnchor.constraint(
          equalTo: divider.bottomAnchor, constant: PromptLayout.footerTopSpacing / 2),
        footerButton.heightAnchor.constraint(equalToConstant: PromptLayout.footerHeight),
      ]
    }

    NSLayoutConstraint.activate(constraints)
    return root
  }

  /// Anarlog's own icon, so the card is recognisably Anarlog's whichever app it names.
  private func promptLogoView() -> NSImageView? {
    guard let image = defaultNotificationIcon() else { return nil }
    let imageView = NSImageView()
    imageView.image = image
    imageView.imageScaling = .scaleProportionallyUpOrDown
    imageView.translatesAutoresizingMaskIntoConstraints = false
    NSLayoutConstraint.activate([
      imageView.widthAnchor.constraint(equalToConstant: PromptLayout.headerIconSize),
      imageView.heightAnchor.constraint(equalToConstant: PromptLayout.headerIconSize),
    ])
    return imageView
  }

  private func promptLabel(_ text: String, font: NSFont, color: NSColor) -> NSTextField {
    let label = NSTextField(labelWithString: text)
    label.font = font
    label.textColor = color
    label.lineBreakMode = .byTruncatingTail
    label.maximumNumberOfLines = 1
    label.usesSingleLineMode = true
    label.cell?.truncatesLastVisibleLine = true
    label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
    return label
  }
}

func promptButtonTitle(_ text: String, font: NSFont, color: NSColor) -> NSAttributedString {
  let paragraph = NSMutableParagraphStyle()
  paragraph.alignment = .center
  paragraph.lineBreakMode = .byTruncatingTail
  return NSAttributedString(
    string: text,
    attributes: [.font: font, .foregroundColor: color, .paragraphStyle: paragraph]
  )
}
