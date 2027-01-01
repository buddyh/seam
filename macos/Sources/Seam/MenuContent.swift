import SwiftUI
import SeamKit

struct MenuContent: View {
    let model: AppModel
    @Environment(\.openWindow) private var openWindow

    private static let features = [
        (key: "clipboard", title: "Clipboard"),
        (key: "speakers", title: "Speakers"),
        (key: "mic", title: "Microphone"),
    ]

    var body: some View {
        Text(model.summary)
        if model.connection == .connected {
            if model.waitingForAccessibility {
                Text("Grant Accessibility to share input")
                Text("Clipboard and audio are available")
            } else if model.status?.input == true {
                Text(model.focusDescription)
                if let notice = model.status?.secureInput.notice {
                    Text(notice)
                }
            } else {
                Text("Input sharing is off")
            }
        }

        if let held = model.heldNotice {
            Label(held, systemImage: "phone.fill")
                .lineLimit(1).truncationMode(.tail)
        }

        Divider()

        Button("Take Input Back") { model.forceLocal() }
            // Shows the real hotkey, Control+Option+Escape, which the daemon's
            // tap handles everywhere; this shortcut only acts while the menu is open.
            .keyboardShortcut(.escape, modifiers: [.control, .option])
            .disabled(model.status?.focus.isRemote != true && model.status?.receivingFrom == nil)

        Divider()

        ForEach(Self.features, id: \.key) { feature in
            Toggle(feature.title, isOn: Binding(
                get: { model.status?.features[feature.key] ?? false },
                set: { model.setFeature(feature.key, enabled: $0) }
            ))
            .disabled(model.status == nil)
        }

        Divider()

        ClipHistoryMenu(model: model)

        if model.commandErrors[.input] != nil {
            Label("Couldn’t take input back", systemImage: "exclamationmark.circle")
        }
        if model.commandErrors[.clipboard] != nil {
            Label("Clipboard history action failed", systemImage: "exclamationmark.circle")
        }
        if Self.features.contains(where: { model.commandErrors[.feature($0.key)] != nil }) {
            Button("View Feature Error…") {
                model.selectedSettingsTab = "features"
                SettingsWindow.open(openWindow)
            }
        }

        Divider()

        Button("Audio & Call Guard…") {
            model.selectedSettingsTab = "audio"
            SettingsWindow.open(openWindow)
        }
        Button(model.pairing.phase.isBusy ? "Show Pairing…" : "Pair a Machine…") {
            model.selectedSettingsTab = "peers"
            model.pairing.sheetOpen = true
            SettingsWindow.open(openWindow)
        }
        .disabled(model.connection != .connected || model.setupVisible)
        Button("Set Up Seam…") { model.requestSetup() }
        Button("Settings…") { SettingsWindow.open(openWindow) }
            .keyboardShortcut(",")
        Button("About Seam") {
            model.selectedSettingsTab = "about"
            SettingsWindow.open(openWindow)
        }
        Button("Quit Seam") { model.quit() }
            .keyboardShortcut("q")
    }

}

/// "Clipboard History" submenu: the recent items (click one to copy it to
/// this Mac's clipboard), the searchable picker, and Clear History.
struct ClipHistoryMenu: View {
    let model: AppModel
    /// Items listed in the menu; the picker shows them all.
    static let shown = 20

    var body: some View {
        let store: ClipHistoryStore = model.clips
        Menu {
            if store.isOff {
                Text("History is off")
            } else if store.items.isEmpty {
                Text("No items yet")
            } else {
                let now = Date()
                ForEach(store.items.prefix(Self.shown)) { item in
                    Button { model.copyClip(item) } label: {
                        Label(Self.line(item, now: now), systemImage: item.symbol)
                    }
                }
            }
            Divider()
            Button("Search History...") { model.showClipPicker() }
                .keyboardShortcut("v", modifiers: [.control, .option])
            Button("Clear History") { model.clearClips() }
                .disabled(store.items.isEmpty)
        } label: {
            Label("Clipboard History", systemImage: "list.clipboard")
        }
        .disabled(model.status == nil)
    }

    /// One menu line: a short title, then where and when.
    static func line(_ item: ClipItem, now: Date) -> String {
        var title = item.title
        if title.count > 48 { title = String(title.prefix(47)) + "..." }
        return "\(title)   \(item.detail(now: now))"
    }
}
