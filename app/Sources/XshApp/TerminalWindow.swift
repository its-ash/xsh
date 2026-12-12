import AppKit

/// A thin divider between two panes.
final class Split: NSSplitView {
    override var dividerThickness: CGFloat { 1 }
    override var dividerColor: NSColor { .separatorColor }

    init(vertical: Bool, frame: NSRect) {
        super.init(frame: frame)
        isVertical = vertical
        dividerStyle = .thin
        autoresizingMask = [.width, .height]
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    func applyRatio(_ ratio: Double) {
        let total = isVertical ? bounds.width : bounds.height
        let clamped = min(max(ratio, 0.1), 0.9)
        setPosition((total - dividerThickness) * clamped, ofDividerAt: 0)
    }

    var currentRatio: Double {
        let total = isVertical ? bounds.width : bounds.height
        guard total > dividerThickness, let first = subviews.first else { return 0.5 }
        let part = isVertical ? first.frame.width : first.frame.height
        return Double(min(max(part / (total - dividerThickness), 0.1), 0.9))
    }

    /// Recursive leaf count along the requested axis so N-way splits equalize to 1/N each.
    func leafWeight(vertical axis: Bool) -> Int {
        guard isVertical == axis else { return 1 }
        return subviews.reduce(0) { sum, view in
            sum + ((view as? Split)?.leafWeight(vertical: axis) ?? 1)
        }
    }

    func equalize() {
        guard subviews.count == 2 else { return }
        let w0 = (subviews[0] as? Split)?.leafWeight(vertical: isVertical) ?? 1
        let w1 = (subviews[1] as? Split)?.leafWeight(vertical: isVertical) ?? 1
        let totalWeight = max(w0 + w1, 2)
        let total = isVertical ? bounds.width : bounds.height
        let pos = (total - dividerThickness) * CGFloat(w0) / CGFloat(totalWeight)
        setPosition(pos, ofDividerAt: 0)
        subviews.compactMap { $0 as? Split }.forEach { $0.equalize() }
    }

    func adjustDivider(by delta: CGFloat) {
        let total = isVertical ? bounds.width : bounds.height
        let usable = total - dividerThickness
        guard usable > 40, let first = subviews.first else { return }
        let cur = isVertical ? first.frame.width : first.frame.height
        let target = min(max(cur + delta, usable * 0.1), usable * 0.9)
        setPosition(target, ofDividerAt: 0)
    }
}

enum FocusDirection { case left, right, up, down }

/// A saved pane layout.
indirect enum Layout {
    case pane(cwd: String?, profile: String?)
    case split(vertical: Bool, ratio: Double, Layout, Layout)

    var plist: [String: Any] {
        switch self {
        case let .pane(cwd, profile):
            return ["cwd": cwd ?? "", "profile": profile ?? ""]
        case let .split(v, r, a, b):
            return ["vertical": v, "ratio": r, "a": a.plist, "b": b.plist]
        }
    }

    init?(plist: [String: Any]) {
        if let v = plist["vertical"] as? Bool,
           let a = (plist["a"] as? [String: Any]).flatMap(Layout.init(plist:)),
           let b = (plist["b"] as? [String: Any]).flatMap(Layout.init(plist:)) {
            let r = (plist["ratio"] as? NSNumber)?.doubleValue ?? 0.5
            self = .split(vertical: v, ratio: r, a, b)
        } else if plist["cwd"] != nil {
            let (c, p) = (plist["cwd"] as? String ?? "", plist["profile"] as? String ?? "")
            self = .pane(cwd: c.isEmpty ? nil : c, profile: p.isEmpty ? nil : p)
        } else {
            return nil
        }
    }
}

/// Transparent top drag strip so hidden-titlebar windows remain draggable.
private final class TitlebarDragView: NSView {
    static let height: CGFloat = 10

    override var mouseDownCanMoveWindow: Bool { true }

    override func mouseDown(with event: NSEvent) {
        if event.clickCount == 2 {
            window?.performZoom(nil)
        } else {
            window?.performDrag(with: event)
        }
    }
}

/// Root content view that forwards macOS Light/Dark appearance switches live.
private final class AppearanceObservingView: NSView {
    var onAppearanceChange: (() -> Void)?

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        onAppearanceChange?()
    }
}

/// Amber banner displayed when Broadcast Input is active in a tab.
private final class BroadcastBannerView: NSView {
    static let height: CGFloat = 24

    private let icon = NSImageView()
    private let label = NSTextField(labelWithString: "")
    private let stopButton = NSButton(title: "Stop", target: nil, action: nil)
    var onStop: (() -> Void)?

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.systemOrange.withAlphaComponent(0.22).cgColor
        layer?.borderColor = NSColor.systemOrange.withAlphaComponent(0.65).cgColor
        layer?.borderWidth = 1

        icon.image = NSImage(systemSymbolName: "dot.radiowaves.left.and.right", accessibilityDescription: "Broadcast")
        icon.contentTintColor = .systemOrange
        icon.translatesAutoresizingMaskIntoConstraints = false

        label.font = .systemFont(ofSize: 11, weight: .semibold)
        label.textColor = .systemOrange
        label.lineBreakMode = .byTruncatingTail
        label.translatesAutoresizingMaskIntoConstraints = false

        stopButton.bezelStyle = .inline
        stopButton.controlSize = .mini
        stopButton.target = self
        stopButton.action = #selector(stopClicked)
        stopButton.translatesAutoresizingMaskIntoConstraints = false

        addSubview(icon)
        addSubview(label)
        addSubview(stopButton)

        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 14),
            icon.heightAnchor.constraint(equalToConstant: 14),
            label.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
            label.trailingAnchor.constraint(lessThanOrEqualTo: stopButton.leadingAnchor, constant: -8),
            stopButton.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            stopButton.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    func update(paneCount: Int) {
        label.stringValue = "Broadcast Input Active — typing sends to all \(paneCount) panes"
    }

    @objc private func stopClicked() { onStop?() }
}

/// Sends full screen to xsh's own screen-fill mode and handles `Cmd+1`–`Cmd+9` tab switching.
final class TerminalNSWindow: NSWindow {
    override func toggleFullScreen(_ sender: Any?) {
        guard let controller = windowController as? TerminalWindow else {
            super.toggleFullScreen(sender)
            return
        }
        controller.toggleScreenFill()
    }

    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect {
        if (windowController as? TerminalWindow)?.fillsScreen == true { return frameRect }
        return super.constrainFrameRect(frameRect, to: screen)
    }

