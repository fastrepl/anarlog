import Cocoa

struct ClipboardSnapshot {
  private let items: [[(NSPasteboard.PasteboardType, Data)]]

  /// nil when the clipboard can't be read in full, or changed while it was read.
  init?(_ pasteboard: NSPasteboard) {
    let changeCount = pasteboard.changeCount
    // No items means a read error, unless the clipboard was read and is simply empty.
    let empty = pasteboard.types?.isEmpty == true
    guard let pasteboardItems = pasteboard.pasteboardItems ?? (empty ? [] : nil) else {
      return nil
    }
    var items: [[(NSPasteboard.PasteboardType, Data)]] = []
    for item in pasteboardItems {
      var representations: [(NSPasteboard.PasteboardType, Data)] = []
      for type in item.types {
        guard let data = item.data(forType: type) else { return nil }
        representations.append((type, data))
      }
      items.append(representations)
    }
    guard pasteboard.changeCount == changeCount else { return nil }
    self.items = items
  }

  func write(to pasteboard: NSPasteboard) -> Bool {
    // AppKit binds items to a pasteboard after writing; a retry must use fresh objects.
    var copies: [NSPasteboardItem] = []
    for representations in items {
      let copy = NSPasteboardItem()
      for (type, data) in representations {
        guard copy.setData(data, forType: type) else { return false }
      }
      copies.append(copy)
    }
    return copies.isEmpty || pasteboard.writeObjects(copies)
  }
}
