import Cocoa
import CoreFoundation
import Darwin
import FlutterMacOS
import Metal

// Used only when disabling Impeller dynamically without mutating Info.plist
// (which would invalidate bundle code signatures).
private final class SkiaDartProject: FlutterDartProject {
  @objc func enableImpeller() -> Bool {
    return false
  }

  // FlutterDartProject.ICUDataPath resolves resources via Bundle(for: type(of: self)),
  // which points to the app bundle instead of FlutterMacOS.framework when subclassed.
  @objc func ICUDataPath() -> String? {
    return Bundle(for: FlutterDartProject.self).path(forResource: "icudtl", ofType: "dat")
      ?? Bundle(for: FlutterDartProject.self).path(forResource: "icudtl.dat", ofType: nil)
  }
}

final class StartupRenderSupport {
  static let shared = StartupRenderSupport()

  enum RenderMode: String {
    case impeller
    case skia

    var label: String {
      switch self {
      case .impeller:
        return "Impeller (Metal)"
      case .skia:
        return "Skia (Metal)"
      }
    }
  }

  private static let startupTimeoutSeconds: TimeInterval = 15.0
  private static let rendererConfigFileName = "renderer.txt"

  private let stateLock = NSLock()
  private var prepared = false
  private var firstFrameRendered = false
  private var failureHandled = false
  private var startupChannel: FlutterMethodChannel?

  private(set) var renderMode: RenderMode = .impeller
  private(set) var modeSource: String = "default"
  private(set) var forwardedArguments: [String] = []
  private(set) var logFileURL: URL = FileManager.default.temporaryDirectory
    .appendingPathComponent("yaas-engine.log")

  private init() {}

  func prepare() {
    stateLock.lock()
    if prepared {
      stateLock.unlock()
      return
    }
    prepared = true
    stateLock.unlock()

    let rawArgs = Array(ProcessInfo.processInfo.arguments.dropFirst())
    var filtered: [String] = []
    var cliMode: RenderMode?
    for arg in rawArgs {
      if let parsed = Self.parseRendererCliArg(arg) {
        cliMode = parsed
        continue
      }
      if arg.hasPrefix("--renderer=") {
        continue
      }
      filtered.append(arg)
    }
    forwardedArguments = filtered

    let env = ProcessInfo.processInfo.environment
    if let cli = cliMode {
      renderMode = cli
      modeSource = "cli"
    } else if let envVal = env["YAAS_RENDERER"], let parsed = Self.parseModeToken(envVal) {
      renderMode = parsed
      modeSource = "YAAS_RENDERER"
    } else if let (fileMode, source) = Self.readModeFromDisk() {
      renderMode = fileMode
      modeSource = source
    } else if Self.shouldDefaultToSkiaForCompatibility() {
      renderMode = .skia
      modeSource = "auto-legacy-mac"
    } else {
      renderMode = .impeller
      modeSource = "default"
    }

    logFileURL = Self.initEngineLog(mode: renderMode, source: modeSource)
  }

  func configure(window: NSWindow) {
    prepare()

    guard let metalDevice = Self.selectProbeMetalDevice() else {
      presentFailureAndExit(
        reason: "Metal graphics acceleration is not available on this Mac or virtual machine."
      )
      return
    }

    guard metalDevice.makeCommandQueue() != nil else {
      presentFailureAndExit(
        reason: "Metal device '\(metalDevice.name)' failed to create a command queue."
      )
      return
    }

    let env = ProcessInfo.processInfo.environment
    let skipGuard = env["YAAS_SKIP_STARTUP_GUARD"] == "1" || Self.isDebuggerAttached()
    if !skipGuard {
      startBackgroundWatchdog()
    }

    let project: FlutterDartProject
    if renderMode == .impeller {
      project = FlutterDartProject()
    } else {
      project = SkiaDartProject(precompiledDartBundle: nil)
    }
    project.dartEntrypointArguments = forwardedArguments

    let flutterViewController = FlutterViewController(project: project)
    let channel = FlutterMethodChannel(
      name: "yaas/startup",
      binaryMessenger: flutterViewController.engine.binaryMessenger
    )
    channel.setMethodCallHandler { [weak self] call, result in
      if call.method == "firstFrameRendered" {
        result(nil)
        self?.markFirstFrameRendered()
      } else {
        result(FlutterMethodNotImplemented)
      }
    }
    startupChannel = channel

    let windowFrame = window.frame
    window.contentViewController = flutterViewController
    window.setFrame(windowFrame, display: true)
    RegisterGeneratedPlugins(registry: flutterViewController)
  }

  private func markFirstFrameRendered() {
    stateLock.lock()
    firstFrameRendered = true
    stateLock.unlock()
  }

  private func startBackgroundWatchdog() {
    DispatchQueue.global(qos: .userInitiated).asyncAfter(
      deadline: .now() + Self.startupTimeoutSeconds
    ) { [weak self] in
      guard let self = self else { return }
      self.stateLock.lock()
      let shouldHandle = !self.firstFrameRendered && !self.failureHandled
      if shouldHandle {
        self.failureHandled = true
      }
      self.stateLock.unlock()

      if shouldHandle {
        self.presentFailureAndExit(
          reason: "Timed out waiting \(Int(Self.startupTimeoutSeconds)) seconds for the first rendered frame."
        )
      }
    }
  }