    override func sendEvent(_ event: NSEvent) {
        if event.type == .keyDown,
           let controller = windowController as? TerminalWindow,
           let active = controller.active,
           active.exited,
           firstResponder === active.surface {
            let mods = event.modifierFlags.intersection([.command, .control, .option])
            if mods.isEmpty, event.keyCode == 36 || event.keyCode == 76 {
                active.restart()
                return
            }
        }
        super.sendEvent(event)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection([.command, .shift, .option, .control])
        if mods == .command,
           let chars = event.charactersIgnoringModifiers,
           chars.count == 1,
           let digit = Int(chars),
           (1...9).contains(digit),
           let group = tabGroup,
           group.windows.count > 1 {
            let target = digit == 9
                ? group.windows.last
                : (digit - 1 < group.windows.count ? group.windows[digit - 1] : nil)
            if let target {
                group.selectedWindow = target
                target.makeKeyAndOrderFront(nil)
                return true
            }
        }
        return super.performKeyEquivalent(with: event)
    }

    override func validateMenuItem(_ item: NSMenuItem) -> Bool {
        if let controller = windowController as? TerminalWindow {
            switch item.action {
            case #selector(toggleFullScreen(_:)):
                item.title = controller.fillsScreen ? "Exit Full Screen" : "Enter Full Screen"
                return true
            case #selector(TerminalWindow.toggleZoomPane(_:)):
                item.title = controller.isZoomed ? "Unzoom Pane" : "Zoom Pane"
                return controller.paneCount > 1 || controller.isZoomed
            case #selector(TerminalWindow.toggleBroadcastInput(_:)):
                item.state = controller.broadcastInput ? .on : .off
                return true
            case #selector(TerminalWindow.swapPane(_:)),
                 #selector(TerminalWindow.detachPane(_:)):
                return controller.paneCount > 1
            default:
                break
            }
        }
        return super.validateMenuItem(item)
    }
}

/// One native window, which macOS shows as one tab of a tab group.
final class TerminalWindow: NSWindowController, NSWindowDelegate {
    static private(set) var all: [TerminalWindow] = []

    private let host = NSView()
    private let blur = NSVisualEffectView()
    private let dragStrip = TitlebarDragView()
    private let broadcastBanner = BroadcastBannerView()
    private var observer: NSKeyValueObservation?
    private var settings: NSObjectProtocol?
    private var screenObserver: NSObjectProtocol?
    private var skipConfirm = false
    private(set) var active: Pane?
    /// The frame to go back to, while the window fills its screen.
    private(set) var screenFillRestore: NSRect?
    var customTitle: String?
    private(set) var broadcastInput = false

    // Zoom state: preserves the full split tree while maximizing one pane.
    private var zoomedPane: Pane?
    private var zoomSavedRoot: NSView?
    private var zoomPlaceholder: NSView?
    private var zoomSavedRatios: [ObjectIdentifier: Double] = [:]

    var isZoomed: Bool { zoomedPane != nil }

    /// Whether the window is in xsh's full screen.
    var fillsScreen: Bool { screenFillRestore != nil }

    var panes: [Pane] {
        func walk(_ v: NSView) -> [Pane] {
            if let placeholder = zoomPlaceholder, v === placeholder, let z = zoomedPane {
                return [z]
            }
            if let p = v as? Pane { return [p] }
            return v.subviews.flatMap(walk)
        }
        if let saved = zoomSavedRoot {
            return walk(saved)
        }
        return walk(host)
    }

    var paneCount: Int { panes.count }
    var isBusy: Bool { panes.contains(where: \.isBusy) }

    // MARK: Open

