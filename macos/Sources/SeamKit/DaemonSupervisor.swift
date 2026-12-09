import Foundation
import Observation

public enum DaemonState: Equatable, Sendable {
    case stopped
    case running(pid: Int32)
    case restarting(inSeconds: Int, lastExit: Int32)
    case missingBinary
}

/// Where the daemon's files live, honouring the SEAM_CONFIG_DIR test override.
public struct DaemonPaths: Sendable {
    public let configDir: URL
    public let logFile: URL
    public var socketPath: String { configDir.appendingPathComponent("control.sock").path }
    public var configFile: URL { configDir.appendingPathComponent("config.toml") }
    /// Written when first-run setup is finished or closed, so it opens by
    /// itself only once per config dir.
    public var setupMarker: URL { configDir.appendingPathComponent("onboarded") }

    public init(environment: [String: String] = ProcessInfo.processInfo.environment) {
        if let dir = environment["SEAM_CONFIG_DIR"], !dir.isEmpty {
            configDir = URL(fileURLWithPath: dir)
            logFile = configDir.appendingPathComponent("daemon.log")
        } else {
            configDir = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".config/seam")
            logFile = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/Seam/daemon.log")
        }
    }
}

/// Runs `seam run` as a child of the app and restarts it with backoff.
/// A child process makes macOS attribute Accessibility and Microphone to the app.
@MainActor @Observable
public final class DaemonSupervisor {
    public private(set) var state: DaemonState = .stopped
    public let paths: DaemonPaths

    private let binary: URL
    private let environment: [String: String]
    private var process: Process?
    private var wanted = false
    private var shareInput = false
    private var backoff = 1
    private var startedAt = Date.distantPast
    private var retry: Task<Void, Never>?

    public init(binary: URL? = nil, environment: [String: String] = ProcessInfo.processInfo.environment) {
        self.environment = environment
        self.paths = DaemonPaths(environment: environment)
        self.binary = binary ?? Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/seam")
    }

    /// SEAM_APP_NO_INPUT=1 wins over the setting, so tests never capture input.
    public func effectiveShareInput(_ requested: Bool) -> Bool {
        environment["SEAM_APP_NO_INPUT"] == "1" ? false : requested
    }

    public func start(shareInput: Bool) {
        wanted = true
        self.shareInput = effectiveShareInput(shareInput)
        launch()
    }

    /// Apply a changed "share keyboard and mouse" setting.
    public func restart(shareInput: Bool) {
        let effective = effectiveShareInput(shareInput)
        guard effective != self.shareInput || process == nil else { return }
        self.shareInput = effective
        wanted = true
        retry?.cancel()
        if let p = process, p.isRunning {
            p.terminate()  // the termination handler relaunches
            backoff = 1
        } else {
            launch()
        }
    }

    /// Restarts a running daemon even when its arguments are unchanged, for
    /// changes it reads only at start, such as a peer's screen edge.
    public func restartNow() {
        wanted = true
        retry?.cancel()
        backoff = 1
        if let p = process, p.isRunning {
            p.terminate()  // the termination handler relaunches
        } else {
            launch()
        }
    }

    /// Stops the daemon and waits for it to exit (used at quit).
    public func stop() {
        wanted = false
        retry?.cancel()
        guard let p = process, p.isRunning else { state = .stopped; return }
        p.terminate()
        let deadline = Date().addingTimeInterval(3)
        while p.isRunning && Date() < deadline { usleep(50_000) }
        if p.isRunning { kill(p.processIdentifier, SIGKILL); p.waitUntilExit() }
        process = nil
        state = .stopped
    }

    /// SEAM_APP_NO_DAEMON=1: start nothing and talk to a daemon run by hand
    /// with the same SEAM_CONFIG_DIR. A test hook: a hand-run daemon can get
    /// switches the app never passes on, such as SEAM_PASTEBOARD.
    public var externalDaemon: Bool { environment["SEAM_APP_NO_DAEMON"] == "1" }

