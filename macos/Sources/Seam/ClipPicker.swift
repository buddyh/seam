import AppKit
import SeamKit
import SwiftUI

/// Return or a click copies the selected item and returns focus to the app
/// that was in front. Escape or clicking elsewhere dismisses the panel.
@MainActor
final class ClipPicker: NSObject, NSWindowDelegate {
    static let shared = ClipPicker()

    private var panel: PickerPanel?
    private var previous: NSRunningApplication?
    private var presentationID: UUID?

    var isVisible: Bool { panel?.isVisible == true }

    func toggle(model: AppModel) {
        if isVisible { close(restoreFocus: true) } else { show(model: model) }
    }

    func show(model: AppModel) {
        let front = NSWorkspace.shared.frontmostApplication
        if front?.processIdentifier != ProcessInfo.processInfo.processIdentifier { previous = front }

        let id = UUID()
        presentationID = id
        let view = ClipPickerView(
            model: model,
            isCurrent: { [weak self] in self?.presentationID == id },
            close: { [weak self] in
                guard self?.presentationID == id else { return }
                self?.close(restoreFocus: true)
            })
        let panel = self.panel ?? makePanel()
        panel.contentView = NSHostingView(rootView: view)
        self.panel = panel
        panel.center()
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
    }

    func close(restoreFocus: Bool) {
        guard let panel, panel.isVisible, presentationID != nil else { return }
        // Invalidate pending work before orderOut can re-enter via resign-key.
        presentationID = nil
        let prev = previous
        previous = nil
        panel.orderOut(nil)
        if restoreFocus, let prev { prev.activate() }
    }

    private func makePanel() -> PickerPanel {
        let p = PickerPanel(contentRect: NSRect(x: 0, y: 0, width: 480, height: 400),
                            styleMask: [.borderless],
                            backing: .buffered, defer: false)
        p.title = "Clipboard History"
        p.isOpaque = false
        p.backgroundColor = .clear
        p.hasShadow = true
        p.isFloatingPanel = true
        p.level = .floating
        p.isReleasedWhenClosed = false
        p.hidesOnDeactivate = false
        p.isMovableByWindowBackground = true
        p.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]
        p.delegate = self
        p.onCancel = { [weak self] in self?.close(restoreFocus: true) }
        return p
    }

    // Clicking another window or app closes the picker.
    func windowDidResignKey(_ notification: Notification) { close(restoreFocus: false) }
}

/// A borderless panel that takes keyboard focus for the search field.
final class PickerPanel: NSPanel {
    var onCancel: (() -> Void)?
    override var canBecomeKey: Bool { true }
    override func cancelOperation(_ sender: Any?) { onCancel?() }
}

private struct ClipPickerView: View {
    let model: AppModel
    let isCurrent: () -> Bool
    let close: () -> Void

    @State private var query = ""
    @State private var selected: Int?
    @State private var hovered: Int?
    @State private var history: ClipHistory?
    @State private var historyRevision = 0
    @State private var loadError: String?
    @State private var actionError: String?
    @State private var actionID: UUID?
    @State private var refreshRequest = 0
    @FocusState private var searchFocused: Bool

    private var items: [ClipItem] { history?.matching(query) ?? [] }
    private var canEdit: Bool { model.connection == .connected && actionID == nil }