    init(
        layout: Layout,
        sizedFrom other: NSWindow? = nil,
        savedFrame: NSRect? = nil,
        activePaneIndex: Int? = nil,
        customTitle: String? = nil
    ) {
        self.customTitle = customTitle
        let window = TerminalNSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 800, height: 500),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false)
        super.init(window: window)
        configureChrome(window: window)

        if let savedFrame {
            window.setFrame(savedFrame, display: false)
        } else if let other {
            window.setFrame(other.frame, display: false)
        } else {
            let s = Store.shared
            let font = Fonts.make(profile: nil)
            let cell = Fonts.cell(font, lineSpacing: CGFloat(max(s.int("font.line_spacing"), 50)) / 100)
            let pad = CGFloat(max(s.int("window.padding"), 0)) * 2
            window.setContentSize(NSSize(
                width: cell.width * CGFloat(max(s.int("window.columns"), 20)) + pad,
                height: cell.height * CGFloat(max(s.int("window.rows"), 5)) + pad))
        }

        applyWindowSettings()
        let first = build(layout, frame: host.bounds)
        first.autoresizingMask = [.width, .height]
        host.addSubview(first)
        applyRatios(layout, to: first)
        if savedFrame == nil, other == nil, let pane = first as? Pane { fit(pane) }

        let allPanes = panes
        let targetPane: Pane? = activePaneIndex.flatMap { allPanes.indices.contains($0) ? allPanes[$0] : nil } ?? allPanes.first
        focus(targetPane)
        syncHeaders()
        installObservers(window: window)
        Self.all.append(self)
    }

    /// Creates a new tab adopting an existing live `Pane` (used by Detach Pane).
    init(adopting pane: Pane, sizedFrom other: NSWindow?) {
        let window = TerminalNSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 800, height: 500),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false)
        super.init(window: window)
        configureChrome(window: window)
        if let other {
            window.setFrame(other.frame, display: false)
        }
        applyWindowSettings()
        pane.removeFromSuperview()
        pane.owner = self
        pane.isZoomed = false
        pane.showsHeader = false
        pane.translatesAutoresizingMaskIntoConstraints = true
        pane.autoresizingMask = [.width, .height]
        pane.frame = host.bounds
        host.addSubview(pane)
        focus(pane)
        syncHeaders()
        installObservers(window: window)
        Self.all.append(self)
    }

    private func configureChrome(window: TerminalNSWindow) {
        window.delegate = self
        window.tabbingIdentifier = "xsh"
        window.title = "xsh"
        window.isRestorable = false
        window.isReleasedWhenClosed = false

        let root = AppearanceObservingView(frame: window.contentLayoutRect)
        root.autoresizingMask = [.width, .height]
        root.onAppearanceChange = { [weak self] in self?.reapply() }

        blur.frame = root.bounds
        blur.autoresizingMask = [.width, .height]
        blur.blendingMode = .behindWindow
        blur.material = .underWindowBackground
        blur.state = .active
        root.addSubview(blur)

        host.frame = root.bounds
        host.autoresizingMask = [.width, .height]
        root.addSubview(host)

        broadcastBanner.isHidden = true
        broadcastBanner.onStop = { [weak self] in self?.setBroadcastInput(false) }
        root.addSubview(broadcastBanner)

        dragStrip.isHidden = true
        root.addSubview(dragStrip)

        window.contentView = root
    }

    private func installObservers(window: NSWindow) {
        observer = window.observe(\.firstResponder, options: [.new]) { [weak self] _, _ in
            self?.responderChanged()
        }
        settings = NotificationCenter.default.addObserver(
            forName: .xshSettingsChanged, object: nil, queue: .main
        ) { [weak self] _ in self?.reapply() }
        screenObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main
        ) { [weak self] _ in self?.refitScreenFillIfNeeded() }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    deinit {
        if let settings { NotificationCenter.default.removeObserver(settings) }
        if let screenObserver { NotificationCenter.default.removeObserver(screenObserver) }
    }

    private func fit(_ pane: Pane) {
        guard let window else { return }
        pane.layoutSubtreeIfNeeded()
        let s = Store.shared
        let (size, dims) = (pane.surface.frame.size, pane.surface.terminalDimensions)
        guard dims.cols > 0, dims.rows > 0 else { return }
        let want = NSSize(
            width: size.width / CGFloat(dims.cols) * CGFloat(max(s.int("window.columns"), 20)),
            height: size.height / CGFloat(dims.rows) * CGFloat(max(s.int("window.rows"), 5)))
        let content = window.contentLayoutRect.size
        window.setContentSize(NSSize(
            width: content.width + ceil(want.width - size.width),
            height: content.height + ceil(want.height - size.height)))
        layoutChrome()
        pane.layoutSubtreeIfNeeded()
    }

    private func build(_ layout: Layout, frame: NSRect) -> NSView {
        switch layout {
        case let .pane(cwd, name):
            let p = name.flatMap { n in Store.shared.profiles.map(Profile.init).first { $0.name == n } }
            return makePane(profile: p, directory: cwd, frame: frame)
        case let .split(vertical, _, a, b):
            let s = Split(vertical: vertical, frame: frame)
            s.addSubview(build(a, frame: frame))
            s.addSubview(build(b, frame: frame))
            return s
        }
    }

    private func applyRatios(_ layout: Layout, to view: NSView) {
        guard case let .split(_, ratio, a, b) = layout, let s = view as? Split, s.subviews.count == 2 else { return }
        s.applyRatio(ratio)
        applyRatios(a, to: s.subviews[0])
        applyRatios(b, to: s.subviews[1])
    }

    private func makePane(profile: Profile?, directory: String?, frame: NSRect) -> Pane {
        let p = Pane(profile: profile, directory: directory, frame: frame)
        p.owner = self
        return p
    }

    func layoutSnapshot() -> Layout {
        func snap(_ v: NSView) -> Layout? {
            if let placeholder = zoomPlaceholder, v === placeholder, let z = zoomedPane {
                return .pane(cwd: z.cwd, profile: z.profile?.name)
            }
            if let p = v as? Pane { return .pane(cwd: p.cwd, profile: p.profile?.name) }
            if let s = v as? Split, s.subviews.count == 2, let a = snap(s.subviews[0]), let b = snap(s.subviews[1]) {
                let ratio = zoomSavedRatios[ObjectIdentifier(s)] ?? s.currentRatio
                return .split(vertical: s.isVertical, ratio: ratio, a, b)
            }
            return v.subviews.lazy.compactMap(snap).first
        }
        let rootView = zoomSavedRoot ?? host
        return snap(rootView) ?? .pane(cwd: nil, profile: nil)
    }

    var activePaneIndex: Int {
        guard let active else { return 0 }
        return panes.firstIndex(of: active) ?? 0
    }

    // MARK: Settings

    private var baseContentRect: NSRect {
        guard let window, let root = window.contentView else { return .zero }
        return Store.shared.string("window.titlebar") == "transparent" || fillsScreen
            ? root.convert(window.contentLayoutRect, from: nil)
            : root.bounds
    }

    private func layoutChrome() {
        guard let root = window?.contentView else { return }
        var rect = baseContentRect
        let bar = fillsScreen ? "transparent" : Store.shared.string("window.titlebar")
        let showDrag = bar == "hidden" && !fillsScreen
        dragStrip.isHidden = !showDrag
        if showDrag {
            dragStrip.frame = NSRect(
                x: 0,
                y: root.bounds.height - TitlebarDragView.height,
                width: root.bounds.width,
                height: TitlebarDragView.height)
            root.addSubview(dragStrip, positioned: .above, relativeTo: nil)
        }
        if broadcastInput {
            let bannerH = BroadcastBannerView.height
            broadcastBanner.isHidden = false
            broadcastBanner.update(paneCount: paneCount)
            broadcastBanner.frame = NSRect(x: rect.minX, y: rect.maxY - bannerH, width: rect.width, height: bannerH)
            rect.size.height = max(rect.height - bannerH, 0)
        } else {
            broadcastBanner.isHidden = true
        }
        host.frame = rect
    }

    private func applyWindowSettings() {
        guard let window else { return }
        let s = Store.shared
        let bar = fillsScreen ? "transparent" : s.string("window.titlebar")
        window.isMovable = !fillsScreen
        window.titlebarAppearsTransparent = bar != "native"
        window.titleVisibility = bar == "hidden" || fillsScreen ? .hidden : .visible
        if bar == "native" {
            window.styleMask.remove(.fullSizeContentView)
        } else {
            window.styleMask.insert(.fullSizeContentView)
        }
        for b in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
            window.standardWindowButton(b)?.isHidden = bar == "hidden"
        }
        window.level = s.bool("window.always_on_top") ? .floating : .normal

        let opacity = CGFloat(min(max(s.int("window.opacity"), 10), 100)) / 100
        let bg = Palette.current(profile: nil).background
        let useBlur = s.bool("window.blur") && opacity < 1
        blur.isHidden = !useBlur
        window.isOpaque = opacity >= 1
        // Always keep window background clear when translucent so Surface/Pane never double-composite alpha.
        window.backgroundColor = opacity < 1 ? .clear : bg
        window.hasShadow = true
        layoutChrome()
    }

    func reapply() {
        applyWindowSettings()
        panes.forEach { $0.apply() }
        syncTabBar()
    }

    func syncTabBar() {
        guard let window, let group = window.tabGroup else { return }
        let always = Store.shared.string("window.tab_bar") == "always"
        if group.windows.count == 1, group.isTabBarVisible != always {
            window.toggleTabBar(nil)
        }
    }

    // MARK: Focus

    private func responderChanged() {
        guard let view = window?.firstResponder as? NSView else { return }
        if let pane = panes.first(where: { view === $0.surface || view.isDescendant(of: $0.surface) }) {
            setActive(pane)
        }
    }

    private func setActive(_ pane: Pane) {
        let changed = active !== pane
        active = pane
        panes.forEach { $0.focused = $0 === pane }
        updateTitle()
        if changed { Terminals.scheduleSave() }
    }

    func focus(_ pane: Pane?) {
        guard let pane else { return }
        if isZoomed && pane !== zoomedPane { unzoom() }
        setActive(pane)
        window?.makeFirstResponder(pane.surface)
    }

    func updateTitle() {
        guard let window, let pane = active else { return }
        let dir = pane.cwd
        let baseTitle: String
        if let custom = customTitle, !custom.isEmpty {
            baseTitle = custom
        } else {
            baseTitle = pane.title.isEmpty
                ? (dir.map { ($0 as NSString).abbreviatingWithTildeInPath } ?? "xsh")
                : pane.title
        }
        let hasBadge = !window.isKeyWindow && panes.contains(where: \.hasActivityBadge)
        let tabTitle = hasBadge ? "● \(baseTitle)" : baseTitle
        if window.title != baseTitle {
            window.title = baseTitle
        }
        if window.tab.title != tabTitle {
            window.tab.title = tabTitle
        }
        let url = dir.map { URL(fileURLWithPath: $0) }
        if window.representedURL != url {
            window.representedURL = url
        }
    }

    @objc func focusNextPane(_ sender: Any?) { cycle(1) }
    @objc func focusPreviousPane(_ sender: Any?) { cycle(-1) }
    @objc func focusLeft(_ sender: Any?) { move(.left) }
    @objc func focusRight(_ sender: Any?) { move(.right) }
    @objc func focusUp(_ sender: Any?) { move(.up) }
    @objc func focusDown(_ sender: Any?) { move(.down) }

    private func cycle(_ by: Int) {
        if isZoomed { unzoom() }
        let list = panes
        guard let a = active, let i = list.firstIndex(of: a), !list.isEmpty else { return }
        focus(list[(i + by + list.count) % list.count])
    }

    private func move(_ d: FocusDirection) {
        if isZoomed { unzoom() }
        guard let a = active else { return }
        let from = a.convert(a.bounds, to: nil)
        let candidates = panes.filter { $0 !== a }.map { ($0, $0.convert($0.bounds, to: nil)) }.filter { _, r in
            switch d {
            case .left: return r.maxX <= from.minX + 1 && r.maxY > from.minY && r.minY < from.maxY
            case .right: return r.minX >= from.maxX - 1 && r.maxY > from.minY && r.minY < from.maxY
            case .up: return r.minY >= from.maxY - 1 && r.maxX > from.minX && r.minX < from.maxX
            case .down: return r.maxY <= from.minY + 1 && r.maxX > from.minX && r.minX < from.maxX
            }
        }
        let gap = { (r: NSRect) -> CGFloat in
            switch d {
            case .left: return from.minX - r.maxX
            case .right: return r.minX - from.maxX
            case .up: return r.minY - from.maxY
            case .down: return from.minY - r.maxY
            }
        }
        focus(candidates.min { gap($0.1) < gap($1.1) }?.0)
    }

    // MARK: Split, zoom, resize, swap, detach, broadcast, close

    @objc func splitRight(_ sender: Any?) { split(active, vertical: true) }
    @objc func splitDown(_ sender: Any?) { split(active, vertical: false) }

    @objc func splitRightWithProfile(_ sender: Any?) {
        split(active, vertical: true, overrideProfile: profileFromMenuItem(sender))
    }

    @objc func splitDownWithProfile(_ sender: Any?) {
        split(active, vertical: false, overrideProfile: profileFromMenuItem(sender))
    }

    private func profileFromMenuItem(_ sender: Any?) -> Profile? {
        guard let name = (sender as? NSMenuItem)?.representedObject as? String else { return nil }
        return Store.shared.profiles.map(Profile.init).first { $0.name == name }
    }

    private func split(_ target: Pane?, vertical: Bool, overrideProfile: Profile? = nil) {
        if isZoomed { unzoom() }
        guard let pane = target, let parent = pane.superview else { return }
        let frame = pane.frame
        let node = Split(vertical: vertical, frame: frame)
        node.autoresizingMask = pane.autoresizingMask
        parent.replaceSubview(pane, with: node)
        pane.frame = node.bounds
        node.addSubview(pane)
        let new = makePane(profile: overrideProfile ?? pane.profile, directory: pane.cwd, frame: node.bounds)
        node.addSubview(new)
        node.adjustSubviews()
        node.equalize()
        syncHeaders()
        focus(new)
        if broadcastInput { layoutChrome() }
        Terminals.scheduleSave()
    }

    private func syncHeaders() {
        let list = panes
        list.forEach { $0.showsHeader = list.count > 1 }
    }

    @objc func equalizePanes(_ sender: Any?) {
        if isZoomed { unzoom() }
        host.subviews.compactMap { $0 as? Split }.forEach { $0.equalize() }
        Terminals.scheduleSave()
    }

    // MARK: Pane Zoom

    private func snapshotRatios(_ root: NSView) -> [ObjectIdentifier: Double] {
        var map: [ObjectIdentifier: Double] = [:]
        func walk(_ v: NSView) {
            if let s = v as? Split {
                map[ObjectIdentifier(s)] = s.currentRatio
            }
            v.subviews.forEach(walk)
        }
        walk(root)
        return map
    }

    private func restoreRatios(_ root: NSView, from map: [ObjectIdentifier: Double]) {
        func walk(_ v: NSView) {
            if let s = v as? Split {
                if let r = map[ObjectIdentifier(s)] { s.applyRatio(r) }
                s.subviews.forEach(walk)
            }
        }
        walk(root)
    }

    @objc func toggleZoomPane(_ sender: Any?) {
        if isZoomed {
            unzoom()
            return
        }
        guard paneCount > 1,
              let pane = active,
              let root = host.subviews.first,
              let parent = pane.superview
        else { return }
        zoomSavedRatios = snapshotRatios(root)
        let placeholder = NSView(frame: pane.frame)
        placeholder.autoresizingMask = pane.autoresizingMask
        parent.replaceSubview(pane, with: placeholder)
        root.removeFromSuperview()

        zoomSavedRoot = root
        zoomPlaceholder = placeholder
        zoomedPane = pane

        pane.translatesAutoresizingMaskIntoConstraints = true
        pane.autoresizingMask = [.width, .height]
        pane.frame = host.bounds
        host.addSubview(pane)
        pane.isZoomed = true
        focus(pane)
    }

    private func unzoom() {
        guard let pane = zoomedPane,
              let root = zoomSavedRoot,
              let placeholder = zoomPlaceholder,
              let parent = placeholder.superview
        else { return }
        let saved = zoomSavedRatios
        zoomedPane = nil
        zoomSavedRoot = nil
        zoomPlaceholder = nil
        zoomSavedRatios = [:]

        pane.isZoomed = false
        pane.removeFromSuperview()
        root.frame = host.bounds
        root.autoresizingMask = [.width, .height]
        host.addSubview(root)
        pane.frame = placeholder.frame
        pane.autoresizingMask = placeholder.autoresizingMask
        parent.replaceSubview(placeholder, with: pane)
        if let split = parent as? NSSplitView { split.adjustSubviews() }
        restoreRatios(root, from: saved)
        syncHeaders()
        focus(pane)
    }

    // MARK: Keyboard Pane Resize

    @objc func resizeLeft(_ sender: Any?) { resizeActive(vertical: true, delta: -40) }
    @objc func resizeRight(_ sender: Any?) { resizeActive(vertical: true, delta: 40) }
    @objc func resizeUp(_ sender: Any?) { resizeActive(vertical: false, delta: -40) }
    @objc func resizeDown(_ sender: Any?) { resizeActive(vertical: false, delta: 40) }

    private func resizeActive(vertical: Bool, delta: CGFloat) {
        guard !isZoomed, let pane = active else { return }
        var cursor: NSView? = pane.superview
        while let view = cursor, view !== host {
            if let split = view as? Split, split.isVertical == vertical {
                split.adjustDivider(by: delta)
                Terminals.scheduleSave()
                return
            }
            cursor = view.superview
        }
    }

    // MARK: Swap Pane

    @objc func swapPane(_ sender: Any?) {
        if isZoomed { unzoom() }
        let list = panes
        guard list.count > 1,
              let a = active,
              let idx = list.firstIndex(of: a)
        else { return }
        let b = list[(idx + 1) % list.count]
        guard let parentA = a.superview as? Split,
              let parentB = b.superview as? Split
        else { return }

        if parentA === parentB {
            let ratio = parentA.currentRatio
            let subviews = parentA.subviews
            guard subviews.count == 2 else { return }
            let first = subviews[0]
            let second = subviews[1]
            first.removeFromSuperview()
            second.removeFromSuperview()
            parentA.addSubview(second)
            parentA.addSubview(first)
            parentA.adjustSubviews()
            parentA.applyRatio(ratio)
        } else {
            let ratioA = parentA.currentRatio
            let ratioB = parentB.currentRatio
            let frameA = a.frame
            let frameB = b.frame
            let placeholder = NSView(frame: frameA)
            parentA.replaceSubview(a, with: placeholder)
            a.frame = frameB
            parentB.replaceSubview(b, with: a)
            b.frame = frameA
            parentA.replaceSubview(placeholder, with: b)
            parentA.adjustSubviews()
            parentB.adjustSubviews()
            parentA.applyRatio(ratioA)
            parentB.applyRatio(ratioB)
        }
        focus(a)
        Terminals.scheduleSave()
    }

    // MARK: Detach Pane to New Tab

    @objc func detachPane(_ sender: Any?) {
        if isZoomed { unzoom() }
        guard paneCount > 1,
              let pane = active,
              let node = pane.superview as? Split,
              let sibling = node.subviews.first(where: { $0 !== pane }),
              let up = node.superview
        else { return }

        let others = panes.filter { $0 !== pane }
        let frame = node.frame
        let mask = node.autoresizingMask
        pane.removeFromSuperview()
        sibling.removeFromSuperview()
        up.replaceSubview(node, with: sibling)
        sibling.autoresizingMask = mask
        sibling.frame = up is NSSplitView ? frame : up.bounds
        if !(up is NSSplitView) { sibling.translatesAutoresizingMaskIntoConstraints = true }
        (up as? NSSplitView)?.adjustSubviews()
        sibling.needsLayout = true
        sibling.needsDisplay = true
        syncHeaders()
        focus(others.first)
        if broadcastInput { layoutChrome() }

        let detached = TerminalWindow(adopting: pane, sizedFrom: window)
        detached.adoptScreenFill(from: self)
        addTab(detached)
        Terminals.scheduleSave()
    }

    // MARK: Broadcast Input

    @objc func toggleBroadcastInput(_ sender: Any?) {
        setBroadcastInput(!broadcastInput)
    }

    func setBroadcastInput(_ enabled: Bool) {
        guard broadcastInput != enabled else { return }
        broadcastInput = enabled
        layoutChrome()
        active?.showToast(enabled ? "Broadcast input enabled" : "Broadcast input disabled")
    }

    func broadcast(_ bytes: [UInt8], from sender: Pane) {
        guard broadcastInput else { return }
        for pane in panes where pane !== sender && !pane.exited {
            pane.surface.suppressBroadcast = true
            pane.surface.send(data: bytes[...])
            pane.surface.suppressBroadcast = false
        }
    }

    // MARK: Semantic prompts & Quick Select

    @objc func jumpPrevPrompt(_ sender: Any?) { active?.jumpToPreviousPrompt() }
    @objc func jumpNextPrompt(_ sender: Any?) { active?.jumpToNextPrompt() }
    @objc func copyLastOutput(_ sender: Any?) { active?.copyLastCommandOutput() }
    @objc func quickSelect(_ sender: Any?) { active?.startQuickSelect() }

    // MARK: Remove / Close

    /// Removes a pane. The window closes with its last pane.
    func remove(_ pane: Pane) {
        if isZoomed { unzoom() }
        let others = panes.filter { $0 !== pane }
        guard let node = pane.superview as? Split,
              let sibling = node.subviews.first(where: { $0 !== pane }),
              let up = node.superview
        else {
            pane.shutdown()
            skipConfirm = true
            window?.close()
            return
        }
        let frame = node.frame
        let mask = node.autoresizingMask
        pane.shutdown()
        sibling.removeFromSuperview()
        up.replaceSubview(node, with: sibling)
        sibling.autoresizingMask = mask
        sibling.frame = up is NSSplitView ? frame : up.bounds
        if !(up is NSSplitView) { sibling.translatesAutoresizingMaskIntoConstraints = true }
        (up as? NSSplitView)?.adjustSubviews()
        sibling.needsLayout = true
        sibling.needsDisplay = true
        syncHeaders()
        if broadcastInput && others.count <= 1 {
            broadcastInput = false
        }
        layoutChrome()
        focus(active === pane ? others.first : active)
        Terminals.scheduleSave()
    }

    func shutdownAllPanes() {
        panes.forEach { $0.shutdown() }
    }

    /// `Close`: the active pane, then the tab.
    @objc func closePane(_ sender: Any?) {
        guard let pane = active else { return }
        requestClose(pane)
    }

    /// Closes `pane` after the usual question. The last pane closes the tab.
    func requestClose(_ pane: Pane) {
        if paneCount == 1 {
            window?.performClose(nil)
            return
        }
        if confirm("Close this pane?", busy: pane.isBusy) { remove(pane) }
    }

    private func confirm(_ question: String, busy: Bool) -> Bool {
        let mode = Store.shared.string("window.confirm_close")
        guard mode == "always" || (mode == "processes" && busy) else { return true }
        let a = NSAlert()
        a.messageText = question
        a.informativeText = busy ? "A program still runs in it. Closing stops the program." : ""
        a.addButton(withTitle: "Close")
        a.addButton(withTitle: "Cancel")
        return a.runModal() == .alertFirstButtonReturn
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        skipConfirm || confirm("Close this tab?", busy: isBusy)
    }

    func windowWillClose(_ notification: Notification) {
        if !Terminals.isTerminating {
            Terminals.recordClosedTab(layout: layoutSnapshot(), customTitle: customTitle)
        }
        shutdownAllPanes()
        observer = nil
        Self.all.removeAll { $0 === self }
        if fillsScreen, !Self.all.contains(where: \.fillsScreen) {
            NSApp.presentationOptions = []
        }
        if !Terminals.isTerminating {
            Terminals.scheduleSave()
        }
        if Store.shared.bool("window.quit_when_last_closed"), Self.all.isEmpty {
            NSApp.terminate(nil)
        }
    }

    func windowDidBecomeKey(_ notification: Notification) {
        panes.forEach {
            $0.focused = $0 === active
            if $0 === active || paneCount == 1 {
                $0.hasActivityBadge = false
            }
        }
        updateTitle()
        updatePresentation()
        Terminals.scheduleSave()
    }

    func windowDidResize(_ notification: Notification) {
        layoutChrome()
        Terminals.scheduleSave()
    }

    func windowDidMove(_ notification: Notification) {
        Terminals.scheduleSave()
    }

    // MARK: Full screen

    func toggleScreenFill() {
        guard let window else { return }
        let group = (window.tabbedWindows ?? [window]).compactMap { $0.windowController as? TerminalWindow }
        if let restore = screenFillRestore {
            for w in group {
                w.screenFillRestore = nil
                w.applyWindowSettings()
            }
            updatePresentation()
            window.setFrame(restore, display: true)
        } else {
            guard let screen = window.screen ?? NSScreen.main else { return }
            let restore = window.frame
            for w in group {
                w.screenFillRestore = restore
                w.applyWindowSettings()
            }
            updatePresentation()
            window.setFrame(screenFillFrame(for: screen), display: true)
        }
        layoutChrome()
    }

    private func screenFillFrame(for screen: NSScreen) -> NSRect {
        var frame = screen.frame
        frame.size.height -= screen.safeAreaInsets.top
        return frame
    }

    private func refitScreenFillIfNeeded() {
        guard fillsScreen, let window, let screen = window.screen ?? NSScreen.main else { return }
        window.setFrame(screenFillFrame(for: screen), display: true)
        layoutChrome()
    }

    /// A new tab in a window that fills the screen fills it too.
    func adoptScreenFill(from other: TerminalWindow) {
        guard let restore = other.screenFillRestore else { return }
        screenFillRestore = restore
        applyWindowSettings()
    }

    private func updatePresentation() {
        NSApp.presentationOptions = fillsScreen ? [.autoHideMenuBar, .autoHideDock] : []
    }

    // MARK: Tabs

    /// The `+` button of the tab bar.
    override func newWindowForTab(_ sender: Any?) {
        Terminals.newTab(profile: nil)
    }

    func addTab(_ other: TerminalWindow) {
        guard let w = window, let o = other.window else { return }
        w.addTabbedWindow(o, ordered: .above)
        o.makeKeyAndOrderFront(nil)
        Terminals.scheduleSave()
    }

    @objc func duplicateTab(_ sender: Any?) {
        let w = TerminalWindow(layout: layoutSnapshot(), sizedFrom: window, activePaneIndex: activePaneIndex, customTitle: customTitle)
        w.adoptScreenFill(from: self)
        addTab(w)
    }

    @objc func renameTab(_ sender: Any?) {
        guard let window else { return }
        let alert = NSAlert()
        alert.messageText = "Rename Tab"
        alert.informativeText = "Leave empty to use the automatic title."
        alert.addButton(withTitle: "Rename")
        alert.addButton(withTitle: "Cancel")
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 280, height: 24))
        field.stringValue = customTitle ?? window.title
        field.placeholderString = "Tab title"
        alert.accessoryView = field
        alert.window.initialFirstResponder = field
        alert.beginSheetModal(for: window) { [weak self] resp in
            guard let self, resp == .alertFirstButtonReturn else { return }
            let trimmed = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            self.customTitle = trimmed.isEmpty ? nil : trimmed
            self.updateTitle()
            Terminals.scheduleSave()
        }
    }

    // MARK: Edit menu

    @objc func clearScrollback(_ sender: Any?) { active?.surface.clearScrollback() }
    @objc func resetTerminal(_ sender: Any?) { active?.surface.resetToInitialState() }

    @objc func biggerText(_ sender: Any?) { Terminals.changeFont(by: 1) }
    @objc func smallerText(_ sender: Any?) { Terminals.changeFont(by: -1) }
    @objc func defaultText(_ sender: Any?) { Terminals.changeFont(by: nil) }

    /// Runs a line in the active pane, waiting until the shell is ready.
    func type(_ line: String) {
        active?.enqueueWhenReady(line)
    }
}

