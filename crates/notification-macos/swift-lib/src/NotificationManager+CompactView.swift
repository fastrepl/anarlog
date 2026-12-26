import Cocoa

extension NotificationManager {
  private func compactPrimaryButton(notification: NotificationInstance) -> NSView {
    if notification.payload.hasOptions {
      let optionsButton = OptionsButton()
      optionsButton.title = notification.payload.labels.options
      optionsButton.options = notification.payload.options ?? []
      optionsButton.notification = notification
      return optionsButton
    }

    let actionButton = CompactActionButton()
    let actionLabel = notification.payload.actionLabel ?? notification.payload.labels.openAnarlog
    if notification.payload.isDestructiveAction {
      actionButton.configureDestructiveAction(label: actionLabel)
      actionButton.showsProgress = notification.payload.showsStopCountdown
      if notification.payload.showsStopCountdown {
        actionButton.configureDestructiveCountdownStyle()
      }
    } else if notification.payload.isCallToAction {
      actionButton.configureCallToAction(label: actionLabel)
    } else {
      actionButton.title = actionLabel
    }
    actionButton.notification = notification
    guard let actionMenu = notification.payload.actionMenu else { return actionButton }

    let menuSegmentWidth: CGFloat = 26
    let surface = NSView()
    surface.translatesAutoresizingMaskIntoConstraints = false

    actionButton.translatesAutoresizingMaskIntoConstraints = false
    actionButton.trailingContentInset = menuSegmentWidth
    actionButton.setContentHuggingPriority(.required, for: .horizontal)
    actionButton.setContentCompressionResistancePriority(.required, for: .horizontal)

    let menuButton = SemanticMenuButton()
    menuButton.translatesAutoresizingMaskIntoConstraints = false
    menuButton.title = ""
    menuButton.menuLabel = actionMenu.label
    menuButton.notification = notification
    menuButton.onMenuClosed = { [weak actionButton] in actionButton?.syncCallToActionHover() }
    menuButton.imagePosition = .imageOnly
    menuButton.imageScaling = .scaleProportionallyDown
    if #available(macOS 11.0, *) {
      let configuration = NSImage.SymbolConfiguration(pointSize: 9, weight: .semibold)
      menuButton.image = NSImage(
        systemSymbolName: "chevron.down",
        accessibilityDescription: actionMenu.label
      )?.withSymbolConfiguration(configuration)
    }
    menuButton.toolTip = actionMenu.label
    menuButton.setBackgroundColors(
      normal: NSColor.clear.cgColor,
      pressed: NSColor.black.withAlphaComponent(0.08).cgColor
    )
    menuButton.layer?.borderWidth = 0
    menuButton.layer?.shadowOpacity = 0

    let divider = NSView()
    divider.translatesAutoresizingMaskIntoConstraints = false
    divider.wantsLayer = true
    if notification.payload.isCallToAction {
      menuButton.contentTintColor = Colors.callToActionText.withAlphaComponent(0.72)
      divider.layer?.backgroundColor = Colors.callToActionDivider
    } else {
      menuButton.contentTintColor = actionButton.contentTintColor
      divider.layer?.backgroundColor = NSColor.black.withAlphaComponent(0.12).cgColor
    }

