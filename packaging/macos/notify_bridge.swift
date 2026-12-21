import AppKit
import Foundation
import UserNotifications

public typealias LineNuxClickCallback = @convention(c) (UnsafePointer<CChar>?) -> Void

/// Notification banners/entries are automatically removed after this delay.
private let lineNuxAutoHideDelay: TimeInterval = 8.0

private let lineNuxStateLock = NSLock()
private var lineNuxAuthorized = false
/// Generation counter per notification identifier so a newer message in the same
/// chat replaces the older notification without the old auto-hide timer removing it.
private var lineNuxGenerations: [String: Int] = [:]

private final class LineNuxNotifyDelegate: NSObject, UNUserNotificationCenterDelegate {
    var onClick: LineNuxClickCallback?

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        center.removeDeliveredNotifications(
            withIdentifiers: [response.notification.request.identifier]
        )
        if response.actionIdentifier == UNNotificationDefaultActionIdentifier,
           let chatMid = response.notification.request.content.userInfo["chat_mid"] as? String,
           !chatMid.isEmpty
        {
            chatMid.withCString { ptr in
                onClick?(ptr)
            }
        }
        completionHandler()
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound])
    }
}

private var lineNuxDelegate: LineNuxNotifyDelegate?

@_cdecl("line_nux_notify_init")
public func lineNuxNotifyInit(_ callback: LineNuxClickCallback?) {
    DispatchQueue.main.async {
        let center = UNUserNotificationCenter.current()
        let delegate = LineNuxNotifyDelegate()
        delegate.onClick = callback
        lineNuxDelegate = delegate
        center.delegate = delegate
        center.requestAuthorization(options: [.alert, .sound]) { granted, error in
            lineNuxStateLock.lock()
            lineNuxAuthorized = granted
            lineNuxStateLock.unlock()
            if let error = error {
                NSLog("LINE_NUX notification authorization error: \(error)")
            }
            center.getNotificationSettings { settings in
                lineNuxStateLock.lock()
                lineNuxAuthorized = settings.authorizationStatus == .authorized
                    || settings.authorizationStatus == .provisional
                lineNuxStateLock.unlock()
            }
        }
    }
}

@_cdecl("line_nux_notify_is_authorized")
public func lineNuxNotifyIsAuthorized() -> Int32 {
    lineNuxStateLock.lock()
    let authorized = lineNuxAuthorized
    lineNuxStateLock.unlock()
    return authorized ? 1 : 0
}

@_cdecl("line_nux_notify_open_settings")
public func lineNuxNotifyOpenSettings() {
    DispatchQueue.main.async {
        let urls = [
            "x-apple.systempreferences:com.apple.Notifications-Settings.extension?io.linenux.line-nux",
            "x-apple.systempreferences:com.apple.Notifications-Settings.extension",
        ]
        for raw in urls {
            if let url = URL(string: raw), NSWorkspace.shared.open(url) {
                break
            }
        }
    }
}

@_cdecl("line_nux_notify_post")
public func lineNuxNotifyPost(
    _ titlePtr: UnsafePointer<CChar>?,
    _ bodyPtr: UnsafePointer<CChar>?,
    _ chatMidPtr: UnsafePointer<CChar>?
) {
    let title = titlePtr.map { String(cString: $0) } ?? "LINE_NUX"
    let body = bodyPtr.map { String(cString: $0) } ?? ""
    let chatMid = chatMidPtr.map { String(cString: $0) } ?? ""

    DispatchQueue.main.async {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        let identifier: String
        if !chatMid.isEmpty {
            content.userInfo = ["chat_mid": chatMid]
            // One live notification per chat: newer messages replace the older banner.
            identifier = "line-nux-chat-\(chatMid)"
            content.threadIdentifier = chatMid
        } else {
            identifier = "line-nux-\(UUID().uuidString)"
        }
        let generation = (lineNuxGenerations[identifier] ?? 0) + 1
        lineNuxGenerations[identifier] = generation

        let request = UNNotificationRequest(
            identifier: identifier,
            content: content,
            trigger: nil
        )
        let center = UNUserNotificationCenter.current()
        center.add(request) { error in
            if let error = error {
                NSLog("LINE_NUX notification post error: \(error)")
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + lineNuxAutoHideDelay) {
            if lineNuxGenerations[identifier] == generation {
                lineNuxGenerations.removeValue(forKey: identifier)
                center.removeDeliveredNotifications(withIdentifiers: [identifier])
            }
        }
    }
}