// MARK: - Quick Terminal Floating Overlay

private final class QuickTerminalPanel: NSPanel {
    weak var quickPane: Pane?
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }

    override func sendEvent(_ event: NSEvent) {
        if event.type == .keyDown,
           let pane = quickPane,
           pane.exited,
           firstResponder === pane.surface {
            let mods = event.modifierFlags.intersection([.command, .control, .option])
            if mods.isEmpty, event.keyCode == 36 || event.keyCode == 76 {
                pane.restart()
                return
            }
        }
        super.sendEvent(event)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection([.command, .shift, .option, .control])
        if mods == .command, let ch = event.charactersIgnoringModifiers?.lowercased() {
            switch ch {
            case "w":
                QuickTerminalController.shared.hide()
                return true
            case "k":
                quickPane?.surface.clearScrollback()
                return true
            default:
                break
            }
        }
        return super.performKeyEquivalent(with: event)
    }
}

final class QuickTerminalController: NSObject, NSWindowDelegate {
    static let shared = QuickTerminalController()

    private static let heightKey = "xsh.quickTerminalHeight"
    private var panel: QuickTerminalPanel?
    private var pane: Pane?
    private var blur: NSVisualEffectView?
    private var settingsObserver: NSObjectProtocol?
    private var visible = false

    private override init() {
        super.init()
    }