    private func launch() {
        guard process?.isRunning != true, !externalDaemon else { return }
        guard FileManager.default.isExecutableFile(atPath: binary.path) else {
            state = .missingBinary
            return
        }
        try? FileManager.default.createDirectory(at: paths.logFile.deletingLastPathComponent(),
                                                 withIntermediateDirectories: true)
        let logSize = (try? FileManager.default.attributesOfItem(atPath: paths.logFile.path)[.size] as? Int) ?? 0
        if logSize > 5_000_000 {  // keep one previous log
            let old = paths.logFile.appendingPathExtension("1")
            try? FileManager.default.removeItem(at: old)
            try? FileManager.default.moveItem(at: paths.logFile, to: old)
        }
        // The log can hold peer names and addresses: owner only.
        if !FileManager.default.fileExists(atPath: paths.logFile.path) {
            FileManager.default.createFile(atPath: paths.logFile.path, contents: nil,
                                           attributes: [.posixPermissions: 0o600])
        }
        for f in [paths.logFile, paths.logFile.appendingPathExtension("1")]
        where FileManager.default.fileExists(atPath: f.path) {
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: f.path)
        }
        initializeIfNeeded()
        let p = Process()
        p.executableURL = binary
        // --exit-with-parent: if the app dies without stopping us, the daemon shuts down.
        p.arguments = ["run", "--exit-with-parent"] + (shareInput ? [] : ["--no-input"])
        p.environment = Self.daemonEnvironment(from: environment)
        if let log = try? FileHandle(forWritingTo: paths.logFile) {
            log.seekToEndOfFile()
            p.standardOutput = log
            p.standardError = log
        }
        p.terminationHandler = { [weak self] proc in
            let code = proc.terminationStatus
            Task { @MainActor in self?.exited(proc, code: code) }
        }
        do {
            try p.run()
            process = p
            startedAt = Date()
            state = .running(pid: p.processIdentifier)
        } catch {
            state = .restarting(inSeconds: backoff, lastExit: -1)
            scheduleRetry(lastExit: -1)
        }
    }

    /// A fresh install has no config, and `seam run` refuses to start without
    /// one: run `seam init` first (it creates the identity and a config with no
    /// peers, which first-run setup then pairs). Output goes to the log.
    private func initializeIfNeeded() {
        guard !FileManager.default.fileExists(atPath: paths.configFile.path) else { return }
        let p = Process()
        p.executableURL = binary
        p.arguments = ["init"]
        p.environment = Self.daemonEnvironment(from: environment)
        if let log = try? FileHandle(forWritingTo: paths.logFile) {
            log.seekToEndOfFile()
            p.standardOutput = log
            p.standardError = log
        }
        // `init` takes well under a second. Bound the wait anyway: this runs
        // on the main thread. On failure `run` fails and the retry takes over.
        guard (try? p.run()) != nil else { return }
        let deadline = Date().addingTimeInterval(5)
        while p.isRunning && Date() < deadline { usleep(20_000) }
        if p.isRunning { p.terminate() }
    }

    /// The daemon gets only what it needs. The app's own environment can carry
    /// SEAM_* test switches (pasteboard, audio files) that must not reach it.
    nonisolated static func daemonEnvironment(from env: [String: String]) -> [String: String] {
        let allowed: Set<String> = ["PATH", "HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "LC_ALL",
                                    "RUST_LOG", "RUST_BACKTRACE", "SEAM_CONFIG_DIR"]
        var out = env.filter { allowed.contains($0.key) }
        out["NO_COLOR"] = "1"
        return out
    }

    private func exited(_ proc: Process, code: Int32) {
        guard proc === process else { return }
        process = nil
        guard wanted else { state = .stopped; return }
        if Date().timeIntervalSince(startedAt) > 20 { backoff = 1 }
        scheduleRetry(lastExit: code)
    }

    private func scheduleRetry(lastExit: Int32) {
        let wait = backoff
        backoff = min(backoff * 2, 30)
        state = .restarting(inSeconds: wait, lastExit: lastExit)
        retry?.cancel()
        retry = Task { [weak self] in
            try? await Task.sleep(for: .seconds(wait))
            guard !Task.isCancelled else { return }
            self?.launch()
        }
    }

    /// Last `bytes` of the daemon log, trimmed to whole lines.
    public nonisolated func logTail(bytes: Int = 8192) -> String {
        guard let h = try? FileHandle(forReadingFrom: paths.logFile) else { return "" }
        defer { try? h.close() }
        let size = (try? h.seekToEnd()) ?? 0
        let start = size > UInt64(bytes) ? size - UInt64(bytes) : 0
        try? h.seek(toOffset: start)
        let text = String(decoding: (try? h.readToEnd()) ?? Data(), as: UTF8.self)
        guard start > 0, let nl = text.firstIndex(of: "\n") else { return text }
        return String(text[text.index(after: nl)...])
    }
}
