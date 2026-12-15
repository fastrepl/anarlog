import Cocoa

struct ClipboardSnapshot {
  private let items: [[(NSPasteboard.PasteboardType, Data)]]

  init?(_ pasteboard: NSPasteboard) {
    let changeCount = pasteboard.changeCount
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