    func toggle() {
        if visible {
            hide()
        } else {
            show()
        }
    }

    func shutdown() {
        if let settingsObserver { NotificationCenter.default.removeObserver(settingsObserver) }
        settingsObserver = nil
        pane?.shutdown()
        pane = nil
        panel?.orderOut(nil)
        panel = nil
        visible = false
    }

    private func ensurePanel() -> QuickTerminalPanel {
        if let panel { return panel }
        let p = QuickTerminalPanel(
            contentRect: NSRect(x: 0, y: 0, width: 900, height: 380),
            styleMask: [.nonactivatingPanel, .borderless, .resizable],
            backing: .buffered,
            defer: false)
        p.delegate = self
        p.isFloatingPanel = true
        p.hidesOnDeactivate = false
        p.level = .floating
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
        p.isMovable = false
        p.hasShadow = true
        p.isReleasedWhenClosed = false
        p.minSize = NSSize(width: 400, height: 180)

        let root = AppearanceObservingView(frame: p.contentLayoutRect)
        root.autoresizingMask = [.width, .height]
        root.wantsLayer = true
        root.layer?.cornerRadius = 10
        root.layer?.maskedCorners = [.layerMinXMinYCorner, .layerMaxXMinYCorner]
        root.layer?.masksToBounds = true
        root.onAppearanceChange = { [weak self] in self?.applyAppearance() }

        let vfx = NSVisualEffectView(frame: root.bounds)
        vfx.autoresizingMask = [.width, .height]
        vfx.blendingMode = .behindWindow
        vfx.material = .underWindowBackground
        vfx.state = .active
        root.addSubview(vfx)
        blur = vfx

        let newPane = Pane(profile: nil, directory: nil, frame: root.bounds)
        newPane.autoresizingMask = [.width, .height]
        root.addSubview(newPane)
        pane = newPane
        p.quickPane = newPane

        p.contentView = root
        panel = p
        applyAppearance()

        settingsObserver = NotificationCenter.default.addObserver(
            forName: .xshSettingsChanged, object: nil, queue: .main
        ) { [weak self] _ in self?.applyAppearance() }
        return p
    }

