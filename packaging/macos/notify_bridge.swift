import AppKit
import Foundation
import UserNotifications

public typealias LineNuxClickCallback = @convention(c) (UnsafePointer<CChar>?) -> Void

/// Notification banners/entries are automatically removed after this delay.
private let lineNuxAutoHideDelay: TimeInterval = 8.0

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
        center.requestAuthorization(options: [.alert, .sound]) { _, error in
            if let error = error {
                NSLog("LINE_NUX notification authorization error: \(error)")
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
        if !chatMid.isEmpty {
            content.userInfo = ["chat_mid": chatMid]
        }
        let identifier = "line-nux-\(UUID().uuidString)"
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
            center.removeDeliveredNotifications(withIdentifiers: [identifier])
        }
    }
}
