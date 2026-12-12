import AppKit
import CoreText
import SwiftTerm

extension NSColor {
    /// `#rrggbb`, or nil for anything else.
    convenience init?(hex: String) {
        guard hex.count == 7, hex.first == "#", let v = UInt32(hex.dropFirst(), radix: 16) else { return nil }
        self.init(
            srgbRed: CGFloat((v >> 16) & 0xff) / 255,
            green: CGFloat((v >> 8) & 0xff) / 255,
            blue: CGFloat(v & 0xff) / 255,
            alpha: 1)
    }

    var hexString: String {
        let c = usingColorSpace(.sRGB) ?? self
        let n = { (x: CGFloat) in Int((min(max(x, 0), 1) * 255).rounded()) }
        return String(format: "#%02x%02x%02x", n(c.redComponent), n(c.greenComponent), n(c.blueComponent))
    }

    /// Perceived relative luminance in sRGB (`0` dark .. `1` bright).
    var relativeLuminance: CGFloat {
        let c = usingColorSpace(.sRGB) ?? self
        return 0.2126 * c.redComponent + 0.7152 * c.greenComponent + 0.0722 * c.blueComponent
    }

    /// Compares two colors in sRGB space including alpha.
    func isEquivalentColor(to other: NSColor) -> Bool {
        let a = usingColorSpace(.sRGB) ?? self
        let b = other.usingColorSpace(.sRGB) ?? other
        let eps: CGFloat = 0.001
        return abs(a.redComponent - b.redComponent) < eps
            && abs(a.greenComponent - b.greenComponent) < eps
            && abs(a.blueComponent - b.blueComponent) < eps
            && abs(a.alphaComponent - b.alphaComponent) < eps
    }
}

/// A session's way to start and look, from the settings and a profile.
struct Profile {
    var name = ""
    var shell = ""
    var args: [String] = []
    var directory = ""
    var theme = ""
    var fontFamily = ""
    var fontSize = 0
    var env: [String] = []

    init() {}

    init(_ d: [String: Any]) {
        name = d["name"] as? String ?? ""
        shell = d["shell"] as? String ?? ""
        args = d["args"] as? [String] ?? []
        directory = d["directory"] as? String ?? ""
        theme = d["theme"] as? String ?? ""
        fontFamily = d["font_family"] as? String ?? ""
        fontSize = d["font_size"] as? Int ?? 0
        env = d["env"] as? [String] ?? []
    }
}

struct Palette {
    var background: NSColor
    var foreground: NSColor
    var accent: NSColor
    var cursor: NSColor
    var selection: NSColor
    var ansi: [Color]?
    var ansiHex: [String] = []

    var isLight: Bool { background.relativeLuminance > 0.5 }

    /// The effective theme name for the current macOS light/dark appearance.
    static func effectiveThemeName(profile: Profile? = nil) -> String {
        let s = Store.shared
        let dark: Bool
        switch s.string("window.appearance") {
        case "light": dark = false
        case "dark": dark = true
        default: dark = NSApp.effectiveAppearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
        }
        let auto = s.string(dark ? "window.dark_theme" : "window.light_theme")
        return [profile?.theme ?? "", auto, s.string("ui.theme")].first { !$0.isEmpty } ?? ""
    }

    /// The theme for the current light or dark mode, with `[colors]` on top.
    static func current(profile: Profile?) -> Palette {
        let s = Store.shared
        let name = effectiveThemeName(profile: profile)
        let t = s.themes.first { $0["name"] as? String == name } ?? [:]
        func pick(_ key: String) -> NSColor? {
            NSColor(hex: s.string("colors.\(key)")) ?? NSColor(hex: t[key] as? String ?? "")
        }
        let bg = pick("background") ?? .textBackgroundColor
        let fg = pick("foreground") ?? .textColor
        let accent = NSColor(hex: t["accent"] as? String ?? "") ?? .controlAccentColor
        let own = s.strings("colors.ansi")
        let list = own.count == 16 ? own : (t["ansi"] as? [String] ?? [])
        let ansi = list.count == 16
            ? list.compactMap { NSColor(hex: $0).map { Color(nsColor: $0) } }
            : nil
        return Palette(
            background: bg,
            foreground: fg,
            accent: accent,
            cursor: pick("cursor") ?? fg,
            selection: pick("selection") ?? .selectedTextBackgroundColor,
            ansi: ansi?.count == 16 ? ansi : nil,
            ansiHex: list.count == 16 ? list : [])
    }
}

/// Discovers an installed Nerd Font Symbols / Nerd Font Mono face so Nerd Font
/// PUA icons render crisply even when the primary terminal font is SF Mono or Menlo.
final class NerdFontFallbackProvider: TerminalGlyphFallbackProvider, @unchecked Sendable {
    static let shared = NerdFontFallbackProvider()

    private let lock = NSLock()
    private let fontName: String?
    private var cache: [CGFloat: CTFont] = [:]

    var generation: UInt64 { 1 }
    var isAvailable: Bool { fontName != nil }