    private func applyAppearance() {
        guard let panel else { return }
        let s = Store.shared
        let opacity = CGFloat(min(max(s.int("window.opacity"), 10), 100)) / 100
        let bg = Palette.current(profile: nil).background
        let useBlur = s.bool("window.blur") && opacity < 1
        blur?.isHidden = !useBlur
        panel.isOpaque = opacity >= 1
        panel.backgroundColor = opacity < 1 ? .clear : bg
        pane?.apply()
    }

    private func targetScreen() -> NSScreen {
        let mouse = NSEvent.mouseLocation
        return NSScreen.screens.first { NSMouseInRect(mouse, $0.frame, false) }
            ?? NSScreen.main
            ?? NSScreen.screens[0]
    }

    private func show() {
        let panel = ensurePanel()
        if pane?.exited == true {
            pane?.restart()
        }
        let screen = targetScreen()
        let savedH = UserDefaults.standard.double(forKey: Self.heightKey)
        let height = CGFloat(savedH >= 180 ? min(savedH, Double(screen.visibleFrame.height * 0.85)) : Double(screen.visibleFrame.height * 0.45))
        let topY = screen.visibleFrame.maxY
        let targetFrame = NSRect(x: screen.frame.minX, y: topY - height, width: screen.frame.width, height: height)
        let startFrame = NSRect(x: screen.frame.minX, y: topY - 24, width: screen.frame.width, height: height)

        panel.alphaValue = 0
        panel.setFrame(startFrame, display: false)
        panel.orderFrontRegardless()
        panel.makeKeyAndOrderFront(nil)
        if let pane { panel.makeFirstResponder(pane.surface) }
        visible = true

        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = 0.16
            ctx.timingFunction = CAMediaTimingFunction(name: .easeOut)
            panel.animator().setFrame(targetFrame, display: true)
            panel.animator().alphaValue = 1
        }
    }

    func hide() {
        guard visible, let panel else { return }
        visible = false
        let endFrame = NSRect(x: panel.frame.minX, y: panel.frame.maxY - 24, width: panel.frame.width, height: panel.frame.height)
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = 0.12
            ctx.timingFunction = CAMediaTimingFunction(name: .easeIn)
            panel.animator().setFrame(endFrame, display: true)
            panel.animator().alphaValue = 0
        }, completionHandler: { [weak self] in
            guard let self, !self.visible else { return }
            panel.orderOut(nil)
        })
    }

    func windowDidResignKey(_ notification: Notification) {
        if visible { hide() }
    }

    func windowDidResize(_ notification: Notification) {
        guard visible, let panel else { return }
        UserDefaults.standard.set(Double(panel.frame.height), forKey: Self.heightKey)
    }
}

