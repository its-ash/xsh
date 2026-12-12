import AppKit
import SwiftTerm

/// Scans visible terminal rows for URLs, file paths, git SHAs, and IPs,
/// overlays keyboard hint badges, and copies or inserts the chosen match.
final class QuickSelectOverlay: NSView {
    struct Match {
        let row: Int
        let startCol: Int
        let endCol: Int
        let text: String
        var label: String = ""
    }

    private static let hintAlphabet: [Character] = Array("asdfghjklqwertyuiopzxcvbnm")

    private static let patterns: [(regex: NSRegularExpression, requiresHexMix: Bool)] = {
        let raw: [(String, Bool)] = [
            // URLs
            (#"https?://[^\s<>'"`()\[\]{}]+"#, false),
            // File paths (with optional :line[:col])
            (#"(?:~|\.{1,2}|/)?(?:[A-Za-z0-9_.\-]+/)+[A-Za-z0-9_.\-]+(?::\d+(?::\d+)?)?"#, false),
            // IPv4 (with optional :port)
            (#"\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)(?::\d{1,5})?\b"#, false),
            // IPv6 bracketed or multi-colon
            (#"(?:\[[0-9a-fA-F:]{2,39}\](?::\d{1,5})?|\b(?:[0-9a-fA-F]{1,4}:){2,7}[0-9a-fA-F]{1,4}\b)"#, false),
            // Git commit SHAs (7-40 hex chars)
            (#"\b[0-9a-f]{7,40}\b"#, true),
        ]
        return raw.compactMap { pat, hexMix in
            (try? NSRegularExpression(pattern: pat, options: [])).map { ($0, hexMix) }
        }
    }()

    private let matches: [Match]
    private let cellSize: NSSize
    private let accent: NSColor
    private var typedPrefix = ""
    private var insertMode = false
    private let onComplete: ((String, Bool) -> Void)
    private let onCancel: (() -> Void)

    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { true }

    init(
        frame: NSRect,
        matches: [Match],
        cellSize: NSSize,
        accent: NSColor,
        onComplete: @escaping (String, Bool) -> Void,
        onCancel: @escaping () -> Void
    ) {
        self.matches = matches
        self.cellSize = cellSize
        self.accent = accent
        self.onComplete = onComplete
        self.onCancel = onCancel
        super.init(frame: frame)
        wantsLayer = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    static func scan(surface: Surface) -> (matches: [Match], cellSize: NSSize) {
        let snap = surface.terminalStateSnapshot()
        let cols = max(snap.dimensions.cols, 1)
        let rows = max(snap.dimensions.rows, 1)
        let opt = surface.getOptimalFrameSize()
        let scrollerW: CGFloat = surface.scrollerStyle == .legacy
            ? NSScroller.scrollerWidth(for: .regular, scrollerStyle: .legacy)
            : 0
        let cellW = max((opt.width - scrollerW) / CGFloat(cols), 1)
        let cellH = max(opt.height / CGFloat(rows), 1)
        let cellSize = NSSize(width: cellW, height: cellH)

        var found: [Match] = []
        for visible in snap.visibleRows {
            let line = visible.text
            guard !line.isEmpty else { continue }
            var rowMatches: [Match] = []
            let nsLine = line as NSString
            let fullRange = NSRange(location: 0, length: nsLine.length)

            for (regex, hexMix) in patterns {
                for res in regex.matches(in: line, options: [], range: fullRange) {
                    guard let range = Range(res.range, in: line) else { continue }
                    var text = String(line[range])
                    // Trim trailing sentence punctuation from URLs / paths.
                    while let last = text.last, ",.;:!?".contains(last) {
                        text.removeLast()
                    }
                    guard !text.isEmpty else { continue }
                    if hexMix {
                        let hasDigit = text.contains(where: \.isNumber)
                        let hasLetter = text.contains(where: { "abcdef".contains($0) })
                        guard hasDigit && hasLetter else { continue }
                    }
                    let startCol = displayColumn(of: range.lowerBound, in: line)
                    let endCol = startCol + displayWidth(of: text)
                    // Avoid overlapping earlier higher-priority matches on the same row.
                    if rowMatches.contains(where: { startCol < $0.endCol && endCol > $0.startCol }) {
                        continue
                    }
                    rowMatches.append(Match(row: visible.row, startCol: startCol, endCol: min(endCol, cols), text: text))
                }
            }
            rowMatches.sort { $0.startCol < $1.startCol }
            found.append(contentsOf: rowMatches)
        }

        // Order bottom-to-top (nearest recent terminal output gets shortest home-row keys).
        found.sort { $0.row != $1.row ? $0.row > $1.row : $0.startCol < $1.startCol }
        let labels = makeLabels(count: found.count)
        for i in 0..<min(found.count, labels.count) {
            found[i].label = labels[i]
        }
        let labeled = found.filter { !$0.label.isEmpty }
        return (labeled, cellSize)
    }

    private static func displayColumn(of index: String.Index, in line: String) -> Int {
        displayWidth(of: String(line[..<index]))
    }

    private static func displayWidth(of text: String) -> Int {
        var cols = 0
        for ch in text {
            if let s = ch.unicodeScalars.first, isWide(s.value) {
                cols += 2
            } else {
                cols += 1
            }
        }
        return cols
    }

    private static func isWide(_ v: UInt32) -> Bool {
        (0x1100...0x115F).contains(v)
            || (0x2E80...0xA4CF).contains(v)
            || (0xAC00...0xD7A3).contains(v)
            || (0xF900...0xFAFF).contains(v)
            || (0x1F300...0x1FAFF).contains(v)
    }

    /// Generates prefix-free lowercase labels from the home-row alphabet.
    private static func makeLabels(count: Int) -> [String] {
        guard count > 0 else { return [] }
        let alpha = hintAlphabet
        if count <= alpha.count {
            return alpha.prefix(count).map(String.init)
        }
        // Reserve enough leading letters as 2-char prefixes so no 1-char label prefixes a 2-char label.
        let needTwo = count - alpha.count
        let prefixCount = min(alpha.count, Int(ceil(Double(needTwo) / Double(alpha.count - 1))))
        let singleCount = max(0, alpha.count - prefixCount)
        var out: [String] = []
        for i in 0..<singleCount {
            out.append(String(alpha[i]))
        }
        for p in singleCount..<alpha.count {
            for s in alpha {
                out.append("\(alpha[p])\(s)")
                if out.count >= count { return out }
            }
        }
        return out
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.black.withAlphaComponent(0.32).setFill()
        bounds.fill()

        let badgeFont = NSFont.monospacedSystemFont(ofSize: max(10, min(12, cellSize.height * 0.72)), weight: .bold)
        let matchFill = accent.withAlphaComponent(0.18)
        let matchStroke = accent.withAlphaComponent(0.75)

        for m in matches {
            let active = typedPrefix.isEmpty || m.label.hasPrefix(typedPrefix)
            let rect = NSRect(
                x: CGFloat(m.startCol) * cellSize.width,
                y: CGFloat(m.row) * cellSize.height,
                width: max(CGFloat(m.endCol - m.startCol) * cellSize.width, cellSize.width),
                height: cellSize.height)

            if active {
                let path = NSBezierPath(roundedRect: rect.insetBy(dx: -1, dy: 0), xRadius: 3, yRadius: 3)
                matchFill.setFill()
                path.fill()
                matchStroke.setStroke()
                path.lineWidth = 1
                path.stroke()
            }

            let shown = insertMode ? m.label.uppercased() : m.label
            let attrs: [NSAttributedString.Key: Any] = [
                .font: badgeFont,
                .foregroundColor: active ? NSColor.black : NSColor.secondaryLabelColor,
            ]
            let size = (shown as NSString).size(withAttributes: attrs)
            let padX: CGFloat = 4
            let badgeW = max(size.width + padX * 2, cellSize.width)
            let badgeH = max(size.height + 2, cellSize.height)
            let badgeX = min(max(rect.minX, 2), max(bounds.width - badgeW - 2, 2))
            let badgeY = min(max(rect.minY, 0), max(bounds.height - badgeH, 0))
            let badgeRect = NSRect(x: badgeX, y: badgeY, width: badgeW, height: badgeH)

            let pill = NSBezierPath(roundedRect: badgeRect, xRadius: 3, yRadius: 3)
            (active ? NSColor.systemYellow : NSColor.windowBackgroundColor.withAlphaComponent(0.45)).setFill()
            pill.fill()

            let textPoint = NSPoint(
                x: badgeRect.minX + (badgeRect.width - size.width) / 2,
                y: badgeRect.minY + (badgeRect.height - size.height) / 2)
            (shown as NSString).draw(at: textPoint, withAttributes: attrs)
        }

        // Bottom hint legend bar
        let legend = typedPrefix.isEmpty
            ? "Quick Select · key: copy · Shift+key: insert · Esc: cancel"
            : "Quick Select · prefix: \(typedPrefix) · Backspace: clear · Esc: cancel"
        let legendAttrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.systemFont(ofSize: 11, weight: .medium),
            .foregroundColor: NSColor.white,
        ]
        let legendSize = (legend as NSString).size(withAttributes: legendAttrs)
        let box = NSRect(
            x: (bounds.width - legendSize.width - 20) / 2,
            y: bounds.height - legendSize.height - 20,
            width: legendSize.width + 20,
            height: legendSize.height + 10)
        let boxPath = NSBezierPath(roundedRect: box, xRadius: 6, yRadius: 6)
        NSColor.black.withAlphaComponent(0.82).setFill()
        boxPath.fill()
        (legend as NSString).draw(
            at: NSPoint(x: box.minX + 10, y: box.minY + 5),
            withAttributes: legendAttrs)
    }

    override func keyDown(with event: NSEvent) {
        if Int(event.keyCode) == 53 { // Escape
            onCancel()
            return
        }
        if Int(event.keyCode) == 51 { // Backspace
            if !typedPrefix.isEmpty {
                typedPrefix.removeLast()
                needsDisplay = true
            } else {
                onCancel()
            }
            return
        }
        guard let raw = event.charactersIgnoringModifiers, raw.count == 1 else { return }
        let lower = raw.lowercased()
        guard let ch = lower.first, Self.hintAlphabet.contains(ch) else {
            onCancel()
            return
        }
        if typedPrefix.isEmpty {
            insertMode = event.modifierFlags.contains(.shift)
        }
        typedPrefix.append(ch)
        if let exact = matches.first(where: { $0.label == typedPrefix }) {
            onComplete(exact.text, insertMode)
            return
        }
        if !matches.contains(where: { $0.label.hasPrefix(typedPrefix) }) {
            onCancel()
            return
        }
        needsDisplay = true
    }

    override func mouseDown(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        for m in matches {
            let rect = NSRect(
                x: CGFloat(m.startCol) * cellSize.width,
                y: CGFloat(m.row) * cellSize.height,
                width: max(CGFloat(m.endCol - m.startCol) * cellSize.width, cellSize.width),
                height: cellSize.height)
            if rect.insetBy(dx: -4, dy: -2).contains(p) {
                onComplete(m.text, event.modifierFlags.contains(.shift))
                return
            }
        }
        onCancel()
    }
}
