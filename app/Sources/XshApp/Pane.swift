import AppKit
import Darwin
import SwiftTerm

/// Stands between the terminal and the surface, because the surface answers
/// OSC 52 clipboard reads with no check and SwiftTerm has no switch for that.
final class TerminalGuard: TerminalViewDelegate {
    private weak var surface: Surface?

    init(_ surface: Surface) { self.surface = surface }

    func clipboardRead(source: TerminalView) -> Data? {
        Store.shared.bool("terminal.clipboard_read") ? surface?.clipboardRead(source: source) : nil
    }

    func clipboardCopy(source: TerminalView, content: Data) {
        surface?.clipboardCopy(source: source, content: content)
    }

    func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
        surface?.sizeChanged(source: source, newCols: newCols, newRows: newRows)
    }

    func setTerminalTitle(source: TerminalView, title: String) {
        surface?.setTerminalTitle(source: source, title: title)
    }

    func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {
        surface?.hostCurrentDirectoryUpdate(source: source, directory: directory)
    }

    func send(source: TerminalView, data: ArraySlice<UInt8>) {
        surface?.send(source: source, data: data)
    }

    func scrolled(source: TerminalView, position: Double) {
        surface?.scrolled(source: source, position: position)
    }

    func rangeChanged(source: TerminalView, startY: Int, endY: Int) {
        surface?.rangeChanged(source: source, startY: startY, endY: endY)
    }

    func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {
        surface?.requestOpenLink(source: source, link: link, params: params)
    }

    func programStatusChanged(source: TerminalView, records: [TerminalProgramStatus]) {
        surface?.programStatusChanged(source: source, records: records)
    }

    func notify(source: TerminalView, title: String, body: String) {
        surface?.notify(source: source, title: title, body: body)
    }
}

/// The terminal itself, with paste checks, file drops, context menu, and link handling.
final class Surface: LocalProcessTerminalView {
    /// `terminalDelegate` is weak, so the surface keeps the guard alive.
    private var guardian: TerminalGuard?
    weak var pane: Pane?

    /// Prevents re-broadcasting bytes forwarded from another pane.
    var suppressBroadcast = false

    private var mouseDownInside = false
    private var mouseDidDragInside = false
    private var selectionBeforeMouseDown: String?

    func installGuard() {
        let g = TerminalGuard(self)
        guardian = g
        terminalDelegate = g
    }

    /// The GPU canvas view inside the terminal cannot take focus, so redirect
    /// hits on the Metal/canvas view back to `self`. Keep interactive subviews
    /// (find bar, controls, text views, scrollers) working normally.
    override func hitTest(_ point: NSPoint) -> NSView? {
        guard let hit = super.hitTest(point) else { return nil }
        if hit === self { return self }
        var cursor: NSView? = hit
        while let v = cursor, v !== self {
            if v is NSControl || v is NSTextView || v is NSVisualEffectView
                || String(describing: type(of: v)) == "TerminalFindBarView" {
                return hit
            }
            cursor = v.superview
        }
        return self
    }

    override func mouseDown(with event: NSEvent) {
        mouseDownInside = true
        mouseDidDragInside = false
        selectionBeforeMouseDown = selectionActive ? getSelection() : nil
        super.mouseDown(with: event)
    }

    override func mouseDragged(with event: NSEvent) {
        if mouseDownInside { mouseDidDragInside = true }
        super.mouseDragged(with: event)
    }

    override func mouseUp(with event: NSEvent) {
        let wasInside = mouseDownInside
        let didDrag = mouseDidDragInside
        let before = selectionBeforeMouseDown
        mouseDownInside = false
        mouseDidDragInside = false
        selectionBeforeMouseDown = nil
        super.mouseUp(with: event)

        guard Store.shared.bool("terminal.copy_on_select"),
              wasInside,
              didDrag || event.clickCount >= 2,
              selectionActive,
              let selected = getSelection(),
              !selected.isEmpty,
              selected != before
        else { return }
        copy(self)
    }

    nonisolated override func bell(source: Terminal) {
        super.bell(source: source)
        DispatchQueue.main.async { [weak self] in
            self?.pane?.handleBell()
        }
    }