// MARK: - Window & Session Manager

/// Opens, tracks, and restores windows and tabs.
enum Terminals {
    struct ClosedTab {
        let layout: Layout
        let customTitle: String?
    }

    private static let sessionKey = "xsh.session"
    private static var closedTabs: [ClosedTab] = []
    private static var saveDebounce: DispatchWorkItem?
    static var isTerminating = false

    static var hasClosedTabs: Bool { !closedTabs.isEmpty }

    static var key: TerminalWindow? {
        NSApp.keyWindow?.windowController as? TerminalWindow
            ?? NSApp.mainWindow?.windowController as? TerminalWindow
    }

    static func recordClosedTab(layout: Layout, customTitle: String?) {
        closedTabs.append(ClosedTab(layout: layout, customTitle: customTitle))
        if closedTabs.count > 20 {
            closedTabs.removeFirst(closedTabs.count - 20)
        }
    }

    @discardableResult
    static func reopenClosedTab() -> TerminalWindow? {
        guard let closed = closedTabs.popLast() else { return nil }
        if let cur = key {
            let w = TerminalWindow(layout: closed.layout, sizedFrom: cur.window, customTitle: closed.customTitle)
            w.adoptScreenFill(from: cur)
            cur.addTab(w)
            return w
        } else {
            let w = TerminalWindow(layout: closed.layout, customTitle: closed.customTitle)
            w.window?.center()
            w.showWindow(nil)
            w.syncTabBar()
            return w
        }
    }