  private func presentFailureAndExit(reason: String) {
    Self.appendToLog(
      url: logFileURL,
      text: "[YAAS] Startup failure (\(renderMode.label)): \(reason)"
    )

    let canFallbackToSkia = (renderMode == .impeller)
    let title = "YAAS failed to start rendering (\(renderMode.label))"
    let message =
      "\(reason)\n\n"
      + "You can also launch YAAS with --skia, or place a renderer.txt file "
      + "containing 'skia' next to YAAS.app.\n\n"
      + "Log file:\n\(logFileURL.path)"

    var responseFlags: CFOptionFlags = 0
    if canFallbackToSkia {
      let alertStatus = CFUserNotificationDisplayAlert(
        0,
        CFOptionFlags(kCFUserNotificationStopAlertLevel),
        nil,
        nil,
        nil,
        title as CFString,
        message as CFString,
        "Switch to Skia & Restart" as CFString,
        "Open Error Log" as CFString,
        "Quit" as CFString,
        &responseFlags
      )
      if alertStatus == 0 {
        let button = responseFlags & 0x3
        if button == CFOptionFlags(kCFUserNotificationDefaultResponse) {
          relaunchWithSkia()
          Darwin._exit(0)
        } else if button == CFOptionFlags(kCFUserNotificationAlternateResponse) {
          Self.openLogFile(logFileURL)
        }
      }
    } else {
      let alertStatus = CFUserNotificationDisplayAlert(
        0,
        CFOptionFlags(kCFUserNotificationStopAlertLevel),
        nil,
        nil,
        nil,
        title as CFString,
        message as CFString,
        "Open Error Log" as CFString,
        "Quit" as CFString,
        nil,
        &responseFlags
      )
      if alertStatus == 0 {
        let button = responseFlags & 0x3
        if button == CFOptionFlags(kCFUserNotificationDefaultResponse) {
          Self.openLogFile(logFileURL)
        }
      }
    }

    Darwin._exit(1)
  }

  private func relaunchWithSkia() {
    Self.saveFallbackMode(.skia)
    let args = forwardedArguments + ["--renderer=skia"]

    let openProc = Process()
    openProc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    openProc.arguments = ["-n", Bundle.main.bundleURL.path, "--args"] + args
    if (try? openProc.run()) != nil {
      openProc.waitUntilExit()
      if openProc.terminationStatus == 0 {
        return
      }
    }

    guard let exeURL = Bundle.main.executableURL else { return }
    let proc = Process()
    proc.executableURL = exeURL
    proc.arguments = args
    try? proc.run()
  }

  // MARK: - Helpers

  private static func parseModeToken(_ raw: String) -> RenderMode? {
    let token = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    switch token {
    case "impeller", "default":
      return .impeller
    case "skia", "software", "sw", "cpu":
      return .skia
    default:
      return nil
    }
  }

  private static func parseRendererCliArg(_ arg: String) -> RenderMode? {
    switch arg {
    case "--impeller":
      return .impeller
    case "--skia", "--disable-impeller", "--software":
      return .skia
    default:
      if arg.hasPrefix("--renderer=") {
        let value = String(arg.dropFirst("--renderer=".count))
        return parseModeToken(value)
      }
      return nil
    }
  }

  private static func appDataDir() -> URL {
    let base =
      FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
      ?? FileManager.default.temporaryDirectory
    return base.appendingPathComponent("io.github.skrimix.yaas", isDirectory: true)
  }

  private static func bundleParentDir() -> URL {
    return Bundle.main.bundleURL.deletingLastPathComponent()
  }

  private static func readModeFromDir(_ dir: URL) -> (RenderMode, String)? {
    let fileURL = dir.appendingPathComponent(rendererConfigFileName)
    guard let content = try? String(contentsOf: fileURL, encoding: .utf8),
      let firstLine = content.components(separatedBy: .newlines).first,
      let mode = parseModeToken(firstLine)
    else {
      return nil
    }
    return (mode, fileURL.path)
  }

  private static func readModeFromDisk() -> (RenderMode, String)? {
    if let found = readModeFromDir(bundleParentDir()) {
      return found
    }
    return readModeFromDir(appDataDir())
  }

  private static func saveFallbackMode(_ mode: RenderMode) {
    let fm = FileManager.default
    let parentTarget = bundleParentDir().appendingPathComponent(rendererConfigFileName)
    if fm.fileExists(atPath: parentTarget.path) {
      if (try? "\(mode.rawValue)\n".write(to: parentTarget, atomically: true, encoding: .utf8)) != nil {
        return
      }
    }

    let dataDir = appDataDir()
    try? fm.createDirectory(at: dataDir, withIntermediateDirectories: true)
    let target = dataDir.appendingPathComponent(rendererConfigFileName)
    try? "\(mode.rawValue)\n".write(to: target, atomically: true, encoding: .utf8)
  }