    private init() {
        let fm = NSFontManager.shared
        let families = fm.availableFontFamilies
        let preferred = [
            "Symbols Nerd Font Mono",
            "Symbols Nerd Font",
            "JetBrainsMono Nerd Font Mono",
            "MesloLGS NF",
            "MesloLGM Nerd Font Mono",
            "Hack Nerd Font Mono",
            "FiraCode Nerd Font Mono",
            "CaskaydiaCove Nerd Font Mono",
            "CaskaydiaMono Nerd Font Mono",
            "Iosevka Nerd Font Mono",
            "SauceCodePro Nerd Font Mono",
            "RobotoMono Nerd Font Mono",
            "UbuntuMono Nerd Font Mono",
            "DejaVuSansM Nerd Font Mono",
        ]
        var chosenFamily: String?
        for candidate in preferred {
            if let match = families.first(where: { $0.caseInsensitiveCompare(candidate) == .orderedSame }) {
                chosenFamily = match
                break
            }
        }
        if chosenFamily == nil {
            chosenFamily = families.first {
                let lower = $0.lowercased()
                return lower.contains("nerd font") && lower.contains("mono")
            } ?? families.first {
                let lower = $0.lowercased()
                return lower.contains("nerd font") || lower.hasSuffix(" nf") || lower.contains(" nfm")
            }
        }
        if let fam = chosenFamily,
           let nsFont = fm.font(withFamily: fam, traits: [], weight: 5, size: 13) {
            fontName = nsFont.fontName
        } else {
            fontName = nil
        }
    }

    func placementPolicy(for scalar: Unicode.Scalar) -> TerminalGlyphPlacementPolicy? {
        guard fontName != nil else { return nil }
        let v = scalar.value
        // Powerline (U+E0A0...U+E0D7), BMP PUA (U+E000...U+F8FF), Supplementary PUA-A (U+F0000...U+FFFFF)
        if (0xE000...0xF8FF).contains(v) || (0xF0000...0xFFFFF).contains(v) {
            return TerminalGlyphPlacementPolicy(placement: .icon)
        }
        return nil
    }

    func fallbackFont(forPointSize size: CGFloat) -> CTFont? {
        guard let fontName else { return nil }
        let key = (size * 4).rounded() / 4
        lock.lock()
        defer { lock.unlock() }
        if let existing = cache[key] { return existing }
        let created = CTFontCreateWithName(fontName as CFString, max(size, 4), nil)
        cache[key] = created
        return created
    }
}

enum Fonts {
    /// Size change from the View menu, for this run of the app only.
    static var delta = 0

    static func effectiveFamily(profile: Profile?) -> String {
        let s = Store.shared
        let raw = [profile?.fontFamily ?? "", s.string("font.family")].first { !$0.isEmpty } ?? ""
        if raw == "Consolas" && !fixedPitchFamilies.contains("Consolas") { return "" }
        return raw
    }

    static func effectiveSize(profile: Profile?) -> CGFloat {
        let s = Store.shared
        let rawBase = (profile?.fontSize ?? 0) > 0 ? (profile?.fontSize ?? 13) : s.int("font.size")
        let base = rawBase > 0 ? rawBase : 13
        return CGFloat(min(max(base + delta, 6), 96))
    }

    static func fontCacheKey(profile: Profile?) -> String {
        let fam = effectiveFamily(profile: profile)
        let size = effectiveSize(profile: profile)
        let lig = Store.shared.bool("font.ligatures")
        return "\(fam)|\(size)|\(lig)"
    }

    static func make(profile: Profile?) -> NSFont {
        let family = effectiveFamily(profile: profile)
        let size = effectiveSize(profile: profile)
        let ligatures = Store.shared.bool("font.ligatures")
        let base: NSFont
        if family.isEmpty {
            base = .monospacedSystemFont(ofSize: size, weight: .regular)
        } else {
            base = NSFontManager.shared.font(withFamily: family, traits: [], weight: 5, size: size)
                ?? .monospacedSystemFont(ofSize: size, weight: .regular)
        }
        guard !ligatures else { return base }
        let features: [[NSFontDescriptor.FeatureKey: Any]] = [
            [.typeIdentifier: kLigaturesType, .selectorIdentifier: kCommonLigaturesOffSelector],
            [.typeIdentifier: kLigaturesType, .selectorIdentifier: kRareLigaturesOffSelector],
            [.typeIdentifier: kContextualAlternatesType, .selectorIdentifier: kContextualAlternatesOffSelector],
        ]
        let desc = base.fontDescriptor.addingAttributes([.featureSettings: features])
        return NSFont(descriptor: desc, size: size) ?? base
    }

    static let fixedPitchFamilies: [String] = {
        let names = NSFontManager.shared.availableFontNames(with: .fixedPitchFontMask) ?? []
        let families = names.compactMap { NSFont(name: $0, size: 12)?.familyName }
        return Array(Set(families)).filter { !$0.hasPrefix(".") }.sorted()
    }()

    /// Size of one cell, used to size a new window.
    static func cell(_ font: NSFont, lineSpacing: CGFloat) -> NSSize {
        let w = ("M" as NSString).size(withAttributes: [.font: font]).width
        let h = (font.ascender - font.descender + font.leading) * max(lineSpacing, 1)
        return NSSize(width: ceil(w), height: ceil(h))
    }
}

/// A word safe to give to any POSIX shell.
func shellQuote(_ s: String) -> String {
    "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
}
