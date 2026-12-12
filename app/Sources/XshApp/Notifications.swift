import AppKit
import UserNotifications

/// Delivers macOS desktop notifications from OSC 9 / OSC 777 safely.
final class DesktopNotifications: NSObject, UNUserNotificationCenterDelegate {
    static let shared = DesktopNotifications()

    private var authorized = false
    private var requested = false
    private var canUseCenter: Bool {
        Bundle.main.bundleIdentifier != nil && Bundle.main.bundleURL.pathExtension == "app"
    }

    private override init() {
        super.init()
    }

    func configure() {
        guard canUseCenter else { return }
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        center.getNotificationSettings { [weak self] settings in
            DispatchQueue.main.async {
                guard let self else { return }
                switch settings.authorizationStatus {
                case .authorized, .provisional:
                    self.authorized = true
                case .notDetermined:
                    self.requestAuthorizationIfNeeded()
                default:
                    self.authorized = false
                }
            }
        }
    }

    private func requestAuthorizationIfNeeded(completion: ((Bool) -> Void)? = nil) {
        guard canUseCenter else {
            completion?(false)
            return
        }
        if authorized {
            completion?(true)
            return
        }
        guard !requested else {
            completion?(false)
            return
        }
        requested = true
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { [weak self] granted, _ in
            DispatchQueue.main.async {
                self?.authorized = granted
                completion?(granted)
            }
        }
    }

    func post(title: String, body: String, paneID: UUID) {
        let trimmedBody = body.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedBody.isEmpty || !trimmedTitle.isEmpty else { return }

        if !NSApp.isActive {
            NSApp.requestUserAttention(.informationalRequest)
        }
        guard canUseCenter else { return }

        let send: () -> Void = {
            let content = UNMutableNotificationContent()
            content.title = trimmedTitle.isEmpty ? "xsh" : trimmedTitle
            content.body = trimmedBody
            content.userInfo = ["paneID": paneID.uuidString]
            if !Store.shared.bool("terminal.notify_silent") {
                content.sound = .default
            }
            let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
            UNUserNotificationCenter.current().add(req, withCompletionHandler: nil)
        }

        if authorized {
            send()
        } else {
            requestAuthorizationIfNeeded { granted in
                if granted { send() }
            }
        }
    }

    // MARK: UNUserNotificationCenterDelegate

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        let silent = Store.shared.bool("terminal.notify_silent")
        completionHandler(silent ? [.banner, .list] : [.banner, .list, .sound])
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let idStr = response.notification.request.content.userInfo["paneID"] as? String
        DispatchQueue.main.async {
            NSApp.activate(ignoringOtherApps: true)
            if let idStr, let uuid = UUID(uuidString: idStr) {
                Terminals.focusPane(id: uuid)
            }
            completionHandler()
        }
    }
}

/// Compact floating HUD toast displayed transiently inside a pane.
final class HUDToastView: NSVisualEffectView {
    private let label = NSTextField(labelWithString: "")
    private var dismissWork: DispatchWorkItem?

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        material = .hudWindow
        blendingMode = .withinWindow
        state = .active
        layer?.cornerRadius = 8
        layer?.masksToBounds = true
        layer?.borderWidth = 0.5
        layer?.borderColor = NSColor.white.withAlphaComponent(0.16).cgColor

        label.font = .systemFont(ofSize: 12, weight: .medium)
        label.textColor = .labelColor
        label.alignment = .center
        label.lineBreakMode = .byTruncatingMiddle
        label.translatesAutoresizingMaskIntoConstraints = false
        addSubview(label)

        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -12),
            label.topAnchor.constraint(equalTo: topAnchor, constant: 6),
            label.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -6),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func show(_ message: String, in parent: NSView, duration: TimeInterval = 1.5) {
        dismissWork?.cancel()
        label.stringValue = message
        translatesAutoresizingMaskIntoConstraints = false
        if superview !== parent {
            removeFromSuperview()
            parent.addSubview(self, positioned: .above, relativeTo: nil)
            NSLayoutConstraint.activate([
                centerXAnchor.constraint(equalTo: parent.centerXAnchor),
                bottomAnchor.constraint(equalTo: parent.bottomAnchor, constant: -18),
                widthAnchor.constraint(lessThanOrEqualTo: parent.widthAnchor, constant: -32),
            ])
        } else {
            parent.addSubview(self, positioned: .above, relativeTo: nil)
        }
        isHidden = false
        alphaValue = 0
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = 0.12
            animator().alphaValue = 1
        }
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            NSAnimationContext.runAnimationGroup({ ctx in
                ctx.duration = 0.22
                self.animator().alphaValue = 0
            }, completionHandler: { [weak self] in
                self?.isHidden = true
            })
        }
        dismissWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + duration, execute: work)
    }
}
