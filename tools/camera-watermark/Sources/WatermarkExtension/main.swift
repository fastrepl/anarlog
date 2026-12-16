import CoreMediaIO
import Foundation

let provider = ProviderSource()
CMIOExtensionProvider.startService(provider: provider.provider)
CFRunLoopRun()
