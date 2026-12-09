import Foundation
import Testing
@testable import SeamKit

private func script(_ body: String) throws -> URL {
    let url = URL(fileURLWithPath: "/tmp/seamt-\(UInt32.random(in: 0...999_999)).sh")
    try ("#!/bin/sh\n" + body + "\n").write(to: url, atomically: true, encoding: .utf8)
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
    return url
}

/// A config dir for one test. With `config` it already holds a config.toml,
/// so the supervisor skips `seam init`.
private func env(config: Bool = true) -> [String: String] {
    let dir = "/tmp/seamt-cfg-\(UInt32.random(in: 0...999_999))"
    try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
    if config { FileManager.default.createFile(atPath: dir + "/config.toml", contents: Data()) }
    return ["SEAM_CONFIG_DIR": dir]
}

@MainActor
private func wait(_ timeout: Double = 5, until cond: () -> Bool) async -> Bool {
    let end = Date().addingTimeInterval(timeout)
    while Date() < end {
        if cond() { return true }
        try? await Task.sleep(for: .milliseconds(50))
    }
    return cond()
}

@MainActor @Test func restartsWithGrowingBackoff() async throws {
    let sup = DaemonSupervisor(binary: try script("exit 3"), environment: env())
    sup.start(shareInput: false)
    #expect(await wait { sup.state == .restarting(inSeconds: 1, lastExit: 3) })
    #expect(await wait { sup.state == .restarting(inSeconds: 2, lastExit: 3) })
    #expect(await wait(8) { sup.state == .restarting(inSeconds: 4, lastExit: 3) })
    sup.stop()
    #expect(sup.state == .stopped)
}

@MainActor @Test func runsChildWithFlagsAndStopsIt() async throws {
    let e = env()
    let sup = DaemonSupervisor(binary: try script("echo \"args: $@\"\nexec sleep 30"), environment: e)
    sup.start(shareInput: false)
    guard case .running(let pid) = sup.state else { Issue.record("not running: \(sup.state)"); return }
    #expect(await wait { sup.logTail().contains("args: run --exit-with-parent --no-input") })
    sup.stop()
    #expect(sup.state == .stopped)
    #expect(kill(pid, 0) != 0)  // gone
}

@MainActor @Test func noInputEnvironmentOverridesSetting() async throws {
    var e = env()
    e["SEAM_APP_NO_INPUT"] = "1"
    let sup = DaemonSupervisor(binary: try script("echo \"args: $@\"\nexec sleep 30"), environment: e)
    sup.start(shareInput: true)
    #expect(await wait { sup.logTail().contains("args: run --exit-with-parent --no-input") })
    sup.stop()
}

@MainActor @Test func settingChangeRestartsWithNewArguments() async throws {
    let sup = DaemonSupervisor(binary: try script("echo \"args: $@\"\nexec sleep 30"), environment: env())
    sup.start(shareInput: false)
    #expect(await wait { sup.logTail().contains("args: run --exit-with-parent --no-input") })
    sup.restart(shareInput: true)
    #expect(await wait { sup.logTail().contains("args: run --exit-with-parent\n") })
    sup.stop()
}

@MainActor @Test func missingBinaryIsReported() async throws {
    let sup = DaemonSupervisor(binary: URL(fileURLWithPath: "/nonexistent/seam"), environment: env())
    sup.start(shareInput: false)
    #expect(sup.state == .missingBinary)
}

