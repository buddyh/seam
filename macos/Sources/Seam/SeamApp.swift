import SwiftUI

@main
struct SeamApp: App {
    @State private var model: AppModel

    init() {
        SingleInstance.enforce()
        switch ProcessInfo.processInfo.environment["SEAM_APP_APPEARANCE"]?.lowercased() {
        case "dark": NSApplication.shared.appearance = NSAppearance(named: .darkAqua)
        case "light": NSApplication.shared.appearance = NSAppearance(named: .aqua)
        default: break
        }
        _model = State(initialValue: AppModel())
    }

    var body: some Scene {
        MenuBarExtra {
            MenuContent(model: model)
        } label: {
            MenuBarLabel(model: model)
        }
        .menuBarExtraStyle(.menu)

        Window("Seam Settings", id: SettingsWindow.id) {
            SettingsView(model: model)
        }
        .defaultSize(width: 780, height: 720)
        .windowResizability(.contentMinSize)

        Window(SetupWindow.title, id: SetupWindow.id) {
            SetupView(model: model)
        }
        .windowResizability(.contentSize)
    }
}

enum SettingsWindow {
    static let id = "settings"

    /// Opens (or raises) the settings window. The app has no Dock icon, so it
    /// must activate itself for the window to come to the front.
    @MainActor static func open(_ openWindow: OpenWindowAction) {
        openWindow(id: id)
        NSApp.activate(ignoringOtherApps: true)
    }
}

private struct MenuBarLabel: View {
    let model: AppModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Image(systemName: model.status?.focus.isRemote == true ? "display.and.arrow.down" : "display.2")
            .accessibilityLabel("Seam")
            .onAppear {
                // Test hook: open Settings at launch.
                if ProcessInfo.processInfo.environment["SEAM_APP_OPEN_SETTINGS"] == "1" {
                    SettingsWindow.open(openWindow)
                }
                if model.setupRequest > 0 { SetupWindow.open(openWindow) }  // asked before the label existed
            }
            // The label lives as long as the app, so it opens the setup
            // window when the model asks (first launch, or the menu).
            .onChange(of: model.setupRequest) { SetupWindow.open(openWindow) }
    }
}

enum SingleInstance {
    /// Only one Seam may run: two would start two daemons on one port. If
    /// another copy is running, bring it forward and exit.
    @MainActor static func enforce() {
        guard let id = Bundle.main.bundleIdentifier else { return }
        let me = ProcessInfo.processInfo.processIdentifier
        let others = NSRunningApplication.runningApplications(withBundleIdentifier: id)
            .filter { $0.processIdentifier != me }
        guard let other = others.first else { return }
        other.activate()
        exit(0)
    }
}
