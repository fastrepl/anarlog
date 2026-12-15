import Foundation

let fileManager = FileManager.default
let myName = CommandLine.arguments[0]
let myBasename = URL(fileURLWithPath: myName).lastPathComponent

let passthroughArgs = Array(CommandLine.arguments.dropFirst())

guard !passthroughArgs.isEmpty else {
  fputs("Usage: \(myBasename) <executable> [arguments...]\n", stderr)
  exit(1)
}

let executableToRun = passthroughArgs[0]
let argsForExecutable = Array(passthroughArgs.dropFirst())

func resolveExecutablePath(_ executable: String) -> String? {
  if executable.contains("/") {
    let url = URL(fileURLWithPath: executable)
    let expandedPath = url.path.replacingOccurrences(
      of: "~", with: FileManager.default.homeDirectoryForCurrentUser.path)
    if FileManager.default.fileExists(atPath: expandedPath) {
      return expandedPath
    }
    return nil
  }

  let pathEnv = ProcessInfo.processInfo.environment["PATH"] ?? "/usr/local/bin:/usr/bin:/bin"
  let paths = pathEnv.split(separator: ":").map(String.init)

  for path in paths {
    let fullPath = "\(path)/\(executable)"
    let expandedPath = fullPath.replacingOccurrences(
      of: "~", with: FileManager.default.homeDirectoryForCurrentUser.path)
    if FileManager.default.fileExists(atPath: expandedPath) {
      return expandedPath
    }
  }

  return nil
}

guard let resolvedPath = resolveExecutablePath(executableToRun) else {
  fputs(
    "Error running command '\(executableToRun)': Error Domain=NSCocoaErrorDomain Code=4 \"The file \\\"\(executableToRun)\\\" doesn't exist.\" UserInfo={NSFilePath=\(executableToRun)}\n",
    stderr)
  exit(1)
}

let task = Process()
task.executableURL = URL(fileURLWithPath: resolvedPath)
task.arguments = argsForExecutable

task.standardOutput = FileHandle.standardOutput
task.standardError = FileHandle.standardError
task.standardInput = FileHandle.standardInput

signal(SIGINT) { _ in
  task.terminate()
  exit(130)
}

signal(SIGTERM) { _ in
  task.terminate()
  exit(143)
}

do {
  try task.run()
  task.waitUntilExit()
  exit(task.terminationStatus)
} catch {
  fputs("Error running command '\(executableToRun)': \(error)\n", stderr)
  exit(1)
}
