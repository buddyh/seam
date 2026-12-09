import Foundation
import SeamKit
import UserNotifications

/// Posts through Notification Center. Authorization is requested the first
/// time something needs to be shown. When it is denied the menu line is all
/// the user gets.
@MainActor
final class SystemNotifier: NSObject, SecureInputNotifier, UNUserNotificationCenterDelegate {
    /// The center needs a real app bundle; a bare `swift run` binary has none.
    private var center: UNUserNotificationCenter? {
        Bundle.main.bundleURL.pathExtension == "app" ? UNUserNotificationCenter.current() : nil
    }

    func notify(title: String, body: String) {
        guard let center else { return }
        center.delegate = self
        Task {
            let settings = await center.notificationSettings()
            switch settings.authorizationStatus {
            case .notDetermined:
                guard (try? await center.requestAuthorization(options: [.alert])) == true else { return }
            case .denied:
                return
            default:
                break
            }
            let content = UNMutableNotificationContent()
            content.title = title
            content.body = body
            try? await center.add(UNNotificationRequest(identifier: "seam.secure-input", content: content, trigger: nil))
        }
    }

    // Show the banner even though the app is a menu bar item.
    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions { [.banner] }
}
