import SwiftUI
import SeamKit

/// The "Pair a Machine" sheet. PairController owns the pairing state.
struct PairSheet: View {
    let model: AppModel
    /// Setup provides its own title and navigation buttons.
    var embedded = false
    private var pairing: PairController { model.pairing }

    private enum Mode: String, CaseIterable, Identifiable {
        case dial = "Connect"
        case accept = "Listen"
        var id: String { rawValue }
    }

    @State private var mode: Mode = .dial
    // The environment values are test hooks, like SEAM_APP_OPEN_SETTINGS.
    @State private var addr = ProcessInfo.processInfo.environment["SEAM_APP_PAIR_ADDR"] ?? ""
    @State private var name = ProcessInfo.processInfo.environment["SEAM_APP_PAIR_NAME"] ?? ""
    @State private var edge = "right"

    var body: some View {
        if embedded {
            layout
        } else {
            layout
                .frame(width: 456)
                .fixedSize(horizontal: false, vertical: true)
                .interactiveDismissDisabled(pairing.phase.isBusy)
        }
    }

    private var layout: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 14) {
                if !embedded { Text("Pair a Machine").font(.title2.bold()) }
                content
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, embedded ? 0 : 20)
            .padding(.top, embedded ? 0 : 20)
            .padding(.bottom, hasFooter ? 14 : 0)

            if hasFooter {
                Divider()
                VStack(alignment: .leading, spacing: 8) {
                    if let error = pairing.commandError, showCommandError {
                        CommandErrorLabel(message: error)
                    }
                    HStack(spacing: 8) {
                        if pairing.phase.isBusy { countdown }
                        Spacer(minLength: 8)
                        actions
                    }
                    .frame(minHeight: 24)
                }
                .padding(.horizontal, embedded ? 0 : 20)
                .padding(.top, 10)
                .padding(.bottom, embedded ? 0 : 12)
            }
        }
    }

    private var hasFooter: Bool {
        if embedded, case .finished(.done) = pairing.phase { return false }
        return true
    }

    private var showCommandError: Bool {
        if case .finished = pairing.phase { return false }
        return true
    }

    @ViewBuilder private var content: some View {
        switch pairing.phase {
        case .idle: form
        case .starting: progress(mode == .dial ? "Connecting…" : "Starting listener…")
        case .active(let state):
            switch state.state {
            case "code" where !state.hasValidCode:
                problem("Invalid pairing code", "Decline this request and start again. Both machines must show six digits.")
            case "code": codeView(state, confirmed: false)
            case "confirmed": codeView(state, confirmed: true)
            default: waiting(state)
            }
        case .finished(let outcome): result(outcome)
        }
    }

    @ViewBuilder private var actions: some View {
        switch pairing.phase {
        case .idle:
            closeButton
            Button(mode == .dial ? "Pair" : "Start Listening", action: start)
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(embedded ? nil : .defaultAction)
                .disabled(model.connection != .connected || (mode == .dial && addr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty))
        case .active(let state) where state.state == "code":
            Button("Decline") { Task { await pairing.confirm(accept: false) } }
            if state.hasValidCode {
                Button("Codes Match") { Task { await pairing.confirm(accept: true) } }
                    .buttonStyle(.borderedProminent)
            }
        case .starting, .active:
            Button("Cancel Pairing") { Task { await pairing.cancel() } }
        case .finished(.done):
            Button("Done") { pairing.dismiss() }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
        case .finished:
            closeButton
            Button("Try Again") { pairing.reset() }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(embedded ? nil : .defaultAction)
        }
    }

    @ViewBuilder private var closeButton: some View {
        if !embedded {
            Button("Close") { pairing.dismiss() }.keyboardShortcut(.cancelAction)
        }
    }

    @ViewBuilder private var countdown: some View {
        if let deadline = pairing.deadline {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                if context.date < deadline {
                    HStack(spacing: 4) {
                        Text("Closes in")
                        Text(deadline, style: .timer).monospacedDigit()
                    }
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityElement(children: .combine)
                }
            }
        }
    }

    // MARK: Start pairing

    private var form: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("Pairing mode", selection: $mode) {
                ForEach(Mode.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented).labelsHidden()

            if mode == .dial {
                Text("On another Mac, choose Pair a Machine → Listen. On Linux, run the command below. Enter its address here within two minutes.")
                    .font(.callout).foregroundStyle(.secondary)
                Text("seam pair --accept")
                    .font(.system(.body, design: .monospaced))
                    .textSelection(.enabled)
                    .padding(9)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 6))
                Form {
                    TextField("Address", text: $addr, prompt: Text("Host name or IP, e.g. 192.0.2.10"))
                        .help("Use the other machine’s host or IP, optionally followed by its Seam port (default 7461).")
                    TextField("Save as", text: $name, prompt: Text("Optional"))
                    if !embedded {
                        Picker("Screen edge", selection: $edge) {
                            Text("Right of this Mac").tag("right")
                            Text("Left of this Mac").tag("left")
                            Text("Below this Mac").tag("bottom")
                            Text("Above this Mac").tag("top")
                        }
                    }
                }
                .formStyle(.columns)
            } else {
                Text("This Mac will listen for two minutes. On the other Mac, choose Connect and enter this Mac’s address. On both Macs, edit the peer in Settings, Peers to allow control and choose an edge.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            if model.connection != .connected {
                Text("Pairing is available when the Seam daemon connects.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    private func start() {
        let address = mode == .dial ? addr.trimmingCharacters(in: .whitespacesAndNewlines) : nil
        let peerName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        Task { await pairing.start(addr: address, name: address == nil || peerName.isEmpty ? nil : peerName, edge: edge) }
    }

    // MARK: Waiting and confirmation

    private func waiting(_ state: PairState) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            if state.mode == "accept" {
                progress("Waiting for the other machine")
                let instructions: LocalizedStringKey = if let port = state.pairPort {
                    "On the other machine, run `seam pair <this Mac’s address>` (pairing port \(port))."
                } else {
                    "On the other machine, run `seam pair <this Mac’s address>`."
                }
                Text(instructions).font(.callout).foregroundStyle(.secondary)
            } else {
                progress("Connecting to the other machine")
            }
        }
    }

    private func progress(_ text: String) -> some View {
        HStack(spacing: 10) {
            ProgressView().controlSize(.small)
            Text(text).font(.headline)
        }
    }

    private func codeView(_ state: PairState, confirmed: Bool) -> some View {
        let code = state.code ?? "------"
        let spaced = code.count == 6 ? "\(code.prefix(3)) \(code.suffix(3))" : code
        return VStack(alignment: .leading, spacing: 12) {
            Text("Check that the other screen shows the same code.").font(.headline)
            Text(spaced)
                .font(.system(size: 48, weight: .semibold, design: .monospaced))
                .frame(maxWidth: .infinity)
                .padding(.vertical, 10)
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
                .textSelection(.enabled)
                .accessibilityLabel("Pairing code \(code.map(String.init).joined(separator: " "))")
            GroupBox {
                Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 7) {
                    GridRow {
                        Text("Other machine").foregroundStyle(.secondary)
                        Text(state.peerName ?? "Unknown")
                    }
                    GridRow {
                        Text("Key").foregroundStyle(.secondary)
                        Text(state.fingerprint.map { String($0.prefix(16)) } ?? "Unavailable")
                            .font(.system(.callout, design: .monospaced))
                    }
                    if let saved = state.savedAs {
                        GridRow {
                            Text("Saved as").foregroundStyle(.secondary)
                            Text(saved)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
            }
            if state.replaces {
                Label("This machine is already paired. Confirming replaces its existing entry.",
                      systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange).font(.callout)
            }
            if confirmed {
                progress("Waiting for the other machine to confirm")
            }
        }
    }

    // MARK: Result

    @ViewBuilder private func result(_ outcome: PairOutcome) -> some View {
        switch outcome {
        case .done(let name, let fp):
            VStack(alignment: .leading, spacing: 8) {
                Label("Paired with \(name)", systemImage: "checkmark.circle.fill")
                    .font(.headline).foregroundStyle(.green)
                if !fp.isEmpty {
                    Text("Key \(String(fp.prefix(16)))")
                        .font(.system(.callout, design: .monospaced)).foregroundStyle(.secondary)
                }
                if !embedded {
                    Text("You can change its screen edge in Settings under Peers.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
        case .failed(let message):
            problem("Pairing failed", message)
        case .cancelled(let message):
            problem("Pairing cancelled", message)
        case .timedOut:
            problem("Pairing timed out", "The session ended before both machines confirmed. Nothing was saved.")
        }
    }

    private func problem(_ title: String, _ detail: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(title, systemImage: "xmark.octagon.fill").font(.headline).foregroundStyle(.red)
            Text(detail).font(.callout).foregroundStyle(.secondary)
        }
    }
}