@MainActor @Test func daemonGetsOnlyAllowedEnvironmentAndAPrivateLog() async throws {
    var e = env()
    e["SEAM_PASTEBOARD"] = "secret-board"
    e["SEAM_AUDIO_OUT"] = "/tmp/x"
    e["SEAM_APP_NO_INPUT"] = "1"
    e["RUST_LOG"] = "debug"
    e["PATH"] = "/usr/bin:/bin"
    e["SOME_TOKEN"] = "hunter2"
    let sup = DaemonSupervisor(binary: try script("env\nexec sleep 30"), environment: e)
    // An existing log with loose permissions is tightened.
    FileManager.default.createFile(atPath: sup.paths.logFile.path, contents: nil, attributes: [.posixPermissions: 0o644])
    sup.start(shareInput: false)
    #expect(await wait { sup.logTail().contains("RUST_LOG=debug") })
    let log = sup.logTail()
    #expect(log.contains("SEAM_CONFIG_DIR="))
    #expect(!log.contains("SEAM_PASTEBOARD") && !log.contains("SEAM_AUDIO_OUT"))
    #expect(!log.contains("SEAM_APP_NO_INPUT") && !log.contains("SOME_TOKEN"))
    let mode = try FileManager.default.attributesOfItem(atPath: sup.paths.logFile.path)[.posixPermissions] as? Int
    #expect(mode == 0o600)
    sup.stop()
}

@MainActor @Test func externalDaemonHookStartsNothing() async throws {
    var e = env()
    e["SEAM_APP_NO_DAEMON"] = "1"
    let marker = e["SEAM_CONFIG_DIR"]! + "/ran"
    let sup = DaemonSupervisor(binary: try script("touch \"$SEAM_CONFIG_DIR/ran\"\nexec sleep 30"), environment: e)
    #expect(sup.externalDaemon)
    sup.start(shareInput: false)
    sup.restartNow()
    try await Task.sleep(for: .milliseconds(300))
    #expect(sup.state == .stopped)
    #expect(!FileManager.default.fileExists(atPath: marker))
    sup.stop()
}

@MainActor @Test func newLogIsCreatedPrivate() async throws {
    let e = env()
    let sup = DaemonSupervisor(binary: try script("exec sleep 30"), environment: e)
    sup.start(shareInput: false)
    let mode = try FileManager.default.attributesOfItem(atPath: sup.paths.logFile.path)[.posixPermissions] as? Int
    #expect(mode == 0o600)
    sup.stop()
}

@MainActor @Test func freshConfigDirRunsInitBeforeRun() async throws {
    let e = env(config: false)
    let body = """
    echo "args: $@"
    if [ "$1" = init ]; then : > "$SEAM_CONFIG_DIR/config.toml"; exit 0; fi
    exec sleep 30
    """
    let sup = DaemonSupervisor(binary: try script(body), environment: e)
    sup.start(shareInput: false)
    #expect(await wait { sup.logTail().contains("args: run --exit-with-parent --no-input") })
    #expect(sup.logTail().hasPrefix("args: init\nargs: run"))
    #expect(FileManager.default.fileExists(atPath: sup.paths.configFile.path))
    sup.stop()
}

@MainActor @Test func existingConfigSkipsInit() async throws {
    let sup = DaemonSupervisor(binary: try script("echo \"args: $@\"\nexec sleep 30"), environment: env())
    sup.start(shareInput: false)
    #expect(await wait { sup.logTail().contains("args: run") })
    #expect(!sup.logTail().contains("args: init"))
    sup.stop()
}

@MainActor @Test func restartNowRelaunchesWithSameArguments() async throws {
    let sup = DaemonSupervisor(binary: try script("echo \"args: $@\"\nexec sleep 30"), environment: env())
    sup.start(shareInput: false)
    guard case .running(let first) = sup.state else { Issue.record("not running: \(sup.state)"); return }
    #expect(await wait { sup.logTail().contains("args: run") })
    // `restart(shareInput:)` with an unchanged setting is a no-op ...
    sup.restart(shareInput: false)
    #expect(sup.state == .running(pid: first))
    // ... `restartNow` is not.
    sup.restartNow()
    #expect(await wait {
        if case .running(let pid) = sup.state { return pid != first }
        return false
    })
    #expect(await wait { sup.logTail().components(separatedBy: "args: run --exit-with-parent --no-input").count == 3 })
    #expect(kill(first, 0) != 0)
    sup.stop()
}