    var body: some View {
        VStack(spacing: 0) {
            search
            Divider()
            list
            Divider()
            footer
        }
        .frame(width: 480, height: 400)
        .background(.regularMaterial)
        .clipShape(RoundedRectangle(cornerRadius: 12))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.quaternary))
        .onAppear { searchFocused = true }
        .onExitCommand(perform: close)
        .onChange(of: query) { selected = items.first?.id }
        .onChange(of: items) {
            if !items.contains(where: { $0.id == selected }) { selected = items.first?.id }
            if !items.contains(where: { $0.id == hovered }) { hovered = nil }
        }
        .onChange(of: model.clips.history) { _, updated in
            if isCurrent(), model.connection == .connected {
                history = updated
                historyRevision += 1
                loadError = nil
            }
        }
        .onChange(of: model.connection) {
            history = nil
            loadError = nil
            actionError = nil
            actionID = nil
        }
        .task(id: model.connection == .connected ? refreshRequest : -1) {
            if model.connection == .connected { await loadHistory() }
        }
    }

    private var search: some View {
        HStack(spacing: 10) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                .accessibilityHidden(true)
            TextField("Search clipboard history", text: $query)
                .textFieldStyle(.plain)
                .font(.title3)
                .focused($searchFocused)
                .onSubmit(chooseSelected)
                .onKeyPress(.upArrow) { move(-1); return .handled }
                .onKeyPress(.downArrow) { move(1); return .handled }
            Button(action: close) {
                Image(systemName: "xmark.circle.fill")
                    .font(.title3)
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.borderless)
            .help("Close clipboard history")
            .accessibilityLabel("Close clipboard history")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 12)
    }

    @ViewBuilder private var list: some View {
        if model.connection == .disconnected {
            placeholder("Clipboard history unavailable", "Reconnect to the Seam daemon to view your history.",
                        symbol: "bolt.horizontal.circle")
        } else if history == nil {
            if let loadError {
                VStack(spacing: 10) {
                    Text("Couldn’t load clipboard history").font(.headline)
                    Text(loadError).font(.callout).foregroundStyle(.secondary)
                    Button("Retry") { refreshRequest += 1 }
                }
                .padding(14)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ProgressView("Loading clipboard history…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        } else if history?.limit == 0 {
            placeholder("Clipboard history is off", "Enable history in Seam’s clipboard configuration.")
        } else if items.isEmpty {
            if query.isEmpty {
                placeholder("No items yet", "Text and images copied while a peer is connected appear here.")
            } else {
                placeholder("No matches", "Try a different search.")
            }
        } else {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 3) {
                        ForEach(items) { item in
                            Button {
                                choose(item)
                            } label: {
                                ClipRow(item: item, selected: item.id == selected, hovered: item.id == hovered)
                            }
                            .id(item.id)
                            .buttonStyle(.plain)
                            .accessibilityLabel(item.title)
                            .accessibilityValue(item.detail())
                            .accessibilityHint("Copy to clipboard")
                            .accessibilityAddTraits(item.id == selected ? .isSelected : [])
                            .onHover { inside in
                                if inside { hovered = item.id }
                                else if hovered == item.id { hovered = nil }
                            }
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 6)
                    .disabled(!canEdit)
                }
                .onChange(of: selected) { if let selected { proxy.scrollTo(selected) } }
            }
        }
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let actionError {
                CommandErrorLabel(message: actionError).lineLimit(2)
            }
            HStack {
                Text("Return copies · Esc closes")
                Spacer()
                if actionID != nil { ProgressView().controlSize(.small) }
                Button("Clear History", action: clear)
                    .buttonStyle(.link)
                    .disabled(!canEdit || history?.items.isEmpty != false)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    private func placeholder(_ title: String, _ detail: String, symbol: String = "list.clipboard") -> some View {
        VStack(spacing: 6) {
            Image(systemName: symbol).font(.largeTitle).foregroundStyle(.tertiary)
                .accessibilityHidden(true)
            Text(title).font(.headline)
            Text(detail).font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func loadHistory() async {
        guard isCurrent(), model.connection == .connected else { return }
        let seen = historyRevision
        loadError = nil
        do {
            let received = try await model.client.request("clip_history").decode(ClipHistory.self)
            if !Task.isCancelled, isCurrent(), model.connection == .connected, historyRevision == seen {
                history = received
            }
        } catch {
            if !Task.isCancelled, isCurrent(), model.connection == .connected, history == nil {
                loadError = error.localizedDescription
            }
        }
    }

    private func move(_ step: Int) {
        let list = items
        guard !list.isEmpty else { return }
        let at = list.firstIndex { $0.id == selected } ?? -step
        selected = list[min(max(at + step, 0), list.count - 1)].id
    }

    private func chooseSelected() {
        if let item = items.first(where: { $0.id == selected }) ?? items.first { choose(item) }
    }

    private func choose(_ item: ClipItem) {
        runAction("clip_copy", ["item": .number(Double(item.id))], failure: "Couldn’t copy the item") {
            close()
        }
    }

    private func clear() {
        let seen = historyRevision
        runAction("clip_clear", failure: "Couldn’t clear history") {
            if historyRevision == seen {
                history?.items = []
                historyRevision += 1
            }
        }
    }

    private func runAction(_ command: String, _ params: [String: JSONValue] = [:],
                           failure: String, onSuccess: @escaping () -> Void) {
        guard isCurrent(), canEdit else { return }
        let id = UUID()
        actionID = id
        actionError = nil
        Task {
            guard isCurrent(), actionID == id, model.connection == .connected else { return }
            do {
                try await model.client.request(command, params)
                guard isCurrent(), actionID == id else { return }
                actionID = nil
                onSuccess()
            } catch {
                guard isCurrent(), actionID == id else { return }
                actionID = nil
                actionError = "\(failure). \(error.localizedDescription)"
            }
        }
    }
}

private struct ClipRow: View {
    let item: ClipItem
    let selected: Bool
    let hovered: Bool

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: item.symbol)
                .font(.title3)
                .frame(width: 24)
                .foregroundStyle(selected ? Color.accentColor : .secondary)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.title).lineLimit(1)
                Text(item.detail()).font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(rowBackground, in: RoundedRectangle(cornerRadius: 6))
        .contentShape(Rectangle())
    }

    private var rowBackground: Color {
        if selected { return Color.accentColor.opacity(hovered ? 0.25 : 0.16) }
        return hovered ? Color.primary.opacity(0.07) : .clear
    }
}