    static func focusPane(id: UUID) {
        for tw in TerminalWindow.all {
            if let pane = tw.panes.first(where: { $0.id == id }) {
                if let win = tw.window {
                    win.tabGroup?.selectedWindow = win
                    if win.isMiniaturized { win.deminiaturize(nil) }
                    win.makeKeyAndOrderFront(nil)
                }
                tw.focus(pane)
                return
            }
        }
    }

    /// The folder of a new tab or window.
    private static func directory() -> String? {
        let s = Store.shared
        switch s.string("window.new_tab_directory") {
        case "home": return nil
        case "custom":
            let d = s.string("window.custom_directory")
            return d.isEmpty ? nil : (d as NSString).expandingTildeInPath
        default: return key?.active?.cwd
        }
    }

    @discardableResult
    static func newWindow(profile: Profile?, directory dir: String? = nil) -> TerminalWindow {
        let w = TerminalWindow(layout: .pane(cwd: dir ?? directory(), profile: profile?.name))
        w.window?.center()
        if let k = key?.window, let o = w.window {
            o.setFrameOrigin(NSPoint(x: k.frame.minX + 24, y: k.frame.minY - 24))
        }
        w.showWindow(nil)
        w.syncTabBar()
        scheduleSave()
        return w
    }

    @discardableResult
    static func newTab(profile: Profile?, directory dir: String? = nil) -> TerminalWindow {
        guard let cur = key else { return newWindow(profile: profile, directory: dir) }
        let w = TerminalWindow(
            layout: .pane(cwd: dir ?? directory(), profile: profile?.name),
            sizedFrom: cur.window)
        w.adoptScreenFill(from: cur)
        cur.addTab(w)
        return w
    }

    static func changeFont(by n: Int?) {
        Fonts.delta = n.map { Fonts.delta + $0 } ?? 0
        NotificationCenter.default.post(name: .xshSettingsChanged, object: nil)
    }

    // MARK: Session

    static func scheduleSave() {
        guard !isTerminating else { return }
        saveDebounce?.cancel()
        let work = DispatchWorkItem { save() }
        saveDebounce = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.0, execute: work)
    }

    static func save() {
        saveDebounce?.cancel()
        saveDebounce = nil
        var seen = Set<ObjectIdentifier>()
        var groups: [[[String: Any]]] = []
        var frames: [String] = []
        var activeTabs: [Int] = []
        var tabMeta: [[[String: Any]]] = []
        for w in NSApp.orderedWindows {
            guard let tw = w.windowController as? TerminalWindow else { continue }
            let list = w.tabbedWindows ?? [w]
            guard let head = list.first, seen.insert(ObjectIdentifier(head)).inserted else { continue }
            let controllers = list.compactMap { $0.windowController as? TerminalWindow }
            groups.append(controllers.map { $0.layoutSnapshot().plist })
            // Never persist a full-screen frame: save the normal restore frame instead.
            let frameToSave = tw.screenFillRestore ?? controllers.first?.screenFillRestore ?? w.frame
            frames.append(NSStringFromRect(frameToSave))
            let selected = w.tabGroup?.selectedWindow ?? w
            activeTabs.append(list.firstIndex(of: selected) ?? 0)
            tabMeta.append(controllers.map { ctrl in
                var meta: [String: Any] = ["activePane": ctrl.activePaneIndex]
                if let title = ctrl.customTitle, !title.isEmpty { meta["title"] = title }
                return meta
            })
        }
        let d = UserDefaults.standard
        d.set(groups, forKey: sessionKey)
        d.set(frames, forKey: sessionKey + ".frames")
        d.set(activeTabs, forKey: sessionKey + ".activeTabs")
        d.set(tabMeta, forKey: sessionKey + ".tabMeta")
    }

    /// Opens the saved tabs. Returns false when nothing was saved.
    static func restore() -> Bool {
        let d = UserDefaults.standard
        guard Store.shared.bool("window.restore_session"),
              let groups = d.array(forKey: sessionKey) as? [[[String: Any]]],
              !groups.isEmpty
        else { return false }
        let frames = d.stringArray(forKey: sessionKey + ".frames") ?? []
        let activeTabs = d.array(forKey: sessionKey + ".activeTabs") as? [Int] ?? []
        let tabMeta = d.array(forKey: sessionKey + ".tabMeta") as? [[[String: Any]]] ?? []
        var opened = false
        for (idx, tabs) in groups.enumerated().reversed() {
            var created: [TerminalWindow] = []
            let savedFrame: NSRect? = idx < frames.count ? {
                let r = NSRectFromString(frames[idx])
                return r.width >= 200 && r.height >= 120 ? r : nil
            }() : nil
            let metas = idx < tabMeta.count ? tabMeta[idx] : []
            let layouts = tabs.compactMap(Layout.init(plist:))
            for (tIdx, layout) in layouts.enumerated() {
                let meta = tIdx < metas.count ? metas[tIdx] : [:]
                let activePane = meta["activePane"] as? Int
                let title = meta["title"] as? String
                if let first = created.first {
                    let w = TerminalWindow(
                        layout: layout,
                        sizedFrom: first.window,
                        savedFrame: savedFrame,
                        activePaneIndex: activePane,
                        customTitle: title)
                    first.addTab(w)
                    created.append(w)
                } else {
                    let w = TerminalWindow(
                        layout: layout,
                        savedFrame: savedFrame,
                        activePaneIndex: activePane,
                        customTitle: title)
                    if savedFrame == nil {
                        w.window?.center()
                    }
                    w.showWindow(nil)
                    created.append(w)
                    opened = true
                }
            }
            created.first?.syncTabBar()
            let wantedTab = idx < activeTabs.count ? activeTabs[idx] : 0
            if created.indices.contains(wantedTab), let win = created[wantedTab].window {
                win.tabGroup?.selectedWindow = win
                win.makeKeyAndOrderFront(nil)
            }
        }
        return opened
    }
}