  private static func selectProbeMetalDevice() -> MTLDevice? {
    let devices = MTLCopyAllDevices()
    if let unified = devices.first(where: { $0.hasUnifiedMemory }) {
      return unified
    }
    return MTLCreateSystemDefaultDevice() ?? devices.first
  }

  private static func shouldDefaultToSkiaForCompatibility() -> Bool {
    // macOS 12 Monterey on Intel can deadlock inside MTLCompiler when compiling
    // Impeller's Metal shaders; older Intel GPUs below mac2 also lack modern
    // Impeller Metal feature support.
    let os = ProcessInfo.processInfo.operatingSystemVersion
    if os.majorVersion < 13 {
      return true
    }
    guard let device = selectProbeMetalDevice() else {
      return false
    }
    let supportsModernFamily = device.supportsFamily(.mac2) || device.supportsFamily(.apple2)
    return !supportsModernFamily
  }

  private static func isDebuggerAttached() -> Bool {
    var info = kinfo_proc()
    var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, getpid()]
    var size = MemoryLayout<kinfo_proc>.stride
    let rc = sysctl(&mib, UInt32(mib.count), &info, &size, nil, 0)
    guard rc == 0 else { return false }
    return (info.kp_proc.p_flag & P_TRACED) != 0
  }

  private static func shouldRedirectStderrToLog(logFd: Int32) -> Bool {
    var errStat = stat()
    if fstat(STDERR_FILENO, &errStat) != 0 {
      return true
    }
    if (errStat.st_mode & S_IFMT) == S_IFSOCK {
      return true
    }
    var nullStat = stat()
    if stat("/dev/null", &nullStat) == 0,
      errStat.st_dev == nullStat.st_dev,
      errStat.st_ino == nullStat.st_ino
    {
      return true
    }
    var logStat = stat()
    if logFd >= 0,
      fstat(logFd, &logStat) == 0,
      errStat.st_dev == logStat.st_dev,
      errStat.st_ino == logStat.st_ino
    {
      return true
    }
    return false
  }

  private static func initEngineLog(mode: RenderMode, source: String) -> URL {
    let fm = FileManager.default
    let logsDir = appDataDir().appendingPathComponent("logs", isDirectory: true)
    try? fm.createDirectory(at: logsDir, withIntermediateDirectories: true)
    var logURL = logsDir.appendingPathComponent("engine.log")

    let openFlags = O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_CLOEXEC
    var fd = Darwin.open(logURL.path, openFlags, 0o644)
    if fd < 0 {
      logURL = fm.temporaryDirectory.appendingPathComponent("yaas-engine.log")
      fd = Darwin.open(logURL.path, openFlags, 0o644)
    }
    guard fd >= 0 else { return logURL }

    let devices = MTLCopyAllDevices()
    let gpuSummary: String
    if devices.isEmpty {
      gpuSummary = "  (none)"
    } else {
      gpuSummary = devices.map { dev in
        "  \(dev.name) (unified=\(dev.hasUnifiedMemory), lowPower=\(dev.isLowPower), "
          + "mac2=\(dev.supportsFamily(.mac2)), apple2=\(dev.supportsFamily(.apple2)))"
      }.joined(separator: "\n")
    }

    let header = """
      YAAS Engine Log (macOS)
      Timestamp: \(ISO8601DateFormatter().string(from: Date()))
      OS: \(ProcessInfo.processInfo.operatingSystemVersionString)
      Renderer: \(mode.label) [source: \(source)]
      Metal Devices:
      \(gpuSummary)
      ----------------------------------------

      """
    if let data = header.data(using: .utf8) {
      data.withUnsafeBytes { rawBuf in
        _ = Darwin.write(fd, rawBuf.baseAddress, data.count)
      }
    }

    if shouldRedirectStderrToLog(logFd: fd) {
      fflush(stderr)
      _ = Darwin.dup2(fd, STDERR_FILENO)
    }
    Darwin.close(fd)
    return logURL
  }

  private static func appendToLog(url: URL, text: String) {
    let fd = Darwin.open(url.path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0o644)
    guard fd >= 0 else { return }
    let line = text + "\n"
    if let data = line.data(using: .utf8) {
      data.withUnsafeBytes { rawBuf in
        _ = Darwin.write(fd, rawBuf.baseAddress, data.count)
      }
    }
    Darwin.close(fd)
  }

  private static func openLogFile(_ url: URL) {
    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    proc.arguments = ["-e", url.path]
    if (try? proc.run()) != nil {
      proc.waitUntilExit()
      if proc.terminationStatus == 0 {
        return
      }
    }
    let fallback = Process()
    fallback.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    fallback.arguments = [url.path]
    try? fallback.run()
    fallback.waitUntilExit()
  }
}

class MainFlutterWindow: NSWindow {
  override func awakeFromNib() {
    StartupRenderSupport.shared.configure(window: self)
    super.awakeFromNib()
  }
}
