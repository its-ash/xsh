import AppKit
import UniformTypeIdentifiers

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation {
    private var settingsWindow: NSWindow?
    private var settingsKeyObserver: NSObjectProtocol?
    private var appearanceObserver: NSKeyValueObservation?
    private var pendingURLs: [URL] = []
    private var launched = false
    private var menuStamp = ""

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSWindow.allowsAutomaticWindowTabbing = false
        Session.warmLoginPath()
        Store.shared.start()
        DesktopNotifications.shared.configure()
        NSApp.servicesProvider = self
        rebuildMenu()
        applyAppWide()

        NotificationCenter.default.addObserver(
            forName: .xshSettingsChanged, object: nil, queue: .main
        ) { [weak self] _ in
            self?.rebuildMenu()
            self?.applyAppWide()
        }

        // React to live macOS Light/Dark appearance switches across all terminals.
        appearanceObserver = NSApp.observe(\.effectiveAppearance, options: [.new]) { _, _ in
            DispatchQueue.main.async {
                TerminalWindow.all.forEach { $0.reapply() }
            }
        }

        if !Terminals.restore(), pendingURLs.isEmpty {
            Terminals.newWindow(profile: nil)
        }
        launched = true
        handle(pendingURLs)
        pendingURLs = []
        Updater.checkAtLaunch()
    }

    func applicationWillTerminate(_ notification: Notification) {
        Terminals.isTerminating = true
        Terminals.save()
        Store.shared.flushPendingWrites()
        for w in Array(TerminalWindow.all) {
            w.shutdownAllPanes()
        }
        QuickTerminalController.shared.shutdown()
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if Updater.installing { return .terminateNow }
        let s = Store.shared.string("window.confirm_close")
        let busy = TerminalWindow.all.filter(\.isBusy).count
        guard s == "always" || (s == "processes" && busy > 0) else { return .terminateNow }
        let a = NSAlert()
        a.messageText = "Quit xsh?"
        a.informativeText = busy > 0 ? "Programs still run in \(busy) tab(s). Quitting stops them." : ""
        a.addButton(withTitle: "Quit")
        a.addButton(withTitle: "Cancel")
        return a.runModal() == .alertFirstButtonReturn ? .terminateNow : .terminateCancel
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows { Terminals.newWindow(profile: nil) }
        return true
    }

    private func applyAppWide() {
        switch Store.shared.string("window.appearance") {
        case "light": NSApp.appearance = NSAppearance(named: .aqua)
        case "dark": NSApp.appearance = NSAppearance(named: .darkAqua)
        default: NSApp.appearance = nil
        }
        GlobalHotkey.update()
    }

    // MARK: Files and links from other apps

    func application(_ application: NSApplication, open urls: [URL]) {
        if launched { handle(urls) } else { pendingURLs += urls }
    }

    private func handle(_ urls: [URL]) {
        for u in urls {
            if u.scheme == "ssh" {
                openSSH(u)
            } else if u.isFileURL {
                var isDir: ObjCBool = false
                guard FileManager.default.fileExists(atPath: u.path, isDirectory: &isDir) else { continue }
                if isDir.boolValue {
                    Terminals.newTab(profile: nil, directory: u.path)
                } else {
                    let w = Terminals.newTab(profile: nil, directory: u.deletingLastPathComponent().path)
                    runSoon(in: w, shellQuote(u.path))
                }
            }
        }
    }

    /// A link can come from any web page: check it and ask first. Supports IPv6 (`ssh://[::1]`).
    private func openSSH(_ u: URL) {
        let safeHost = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-:[]")
        let safeUser = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-")
        guard let rawHost = u.host, !rawHost.isEmpty,
              !rawHost.hasPrefix("-"),
              rawHost.unicodeScalars.allSatisfy(safeHost.contains)
        else { return }
        if let user = u.user {
            guard !user.hasPrefix("-"), user.unicodeScalars.allSatisfy(safeUser.contains) else { return }
        }
        let cleanHost: String
        if rawHost.hasPrefix("["), rawHost.hasSuffix("]"), rawHost.count > 2 {
            cleanHost = String(rawHost.dropFirst().dropLast())
        } else {
            cleanHost = rawHost
        }
        let target = (u.user.map { $0 + "@" } ?? "") + cleanHost
        var cmd = "ssh"
        if let port = u.port, (1...65535).contains(port) { cmd += " -p \(port)" }
        cmd += " -- " + shellQuote(target)
        let a = NSAlert()
        a.messageText = "Open an SSH connection to \(target)?"
        a.informativeText = "Another app asked xsh to run:\n\(cmd)"
        a.addButton(withTitle: "Connect")
        a.addButton(withTitle: "Cancel")
        guard a.runModal() == .alertFirstButtonReturn else { return }
        runSoon(in: Terminals.newTab(profile: nil), cmd)
    }

    /// Sends a command line once the shell is ready to read input.
    private func runSoon(in w: TerminalWindow, _ line: String) {
        w.type(line)
    }

    /// Finder service: `New xsh Tab Here`.
    @objc func openFolderService(_ pb: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) {
        let opts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        let urls = pb.readObjects(forClasses: [NSURL.self], options: opts) as? [URL] ?? []
        NSApp.activate(ignoringOtherApps: true)
        handle(urls)
    }

    // MARK: Menu

    private func rebuildMenu() {
        let s = Store.shared
        let names = s.profiles.compactMap { $0["name"] as? String }
        let keyNames = Store.defaults.keys.filter { $0.hasPrefix("keys.") }.sorted()
        let keyStamp = keyNames.map { "\($0)=\(s.string($0))" }.joined(separator: "\u{2}")
        let stamp = names.joined(separator: "\u{1}") + "\u{3}" + keyStamp
        guard stamp != menuStamp else { return }
        menuStamp = stamp
        NSApp.mainMenu = MainMenu.build(delegate: self, profiles: names)
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        if item.action == #selector(reopenClosedTab(_:)) {
            return Terminals.hasClosedTabs
        }
        return true
    }

    @objc func newWindow(_ sender: Any?) { Terminals.newWindow(profile: nil) }
    @objc func newTab(_ sender: Any?) { Terminals.newTab(profile: nil) }
    @objc func reopenClosedTab(_ sender: Any?) { Terminals.reopenClosedTab() }

    private func profile(_ sender: Any?) -> Profile? {
        guard let name = (sender as? NSMenuItem)?.representedObject as? String else { return nil }
        return Store.shared.profiles.map(Profile.init).first { $0.name == name }
    }

    @objc func newTabWithProfile(_ sender: Any?) { Terminals.newTab(profile: profile(sender)) }
    @objc func newWindowWithProfile(_ sender: Any?) { Terminals.newWindow(profile: profile(sender)) }

    @objc func checkForUpdates(_ sender: Any?) { Updater.check(manual: true) }

    @objc func showHelp(_ sender: Any?) {
        if let u = URL(string: "https://github.com/its-ash/xsh#readme") { NSWorkspace.shared.open(u) }
    }

    @objc func showSettings(_ sender: Any?) {
        if settingsWindow == nil {
            let w = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 880, height: 640),
                styleMask: [.titled, .closable, .miniaturizable, .resizable],
                backing: .buffered,
                defer: false)
            w.title = "xsh Settings"
            w.contentViewController = SettingsHost()
            w.setContentSize(NSSize(width: 880, height: 640))
            w.minSize = NSSize(width: 680, height: 420)
            w.isReleasedWhenClosed = false
            w.tabbingMode = .disallowed
            w.center()
            settingsWindow = w
            settingsKeyObserver = NotificationCenter.default.addObserver(
                forName: NSWindow.didBecomeKeyNotification,
                object: w,
                queue: .main
            ) { _ in
                // Restore menu bar and Dock visibility when Settings is focused over a fillsScreen terminal.
                NSApp.presentationOptions = []
            }
        }
        NSApp.presentationOptions = []
        settingsWindow?.makeKeyAndOrderFront(sender)
        NSApp.activate(ignoringOtherApps: true)
    }
}