    surface.addSubview(actionButton)
    surface.addSubview(menuButton)
    menuButton.addSubview(divider)
    NSLayoutConstraint.activate([
      actionButton.leadingAnchor.constraint(equalTo: surface.leadingAnchor),
      actionButton.trailingAnchor.constraint(equalTo: surface.trailingAnchor),
      actionButton.topAnchor.constraint(equalTo: surface.topAnchor),
      actionButton.bottomAnchor.constraint(equalTo: surface.bottomAnchor),
      actionButton.heightAnchor.constraint(equalToConstant: 36),

      menuButton.trailingAnchor.constraint(equalTo: surface.trailingAnchor),
      menuButton.topAnchor.constraint(equalTo: surface.topAnchor),
      menuButton.bottomAnchor.constraint(equalTo: surface.bottomAnchor),
      menuButton.widthAnchor.constraint(equalToConstant: menuSegmentWidth),

      divider.leadingAnchor.constraint(equalTo: menuButton.leadingAnchor),
      divider.centerYAnchor.constraint(equalTo: menuButton.centerYAnchor),
      divider.widthAnchor.constraint(equalToConstant: 1),
      divider.heightAnchor.constraint(equalToConstant: 16),
    ])
    return surface
  }

  private func compactFooterButton() -> NSButton {
    let button = FooterActionButton()
    button.translatesAutoresizingMaskIntoConstraints = false
    button.heightAnchor.constraint(equalToConstant: 20).isActive = true
    button.widthAnchor.constraint(greaterThanOrEqualToConstant: 40).isActive = true
    return button
  }

  func createNotificationView(notification: NotificationInstance) -> NSView {
    let root = NSView()
    root.translatesAutoresizingMaskIntoConstraints = false
    let footer = notification.payload.footer

    let topRow = NSStackView()
    topRow.orientation = .horizontal
    topRow.alignment = .centerY
    topRow.distribution = .fill
    topRow.spacing = 8
    topRow.translatesAutoresizingMaskIntoConstraints = false

    let textStack = NSStackView()
    textStack.orientation = .vertical
    textStack.spacing = 2
    textStack.alignment = .leading
    textStack.distribution = .fill

    textStack.setContentHuggingPriority(.defaultLow, for: .horizontal)
    textStack.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

    let titleLabel = NSTextField(labelWithString: notification.payload.title)
    titleLabel.font = NSFont.systemFont(ofSize: Fonts.titleSize, weight: Fonts.titleWeight)
    titleLabel.textColor = NSColor.labelColor
    titleLabel.lineBreakMode = .byTruncatingTail
    titleLabel.maximumNumberOfLines = 1
    titleLabel.allowsDefaultTighteningForTruncation = true
    titleLabel.usesSingleLineMode = true
    titleLabel.cell?.truncatesLastVisibleLine = true

    titleLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

    textStack.addArrangedSubview(titleLabel)

    let compactMessage: String
    if notification.meetingStartTime != nil {
      compactMessage = notification.payload.labels.startingSoon
    } else if notification.payload.showsStopCountdown {
      compactMessage = notification.payload.stopCountdownText(notification.payload.timeoutSeconds)
    } else {
      compactMessage = notification.payload.message
    }
    if !compactMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
      let bodyLabel = NSTextField(labelWithString: compactMessage)
      bodyLabel.font = NSFont.systemFont(ofSize: Fonts.bodySize, weight: Fonts.bodyWeight)
      bodyLabel.textColor = NSColor.secondaryLabelColor
      bodyLabel.lineBreakMode = .byTruncatingTail
      bodyLabel.maximumNumberOfLines = 1
      bodyLabel.usesSingleLineMode = true
      bodyLabel.cell?.truncatesLastVisibleLine = true

      bodyLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
      textStack.addArrangedSubview(bodyLabel)

      if notification.meetingStartTime != nil {
        notification.bindCompactMessageLabel(bodyLabel)
      } else if notification.payload.showsStopCountdown {
        notification.bindStopCountdownLabel(bodyLabel)
      }
    }

    if let iconImageView = createNotificationIconView(for: notification.payload) {
      let iconContainer = NSView()
      iconContainer.wantsLayer = true
      iconContainer.layer?.cornerRadius = 6
      iconContainer.translatesAutoresizingMaskIntoConstraints = false
      iconContainer.widthAnchor.constraint(equalToConstant: Layout.compactIconContainerSize)
        .isActive = true
      iconContainer.heightAnchor.constraint(equalToConstant: Layout.compactIconContainerSize)
        .isActive = true

      iconContainer.addSubview(iconImageView)
      NSLayoutConstraint.activate([
        iconImageView.centerXAnchor.constraint(equalTo: iconContainer.centerXAnchor),
        iconImageView.centerYAnchor.constraint(equalTo: iconContainer.centerYAnchor),
        iconImageView.widthAnchor.constraint(equalToConstant: Layout.compactIconSize),
        iconImageView.heightAnchor.constraint(equalToConstant: Layout.compactIconSize),
      ])

      topRow.addArrangedSubview(iconContainer)
    }
    topRow.addArrangedSubview(textStack)

    let primaryButton = compactPrimaryButton(notification: notification)
    if let compactActionButton = primaryButton as? CompactActionButton {
      notification.compactActionButton = compactActionButton
    }
    primaryButton.setContentHuggingPriority(.required, for: .horizontal)
    primaryButton.setContentCompressionResistancePriority(.required, for: .horizontal)
    topRow.addArrangedSubview(primaryButton)

    root.addSubview(topRow)
    var constraints = [
      topRow.leadingAnchor.constraint(
        equalTo: root.leadingAnchor, constant: Layout.contentPaddingHorizontal),
      topRow.trailingAnchor.constraint(
        equalTo: root.trailingAnchor, constant: -Layout.contentPaddingHorizontal),
      topRow.topAnchor.constraint(equalTo: root.topAnchor, constant: Layout.contentPaddingVertical),
      topRow.heightAnchor.constraint(
        equalToConstant: Layout.notificationHeight - (Layout.contentPaddingVertical * 2)),
    ]

    if let footer {
      let divider = NSBox()
      divider.boxType = .separator
      divider.translatesAutoresizingMaskIntoConstraints = false

      let footerRow = NSStackView()
      footerRow.orientation = .horizontal
      footerRow.alignment = .centerY
      footerRow.distribution = .fill
      footerRow.spacing = 8
      footerRow.translatesAutoresizingMaskIntoConstraints = false

      let footerTextStack = NSStackView()
      footerTextStack.orientation = .horizontal
      footerTextStack.alignment = .centerY
      footerTextStack.distribution = .fill
      footerTextStack.spacing = topRow.spacing
      footerTextStack.translatesAutoresizingMaskIntoConstraints = false
      footerTextStack.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

      if let footerIconView = createNotificationIconView(
        for: footer.icon, fallbackToDefault: false
      ) {
        let iconContainer = NSView()
        iconContainer.translatesAutoresizingMaskIntoConstraints = false
        iconContainer.addSubview(footerIconView)
        NSLayoutConstraint.activate([
          iconContainer.widthAnchor.constraint(equalToConstant: Layout.compactIconContainerSize),
          iconContainer.heightAnchor.constraint(equalToConstant: 14),
          footerIconView.centerXAnchor.constraint(equalTo: iconContainer.centerXAnchor),
          footerIconView.centerYAnchor.constraint(equalTo: iconContainer.centerYAnchor),
          footerIconView.widthAnchor.constraint(equalToConstant: 14),
          footerIconView.heightAnchor.constraint(equalToConstant: 14),
        ])
        footerTextStack.addArrangedSubview(iconContainer)
      }

      let footerLabel = NSTextField(labelWithString: footer.text)
      footerLabel.font = NSFont.systemFont(ofSize: 10, weight: .medium)
      footerLabel.textColor = NSColor.secondaryLabelColor
      footerLabel.lineBreakMode = .byTruncatingTail
      footerLabel.maximumNumberOfLines = 1
      footerLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
      footerTextStack.addArrangedSubview(footerLabel)

      let footerButton = compactFooterButton()
      footerButton.title = footer.actionLabel
      if let footerActionButton = footerButton as? FooterActionButton {
        footerActionButton.notification = notification
      }
      footerButton.setContentHuggingPriority(.required, for: .horizontal)
      footerButton.setContentCompressionResistancePriority(.required, for: .horizontal)

      footerRow.addArrangedSubview(footerTextStack)
      footerRow.addArrangedSubview(footerButton)

      root.addSubview(divider)
      root.addSubview(footerRow)

      constraints.append(contentsOf: [
        divider.leadingAnchor.constraint(equalTo: root.leadingAnchor),
        divider.trailingAnchor.constraint(equalTo: root.trailingAnchor),
        divider.topAnchor.constraint(equalTo: topRow.bottomAnchor, constant: 4),

        footerRow.leadingAnchor.constraint(equalTo: topRow.leadingAnchor),
        footerRow.trailingAnchor.constraint(equalTo: topRow.trailingAnchor),
        footerRow.topAnchor.constraint(equalTo: divider.bottomAnchor, constant: 3),
        footerRow.bottomAnchor.constraint(equalTo: root.bottomAnchor, constant: -4),
        footerRow.heightAnchor.constraint(equalToConstant: 20),
      ])
    } else {
      constraints.append(
        topRow.bottomAnchor.constraint(
          equalTo: root.bottomAnchor, constant: -Layout.contentPaddingVertical)
      )
    }

    NSLayoutConstraint.activate(constraints)

    return root
  }
}