    override func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {
        if let pane, pane.openFileLinkIfHandled(link, params: params) {
            return
        }
        super.requestOpenLink(source: source, link: link, params: params)
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        if allowMouseReporting && currentMouseMode != .off && !event.modifierFlags.contains(.shift) {
            return nil
        }
        if let pane { pane.owner?.focus(pane) }
        let m = NSMenu(title: "Terminal")
        let copyItem = NSMenuItem(title: "Copy", action: #selector(copy(_:)), keyEquivalent: "")
        copyItem.target = self
        copyItem.isEnabled = selectionActive
        m.addItem(copyItem)

        let pasteItem = NSMenuItem(title: "Paste", action: #selector(paste(_:)), keyEquivalent: "")
        pasteItem.target = self
        m.addItem(pasteItem)

        let copyLast = NSMenuItem(title: "Copy Last Command Output", action: #selector(ctxCopyLastOutput), keyEquivalent: "")
        copyLast.target = self
        m.addItem(copyLast)

        m.addItem(.separator())

        let splitR = NSMenuItem(title: "Split Right", action: #selector(ctxSplitRight), keyEquivalent: "")
        splitR.target = self
        m.addItem(splitR)

        let splitD = NSMenuItem(title: "Split Down", action: #selector(ctxSplitDown), keyEquivalent: "")
        splitD.target = self
        m.addItem(splitD)

        let canZoom = (pane?.owner?.paneCount ?? 0) > 1 || pane?.isZoomed == true
        let zoom = NSMenuItem(
            title: pane?.isZoomed == true ? "Unzoom Pane" : "Zoom Pane",
            action: #selector(ctxToggleZoom),
            keyEquivalent: "")
        zoom.target = self
        zoom.isEnabled = canZoom
        m.addItem(zoom)

        m.addItem(.separator())

        let clear = NSMenuItem(title: "Clear Scrollback", action: #selector(ctxClearScrollback), keyEquivalent: "")
        clear.target = self
        m.addItem(clear)

        let reveal = NSMenuItem(title: "Open Folder in Finder", action: #selector(ctxOpenInFinder), keyEquivalent: "")
        reveal.target = self
        reveal.isEnabled = pane?.cwd != nil
        m.addItem(reveal)

        return m
    }

    @objc private func ctxCopyLastOutput() { pane?.copyLastCommandOutput() }
    @objc private func ctxSplitRight() { pane?.owner?.splitRight(nil) }
    @objc private func ctxSplitDown() { pane?.owner?.splitDown(nil) }
    @objc private func ctxToggleZoom() { pane?.owner?.toggleZoomPane(nil) }
    @objc private func ctxClearScrollback() { clearScrollback() }
    @objc private func ctxOpenInFinder() {
        guard let dir = pane?.cwd else { return }
        NSWorkspace.shared.open(URL(fileURLWithPath: dir))
    }

    override func paste(_ sender: Any) {
        let text = NSPasteboard.general.string(forType: .string) ?? ""
        let multi = text.trimmingCharacters(in: .newlines).contains(where: \.isNewline)
        // With bracketed paste the program sees it as text and runs nothing.
        if multi, Store.shared.bool("terminal.paste_warning"), !terminalStateSnapshot().bracketedPasteMode {
            let a = NSAlert()
            a.messageText = "Paste more than one line?"
            a.informativeText = "The shell can run each line when it is pasted.\n\n" + String(text.prefix(400))
            a.addButton(withTitle: "Paste")
            a.addButton(withTitle: "Cancel")
            guard a.runModal() == .alertFirstButtonReturn else { return }
        }
        super.paste(sender)
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        sender.draggingPasteboard.canReadObject(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
            ? .copy : []
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        let opts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        guard let urls = sender.draggingPasteboard.readObjects(forClasses: [NSURL.self], options: opts) as? [URL],
              !urls.isEmpty
        else { return false }
        pasteText(urls.map { shellQuote($0.path) }.joined(separator: " ") + " ")
        return true
    }
}

/// Transparent overlay that never intercepts clicks (used for dimming and active border).
private final class PassThroughView: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

/// The bar above a pane when a tab has more than one pane (or when zoomed).
private final class PaneHeader: NSView {
    static let height: CGFloat = 22

    let badgeDot = NSView()
    let label = NSTextField(labelWithString: "")
    let zoomBadge = NSTextField(labelWithString: "Zoomed")
    let closeButton: NSButton
    var onClick: (() -> Void)?
    var onClose: (() -> Void)?

    var showsActivityDot = false {
        didSet {
            badgeDot.isHidden = !showsActivityDot
            needsLayout = true
        }
    }

    var showsZoomBadge = false {
        didSet {
            zoomBadge.isHidden = !showsZoomBadge
            needsLayout = true
        }
    }

    override init(frame: NSRect) {
        let image = NSImage(systemSymbolName: "xmark", accessibilityDescription: "Close Pane")
            ?? NSImage(named: NSImage.stopProgressTemplateName)
            ?? NSImage()
        closeButton = NSButton(image: image, target: nil, action: nil)
        super.init(frame: frame)

        badgeDot.wantsLayer = true
        badgeDot.layer?.cornerRadius = 3
        badgeDot.isHidden = true
        addSubview(badgeDot)

        label.lineBreakMode = .byTruncatingMiddle
        label.font = .systemFont(ofSize: 11)
        addSubview(label)

        zoomBadge.font = .systemFont(ofSize: 10, weight: .semibold)
        zoomBadge.wantsLayer = true
        zoomBadge.layer?.cornerRadius = 4
        zoomBadge.alignment = .center
        zoomBadge.isHidden = true
        addSubview(zoomBadge)

        closeButton.isBordered = false
        closeButton.imageScaling = .scaleProportionallyDown
        closeButton.toolTip = "Close Pane"
        closeButton.target = self
        closeButton.action = #selector(closeClicked)
        addSubview(closeButton)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var mouseDownCanMoveWindow: Bool { false }

    override func layout() {
        super.layout()
        let side = bounds.height
        closeButton.frame = NSRect(x: bounds.width - side - 2, y: 0, width: side, height: side).insetBy(dx: 5, dy: 5)
        var rightEdge = bounds.width - side - 6
        if !zoomBadge.isHidden {
            let sz = zoomBadge.intrinsicContentSize
            let w = sz.width + 10
            let h = min(sz.height + 2, bounds.height - 4)
            zoomBadge.frame = NSRect(x: rightEdge - w, y: (bounds.height - h) / 2, width: w, height: h)
            rightEdge -= w + 6
        }
        var leftEdge: CGFloat = 8
        if !badgeDot.isHidden {
            badgeDot.frame = NSRect(x: leftEdge, y: (bounds.height - 6) / 2, width: 6, height: 6)
            leftEdge += 11
        }
        let textHeight = label.intrinsicContentSize.height
        label.frame = NSRect(
            x: leftEdge,
            y: (bounds.height - textHeight) / 2,
            width: max(rightEdge - leftEdge, 0),
            height: textHeight)
    }

    override func mouseDown(with event: NSEvent) { onClick?() }

    @objc private func closeClicked() { onClose?() }
}

/// Exited-process banner with Restart and Close actions.
private final class ExitBannerView: NSVisualEffectView {
    static let height: CGFloat = 34

    private let message = NSTextField(labelWithString: "")
    private let restartButton = NSButton(title: "Restart", target: nil, action: nil)
    private let closeButton = NSButton(title: "Close", target: nil, action: nil)
    var onRestart: (() -> Void)?
    var onClose: (() -> Void)?

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        material = .hudWindow
        blendingMode = .withinWindow
        state = .active

        message.font = .systemFont(ofSize: 12)
        message.textColor = .labelColor
        message.lineBreakMode = .byTruncatingTail
        message.translatesAutoresizingMaskIntoConstraints = false

        restartButton.bezelStyle = .rounded
        restartButton.controlSize = .small
        restartButton.target = self
        restartButton.action = #selector(restartClicked)
        restartButton.translatesAutoresizingMaskIntoConstraints = false

        closeButton.bezelStyle = .rounded
        closeButton.controlSize = .small
        closeButton.target = self
        closeButton.action = #selector(closeClicked)
        closeButton.translatesAutoresizingMaskIntoConstraints = false

        addSubview(message)
        addSubview(restartButton)
        addSubview(closeButton)

        NSLayoutConstraint.activate([
            message.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
            message.centerYAnchor.constraint(equalTo: centerYAnchor),
            message.trailingAnchor.constraint(lessThanOrEqualTo: restartButton.leadingAnchor, constant: -10),
            restartButton.centerYAnchor.constraint(equalTo: centerYAnchor),
            restartButton.trailingAnchor.constraint(equalTo: closeButton.leadingAnchor, constant: -6),
            closeButton.centerYAnchor.constraint(equalTo: centerYAnchor),
            closeButton.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    func configure(statusText: String, closeKey: String) {
        message.stringValue = "Process exited (\(statusText)). Press ↩ to restart."
        closeButton.title = closeKey.isEmpty || closeKey == "None" ? "Close" : "Close (\(closeKey))"
    }

    @objc private func restartClicked() { onRestart?() }
    @objc private func closeClicked() { onClose?() }
}

/// One pane: a terminal with padding, a bar with a close button when the tab
/// has more panes, an optional dim layer when unfocused, and an active accent border.
final class Pane: NSView, LocalProcessTerminalViewDelegate {
    let id = UUID()
    let surface: Surface
    let profile: Profile?
    private let dim = PassThroughView()
    private let activeBorder = PassThroughView()
    private let header = PaneHeader()
    private let exitBanner = ExitBannerView()
    private let toast = HUDToastView()
    private var quickSelectOverlay: QuickSelectOverlay?

    private var appliedFontKey = ""
    private var pendingGPU: Bool?
    private var scrollback: Int?
    private var palette = Palette(
        background: .textBackgroundColor,
        foreground: .textColor,
        accent: .controlAccentColor,
        cursor: .textColor,
        selection: .selectedTextBackgroundColor,
        ansi: nil)
    private var opacity: CGFloat = 1
    private var padding: CGFloat = 0
    private var appliedAnsi: [String] = []
    private var appliedCursor = ""
    private var appliedColorScheme: TerminalColorScheme?
    private var appliedFg: NSColor?
    private var appliedBg: NSColor?
    private var appliedCursorColor: NSColor?
    private var appliedSelectionColor: NSColor?
    private var appliedAccentColor: NSColor?

    private var reportedCwd: String?
    private var lastDirectory: String?
    private var pendingReadyLines: [String] = []
    private var hasReceivedOutput = false
    private var readyFallbackWork: DispatchWorkItem?

    private(set) var title = ""
    private(set) var exited = false
    weak var owner: TerminalWindow?

    var focused = true {
        didSet {
            if focused && window?.isKeyWindow == true {
                hasActivityBadge = false
            }
            updateDim()
            updateActiveBorder()
            updateHeader()
        }
    }

    var showsHeader = false {
        didSet {
            let visible = showsHeader || isZoomed
            header.isHidden = !visible
            updateHeader()
            updateActiveBorder()
            needsLayout = true
            needsDisplay = true
        }
    }

    var isZoomed = false {
        didSet {
            header.showsZoomBadge = isZoomed
            header.isHidden = !(showsHeader || isZoomed)
            updateHeader()
            updateActiveBorder()
            needsLayout = true
            needsDisplay = true
        }
    }

    var hasActivityBadge = false {
        didSet {
            guard hasActivityBadge != oldValue else { return }
            header.showsActivityDot = hasActivityBadge
            owner?.updateTitle()
        }
    }

    init(profile: Profile?, directory: String?, frame: NSRect) {
        self.profile = profile
        self.lastDirectory = directory
        let s = Store.shared
        let rawTerm = s.string("terminal.term")
        let termName = rawTerm.isEmpty ? "xterm-256color" : rawTerm
        let options = TerminalOptions(
            termName: termName,
            screenReaderMode: s.bool("ui.screen_reader"),
            scrollback: max(s.int("terminal.scrollback"), 0),
            kittyGraphics: KittyGraphicsConfiguration(storageLimitBytesPerScreen: 64 * 1024 * 1024))
        let initialFont = Fonts.make(profile: profile)
        appliedFontKey = Fonts.fontCacheKey(profile: profile)
        surface = Surface(frame: frame, font: initialFont, options: options)
        super.init(frame: frame)
        wantsLayer = true
        autoresizingMask = [.width, .height]

        surface.pane = self
        surface.installGuard()
        surface.processDelegate = self
        surface.registerForDraggedTypes([.fileURL])
        if NerdFontFallbackProvider.shared.isAvailable {
            surface.glyphFallbackProvider = NerdFontFallbackProvider.shared
        }
        surface.linkBaseDirectoryProvider = { [weak self] in self?.cwd }
        surface.onUserInputBytes = { [weak self] bytes in
            guard let self, !self.surface.suppressBroadcast else { return }
            self.owner?.broadcast(bytes, from: self)
        }
        surface.setProcessOutputHandler { [weak self] in
            DispatchQueue.main.async { self?.markOutputReceived() }
        }
        addSubview(surface)

        header.isHidden = true
        header.onClick = { [weak self] in
            guard let self else { return }
            owner?.focus(self)
        }
        header.onClose = { [weak self] in
            guard let self else { return }
            owner?.requestClose(self)
        }
        addSubview(header)

        exitBanner.isHidden = true
        exitBanner.onRestart = { [weak self] in self?.restart() }
        exitBanner.onClose = { [weak self] in
            guard let self else { return }
            owner?.requestClose(self)
        }
        addSubview(exitBanner)

        dim.wantsLayer = true
        dim.isHidden = true
        addSubview(dim)

        activeBorder.wantsLayer = true
        activeBorder.isHidden = true
        addSubview(activeBorder)

        apply()
        start(directory: directory)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    var isBusy: Bool {
        !exited && Session.hasForegroundProcess(masterFd: surface.process.childfd, shellPid: surface.process.shellPid)
    }

    var cwd: String? {
        reportedCwd ?? Session.cwd(surface.process.shellPid) ?? lastDirectory
    }

    private func start(directory: String?) {
        let s = Store.shared
        let custom = [profile?.shell ?? "", s.string("terminal.shell")].first { !$0.isEmpty }
        let program = custom ?? XshCLI.binary.path
        let args = (profile?.shell.isEmpty ?? true) ? s.strings("terminal.args") + (profile?.args ?? []) : profile?.args ?? []
        let base = URL(fileURLWithPath: program).lastPathComponent
        let login = custom != nil && s.bool("terminal.login_shell")
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let dir = [directory ?? "", profile?.directory ?? ""].first { !$0.isEmpty } ?? home
        let expanded = (dir as NSString).expandingTildeInPath
        lastDirectory = expanded
        exited = false
        hasReceivedOutput = false
        exitBanner.isHidden = true
        needsLayout = true
        surface.setProcessOutputHandler { [weak self] in
            DispatchQueue.main.async { self?.markOutputReceived() }
        }
        surface.startProcess(
            executable: program,
            args: args,
            environment: Session.environment(extra: profile?.env ?? []),
            execName: login ? "-" + base : nil,
            currentDirectory: expanded)
    }

    /// Restarts the shell process after it has exited.
    func restart() {
        guard exited, !surface.process.running, !surface.process.windingDown else { return }
        surface.feed(text: "\r\n")
        start(directory: cwd)
        owner?.focus(self)
    }

    /// Sends a command line once the shell starts emitting output (or after a short fallback timeout).
    func enqueueWhenReady(_ line: String) {
        if hasReceivedOutput {
            surface.send(txt: line + "\n")
            return
        }
        pendingReadyLines.append(line)
        readyFallbackWork?.cancel()
        let fallback = DispatchWorkItem { [weak self] in
            self?.flushPendingReadyLines()
        }
        readyFallbackWork = fallback
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.2, execute: fallback)
    }

    private func markOutputReceived() {
        guard !hasReceivedOutput else { return }
        hasReceivedOutput = true
        surface.setProcessOutputHandler(nil)
        guard !pendingReadyLines.isEmpty else { return }
        readyFallbackWork?.cancel()
        readyFallbackWork = nil
        // Short settle so the shell's initial prompt/line editor finishes arming.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { [weak self] in
            self?.flushPendingReadyLines()
        }
    }

    private func flushPendingReadyLines() {
        readyFallbackWork?.cancel()
        readyFallbackWork = nil
        guard !pendingReadyLines.isEmpty else { return }
        let lines = pendingReadyLines
        pendingReadyLines.removeAll()
        for line in lines {
            surface.send(txt: line + "\n")
        }
    }

    /// Applies the current settings without triggering redundant font resets or redraws.
    func apply() {
        let s = Store.shared
        let p = Palette.current(profile: profile)
        let newOpacity = CGFloat(min(max(s.int("window.opacity"), 10), 100)) / 100
        let newPadding = CGFloat(max(s.int("window.padding"), 0))
        let t = surface

        let fontKey = Fonts.fontCacheKey(profile: profile)
        if fontKey != appliedFontKey {
            appliedFontKey = fontKey
            t.font = Fonts.make(profile: profile)
        }
        let lineSpacing = CGFloat(max(s.int("font.line_spacing"), 50)) / 100
        if abs(t.lineSpacing - lineSpacing) > 0.0001 {
            t.lineSpacing = lineSpacing
        }
        let smoothing = s.bool("font.smoothing")
        if t.fontSmoothing != smoothing { t.fontSmoothing = smoothing }
        let brightBold = s.bool("font.bright_bold")
        if t.useBrightColors != brightBold { t.useBrightColors = brightBold }
        let customBlocks = s.bool("font.custom_block_glyphs")
        if t.customBlockGlyphs != customBlocks { t.customBlockGlyphs = customBlocks }
        let minContrast = CGFloat(max(s.int("font.min_contrast"), 1))
        if abs(t.minimumContrastRatio - minContrast) > 0.0001 {
            t.minimumContrastRatio = minContrast
        }

        palette = p
        opacity = newOpacity
        let padChanged = newPadding != padding
        padding = newPadding

        if appliedFg?.isEquivalentColor(to: p.foreground) != true {
            t.nativeForegroundColor = p.foreground
            appliedFg = p.foreground
        }
        let newBg = p.background.withAlphaComponent(newOpacity)
        if appliedBg?.isEquivalentColor(to: newBg) != true {
            t.nativeBackgroundColor = newBg
            appliedBg = newBg
        }
        let translucentCells = s.bool("window.translucent_cells")
        if t.translucentCellBackgrounds != translucentCells {
            t.translucentCellBackgrounds = translucentCells
        }
        if appliedCursorColor?.isEquivalentColor(to: p.cursor) != true {
            t.caretColor = p.cursor
            appliedCursorColor = p.cursor
        }
        if appliedSelectionColor?.isEquivalentColor(to: p.selection) != true {
            t.selectedTextBackgroundColor = p.selection
            appliedSelectionColor = p.selection
        }
        if appliedAccentColor?.isEquivalentColor(to: p.accent) != true {
            t.progressBarColor = p.accent
            appliedAccentColor = p.accent
        }
        if let a = p.ansi, p.ansiHex != appliedAnsi {
            t.installColors(a)
            appliedAnsi = p.ansiHex
        }

        let scheme: TerminalColorScheme = p.isLight ? .light : .dark
        if scheme != appliedColorScheme {
            appliedColorScheme = scheme
            t.updateColorScheme(scheme, notify: true)
        }

        let blink = s.bool("terminal.cursor_blink")
        let style = s.string("terminal.cursor_style")
        let cursorKey = "\(style):\(blink)"
        if cursorKey != appliedCursor {
            switch style {
            case "underline": t.setCursorStyle(blink ? .blinkUnderline : .steadyUnderline)
            case "bar": t.setCursorStyle(blink ? .blinkBar : .steadyBar)
            default: t.setCursorStyle(blink ? .blinkBlock : .steadyBlock)
            }
            appliedCursor = cursorKey
        }
        let optMeta = s.bool("terminal.option_as_meta")
        if t.optionAsMetaKey != optMeta { t.optionAsMetaKey = optMeta }
        let mouseRep = s.bool("terminal.mouse_reporting")
        if t.allowMouseReporting != mouseRep { t.allowMouseReporting = mouseRep }
        let bsCtrlH = s.bool("terminal.backspace_ctrl_h")
        if t.backspaceSendsControlH != bsCtrlH { t.backspaceSendsControlH = bsCtrlH }
        let scrollSpeed = CGFloat(max(s.int("terminal.scroll_speed"), 10)) / 100
        if abs(t.scrollSensitivity - scrollSpeed) > 0.0001 { t.scrollSensitivity = scrollSpeed }
        let scroller: NSScroller.Style = s.string("terminal.scroller") == "legacy" ? .legacy : .overlay
        if t.scrollerStyle != scroller { t.scrollerStyle = scroller }
        let linkMode: LinkHighlightMode = s.string("terminal.links") == "click" ? .hover : .hoverWithModifier
        if t.linkHighlightMode != linkMode { t.linkHighlightMode = linkMode }
        let bell: BellStyle
        switch s.string("terminal.bell") {
        case "none": bell = .none
        case "sound": bell = .sound
        case "both": bell = .soundAndVisual
        default: bell = .visual
        }
        if t.bellStyle != bell { t.bellStyle = bell }

        let lines = max(s.int("terminal.scrollback"), 0)
        if lines != scrollback {
            if scrollback != nil { t.changeScrollback(lines) }
            scrollback = lines
        }
        let gpu = s.bool("terminal.gpu")
        if window == nil || gpu != surface.isUsingMetalRenderer || pendingGPU != nil {
            pendingGPU = gpu
            applyGPU()
        }
        layer?.backgroundColor = NSColor.clear.cgColor
        updateDim()
        updateActiveBorder()
        updateHeader()
        if padChanged { needsLayout = true }
        needsDisplay = true
    }

    private func applyGPU() {
        guard window != nil, let gpu = pendingGPU else { return }
        do {
            try surface.setUseMetal(gpu)
            pendingGPU = nil
        } catch let error {
            let detail = (error as? LocalizedError)?.errorDescription ?? String(describing: error)
            NSLog("%@", "xsh: GPU rendering unavailable: \(detail)")
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        applyGPU()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        apply()
    }

    private func updateDim() {
        let on = !focused && Store.shared.bool("window.dim_inactive_panes")
        dim.isHidden = !on
        let alpha: CGFloat = palette.isLight ? 0.08 : 0.25
        dim.layer?.backgroundColor = NSColor.black.withAlphaComponent(alpha).cgColor
    }

    private func updateActiveBorder() {
        let show = (showsHeader && focused) && !isZoomed
        activeBorder.isHidden = !show
        activeBorder.layer?.borderWidth = show ? 1.5 : 0
        activeBorder.layer?.borderColor = palette.accent.withAlphaComponent(0.85).cgColor
    }

    private func updateHeader() {
        guard showsHeader || isZoomed else { return }
        header.label.stringValue = title.isEmpty
            ? (cwd.map { ($0 as NSString).abbreviatingWithTildeInPath } ?? "xsh")
            : title
        let color = palette.foreground.withAlphaComponent(focused ? 1 : 0.55)
        header.label.textColor = color
        header.closeButton.contentTintColor = color
        header.badgeDot.layer?.backgroundColor = palette.accent.cgColor
        header.zoomBadge.textColor = palette.background
        header.zoomBadge.layer?.backgroundColor = palette.accent.withAlphaComponent(0.9).cgColor
        header.showsActivityDot = hasActivityBadge
        header.showsZoomBadge = isZoomed
    }

    override func layout() {
        super.layout()
        let pad = padding
        let showBar = showsHeader || isZoomed
        let top = showBar ? max(PaneHeader.height, pad) : pad
        let bottom = exitBanner.isHidden ? pad : max(ExitBannerView.height, pad)
        surface.frame = NSRect(
            x: pad,
            y: bottom,
            width: max(bounds.width - pad * 2, 0),
            height: max(bounds.height - bottom - top, 0))
        header.frame = NSRect(x: 0, y: bounds.height - PaneHeader.height, width: bounds.width, height: PaneHeader.height)
        exitBanner.frame = NSRect(x: 0, y: 0, width: bounds.width, height: ExitBannerView.height)
        // Dim only the terminal surface so PaneHeader is never double-dimmed.
        dim.frame = surface.frame
        activeBorder.frame = bounds
        quickSelectOverlay?.frame = surface.frame
    }

    /// Paints only the padding: the terminal paints its own background, and
    /// two layers of a translucent color would look darker.
    override func draw(_ dirtyRect: NSRect) {
        palette.background.withAlphaComponent(opacity).setFill()
        let ring = NSBezierPath(rect: bounds)
        ring.append(NSBezierPath(rect: surface.frame))
        ring.windingRule = .evenOdd
        ring.fill()
    }

    func showToast(_ message: String) {
        toast.show(message, in: self)
    }

    // MARK: Semantic prompts & Quick Select

    func jumpToPreviousPrompt() {
        guard let row = surface.previousSemanticPromptRow() else { return }
        surface.scrollTo(row: row)
    }

    func jumpToNextPrompt() {
        if let row = surface.nextSemanticPromptRow() {
            surface.scrollTo(row: row)
        } else {
            surface.scroll(toPosition: 1.0)
        }
    }

    func copyLastCommandOutput() {
        guard let output = surface.lastCommandOutput(), !output.isEmpty else {
            showToast("No command output found")
            return
        }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(output, forType: .string)
        let lines = output.split(separator: "\n", omittingEmptySubsequences: false).count
        showToast("Copied last output (\(lines) \(lines == 1 ? "line" : "lines"))")
    }

    func startQuickSelect() {
        if quickSelectOverlay != nil {
            dismissQuickSelect()
            return
        }
        let result = QuickSelectOverlay.scan(surface: surface)
        guard !result.matches.isEmpty else {
            showToast("No links, paths, SHAs, or IPs on screen")
            return
        }
        let overlay = QuickSelectOverlay(
            frame: surface.frame,
            matches: result.matches,
            cellSize: result.cellSize,
            accent: palette.accent,
            onComplete: { [weak self] text, insert in
                guard let self else { return }
                self.dismissQuickSelect()
                if insert {
                    self.surface.pasteText(text)
                } else {
                    let pb = NSPasteboard.general
                    pb.clearContents()
                    pb.setString(text, forType: .string)
                    self.showToast("Copied: \(String(text.prefix(48)))")
                }
            },
            onCancel: { [weak self] in
                self?.dismissQuickSelect()
            })
        addSubview(overlay, positioned: .above, relativeTo: nil)
        quickSelectOverlay = overlay
        window?.makeFirstResponder(overlay)
    }

    func dismissQuickSelect() {
        guard let overlay = quickSelectOverlay else { return }
        overlay.removeFromSuperview()
        quickSelectOverlay = nil
        window?.makeFirstResponder(surface)
    }

    // MARK: Clickable file:line:col links

    func openFileLinkIfHandled(_ link: String, params: [String: String]) -> Bool {
        guard let url = URL(string: link), url.isFileURL else {
            return false
        }
        var isDir: ObjCBool = false
        if FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir), isDir.boolValue {
            NSWorkspace.shared.open(url)
            return true
        }
        var line = params["line"].flatMap(Int.init)
        let col = params["col"].flatMap(Int.init)
        if line == nil, let frag = url.fragment, frag.hasPrefix("L"), let n = Int(frag.dropFirst()) {
            line = n
        }
        if openInConfiguredEditor(path: url.path, line: line, col: col) {
            return true
        }
        NSWorkspace.shared.open(url)
        return true
    }

    private func configuredEditorCommand() -> String? {
        var envMap = ProcessInfo.processInfo.environment
        for pair in Store.shared.strings("terminal.env") + (profile?.env ?? []) {
            guard let eq = pair.firstIndex(of: "="), eq != pair.startIndex else { continue }
            envMap[String(pair[..<eq])] = String(pair[pair.index(after: eq)...])
        }
        for key in ["VISUAL", "EDITOR"] {
            if let v = envMap[key]?.trimmingCharacters(in: .whitespacesAndNewlines), !v.isEmpty {
                return v
            }
        }
        return nil
    }

    private func openInConfiguredEditor(path: String, line: Int?, col: Int?) -> Bool {
        guard let cmd = configuredEditorCommand() else { return false }
        let parts = cmd.split(whereSeparator: \.isWhitespace).map(String.init)
        guard let rawBin = parts.first, let exe = Session.findExecutable(rawBin) else { return false }
        let name = URL(fileURLWithPath: exe).lastPathComponent.lowercased()
        let extra = Array(parts.dropFirst())
        let locTarget: String = {
            guard let line else { return path }
            if let col { return "\(path):\(line):\(col)" }
            return "\(path):\(line)"
        }()
        let args: [String]
        switch name {
        case "code", "code-insiders", "cursor", "windsurf", "codium":
            args = extra + (line != nil ? ["-g", locTarget] : [path])
        case "zed", "subl", "sublime":
            args = extra + [locTarget]
        case "mate", "xed":
            args = extra + (line.map { ["-l", "\($0)", path] } ?? [path])
        case "bbedit":
            args = extra + (line.map { ["+\($0)", path] } ?? [path])
        case "nova":
            args = extra + ["open"] + (line.map { ["-l", "\($0)", path] } ?? [path])
        default:
            // Non-GUI terminal editors (vim/nvim/nano/hx) shouldn't launch headless.
            return false
        }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: exe)
        p.arguments = args
        p.standardInput = FileHandle.nullDevice
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        return (try? p.run()) != nil
    }

    // MARK: Bell & Notifications

    func handleBell() {
        let isFrontActive = NSApp.isActive && window?.isKeyWindow == true && focused
        guard !isFrontActive else { return }
        hasActivityBadge = true
        if !NSApp.isActive {
            NSApp.requestUserAttention(.informationalRequest)
        }
    }

    // MARK: Shutdown

    func shutdown() {
        dismissQuickSelect()
        readyFallbackWork?.cancel()
        readyFallbackWork = nil
        pendingReadyLines.removeAll()
        surface.setProcessOutputHandler(nil)
        surface.onUserInputBytes = nil
        surface.linkBaseDirectoryProvider = nil
        if !exited {
            let pid = surface.process.shellPid
            if pid > 0 {
                // Send SIGHUP to the process group first so shells exit immediately.
                kill(-pid, SIGHUP)
                kill(pid, SIGHUP)
            }
            surface.terminate()
        }
        surface.processDelegate = nil
        Self.closeUi(surface, tries: 40)
        removeFromSuperview()
    }

    /// `updateUiClosed()` fails while GPU work is in flight and must then be
    /// retried, or the Metal renderer and its render loop stay alive.
    private static func closeUi(_ surface: Surface?, tries: Int) {
        guard let surface, !surface.updateUiClosed(), tries > 0 else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) { [weak surface] in
            closeUi(surface, tries: tries - 1)
        }
    }

    // MARK: OSC 7 parsing

    private static func parseOsc7Directory(_ raw: String?) -> String? {
        guard let raw = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else { return nil }
        if raw.hasPrefix("/") { return raw }
        guard let url = URL(string: raw), url.scheme?.lowercased() == "file" else { return nil }
        if let host = url.host, !host.isEmpty {
            let lower = host.lowercased()
            let localFull = ProcessInfo.processInfo.hostName.lowercased()
            let localShort = localFull.split(separator: ".").first.map(String.init) ?? localFull
            let hostShort = lower.split(separator: ".").first.map(String.init) ?? lower
            guard lower == "localhost" || lower == localFull || hostShort == localShort else {
                return nil
            }
        }
        let path = url.path
        return path.isEmpty ? nil : path
    }

    // MARK: LocalProcessTerminalViewDelegate

    func sizeChanged(source: LocalProcessTerminalView, newCols: Int, newRows: Int) {}

    func setTerminalTitle(source: LocalProcessTerminalView, title: String) {
        self.title = title
        updateHeader()
        owner?.updateTitle()
    }

    func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {
        if let parsed = Self.parseOsc7Directory(directory) {
            reportedCwd = parsed
            lastDirectory = parsed
        }
        updateHeader()
        owner?.updateTitle()
        Terminals.scheduleSave()
    }

    func notify(source: TerminalView, title: String, body: String) {
        let isFrontActive = NSApp.isActive && window?.isKeyWindow == true && focused
        if !isFrontActive {
            hasActivityBadge = true
            let displayTitle = title.isEmpty ? (self.title.isEmpty ? "xsh" : self.title) : title
            DesktopNotifications.shared.post(title: displayTitle, body: body, paneID: id)
        }
    }

    func processTerminated(source: TerminalView, exitCode: Int32?) {
        exited = true
        let mode = Store.shared.string("window.on_exit")
        let close = mode == "close" || (mode == "close_clean" && exitCode == 0)
        if close {
            owner?.remove(self)
        } else {
            let text = exitCode.map { "status \($0)" } ?? "signal"
            let closeKey = Shortcut.display(Store.shared.string("keys.close"))
            let closeHint = closeKey == "None" ? "Close" : "press \(closeKey) to close"
            surface.feed(text: "\r\n[Process stopped with \(text). Press Return to restart or \(closeHint).]\r\n")
            exitBanner.configure(statusText: text, closeKey: closeKey)
            exitBanner.isHidden = false
            needsLayout = true
        }
    }

    func processFailedToStart(source: TerminalView, error: LocalProcessError) {
        exited = true
        let closeKey = Shortcut.display(Store.shared.string("keys.close"))
        exitBanner.configure(statusText: "launch failed", closeKey: closeKey)
        exitBanner.isHidden = false
        needsLayout = true
    }
}
