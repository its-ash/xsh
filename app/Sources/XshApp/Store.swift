import AppKit
import Combine
import Darwin

/// Runs the bundled `xsh` binary. All settings logic lives there.
enum XshCLI {
    struct Result {
        let status: Int32
        let out: Data
        let err: String
        var text: String { String(decoding: out, as: UTF8.self) }
    }

    static let binary: URL = {
        if let p = ProcessInfo.processInfo.environment["XSH_BIN"], !p.isEmpty {
            return URL(fileURLWithPath: p)
        }
        return Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/xsh")
    }()

    static func run(_ args: [String], stdin: Data? = nil, timeout: TimeInterval = 30) -> Result {
        let p = Process()
        p.executableURL = binary
        p.arguments = args
        let (out, err) = (Pipe(), Pipe())
        let input = stdin == nil ? nil : Pipe()
        p.standardOutput = out
        p.standardError = err
        p.standardInput = input ?? FileHandle.nullDevice
        do {
            try p.run()
        } catch {
            return Result(status: 127, out: Data(), err: "cannot start \(binary.path): \(error.localizedDescription)")
        }
        if let stdin, let input {
            // A child that exits early must give EPIPE, not a SIGPIPE that ends
            // the app; a child that writes first must not block the caller.
            let h = input.fileHandleForWriting
            _ = fcntl(h.fileDescriptor, F_SETNOSIGPIPE, 1)
            DispatchQueue.global().async {
                try? h.write(contentsOf: stdin)
                try? h.close()
            }
        }
        // Read both pipes at the same time: a full pipe blocks the child.
        var outData = Data()
        var errData = Data()
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            let group = DispatchGroup()
            group.enter()
            DispatchQueue.global().async {
                errData = err.fileHandleForReading.readDataToEndOfFile()
                group.leave()
            }
            outData = out.fileHandleForReading.readDataToEndOfFile()
            group.wait()
            p.waitUntilExit()
            done.signal()
        }
        if done.wait(timeout: .now() + timeout) == .timedOut {
            if p.isRunning { p.terminate() }
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.5) {
                if p.isRunning { kill(p.processIdentifier, SIGKILL) }
            }
            return Result(status: 124, out: Data(), err: "command timed out: xsh \(args.joined(separator: " "))")
        }
        return Result(status: p.terminationStatus, out: outData, err: String(decoding: errData, as: UTF8.self))
    }
}

extension Notification.Name {
    static let xshSettingsChanged = Notification.Name("xshSettingsChanged")
}

/// The settings, as `xsh app state` reports them. Keys are `section.key`
/// for `config.toml` and `ai.section.key` for `ai.toml`.
final class Store: ObservableObject {
    static let shared = Store()

    /// Sane fallback defaults mirroring `rushy-config`, used until live state
    /// loads and to highlight modified settings in Preferences.
    static let defaults: [String: Any] = [
        // updates
        "updates.auto_check": true,
        // window
        "window.columns": 120,
        "window.rows": 34,
        "window.opacity": 100,
        "window.blur": false,
        "window.padding": 6,
        "window.appearance": "system",
        "window.light_theme": "",
        "window.dark_theme": "",
        "window.titlebar": "native",
        "window.tab_bar": "auto",
        "window.always_on_top": false,
        "window.quit_when_last_closed": false,
        "window.dim_inactive_panes": false,
        "window.restore_session": true,
        "window.confirm_close": "processes",
        "window.on_exit": "close",
        "window.new_tab_directory": "previous",
        "window.custom_directory": "",
        "window.quick_terminal": false,
        "window.translucent_cells": false,
        // font
        "font.family": "",
        "font.size": 13,
        "font.line_spacing": 100,
        "font.smoothing": true,
        "font.bright_bold": true,
        "font.custom_block_glyphs": true,
        "font.min_contrast": 1,
        "font.ligatures": true,
        // colors
        "colors.background": "",
        "colors.foreground": "",
        "colors.cursor": "",
        "colors.selection": "",
        "colors.ansi": [String](),
        // terminal
        "terminal.shell": "",
        "terminal.args": [String](),
        "terminal.login_shell": true,
        "terminal.env": [String](),
        "terminal.term": "xterm-256color",
        "terminal.scrollback": 10_000,
        "terminal.cursor_style": "block",
        "terminal.cursor_blink": true,
        "terminal.option_as_meta": true,
        "terminal.mouse_reporting": true,
        "terminal.copy_on_select": false,
        "terminal.paste_warning": true,
        "terminal.clipboard_read": false,
        "terminal.bell": "visual",
        "terminal.links": "command_click",
        "terminal.backspace_ctrl_h": false,
        "terminal.scroll_speed": 100,
        "terminal.scroller": "overlay",
        "terminal.gpu": true,
        "terminal.notify_silent": false,
        // keys
        "keys.global_hotkey": "",
        "keys.new_window": "cmd+n",
        "keys.new_tab": "cmd+t",
        "keys.close": "cmd+w",
        "keys.split_right": "cmd+d",
        "keys.split_down": "cmd+shift+d",
        "keys.equalize_panes": "cmd+ctrl+e",
        "keys.next_pane": "cmd+]",
        "keys.previous_pane": "cmd+[",
        "keys.focus_left": "cmd+alt+left",
        "keys.focus_right": "cmd+alt+right",
        "keys.focus_up": "cmd+alt+up",
        "keys.focus_down": "cmd+alt+down",
        "keys.next_tab": "cmd+shift+]",
        "keys.previous_tab": "cmd+shift+[",
        "keys.find": "cmd+f",
        "keys.find_next": "cmd+g",
        "keys.find_previous": "cmd+shift+g",
        "keys.clear_scrollback": "cmd+k",
        "keys.reset": "cmd+alt+r",
        "keys.font_bigger": "cmd+=",
        "keys.font_smaller": "cmd+-",
        "keys.font_reset": "cmd+0",
        "keys.fullscreen": "cmd+ctrl+f",
        "keys.settings": "cmd+,",
        "keys.zoom_pane": "cmd+shift+return",
        "keys.jump_prev_prompt": "cmd+up",
        "keys.jump_next_prompt": "cmd+down",
        "keys.copy_last_output": "cmd+shift+c",
        "keys.broadcast_input": "cmd+shift+i",
        "keys.reopen_tab": "cmd+shift+t",
        "keys.rename_tab": "cmd+shift+r",
        "keys.quick_select": "cmd+shift+o",
        "keys.swap_pane": "cmd+ctrl+s",
        "keys.detach_pane": "cmd+ctrl+d",
        "keys.resize_left": "cmd+ctrl+left",
        "keys.resize_right": "cmd+ctrl+right",
        "keys.resize_up": "cmd+ctrl+up",
        "keys.resize_down": "cmd+ctrl+down",
        // shell
        "shell.capture_stderr": true,
        "shell.edit_mode": "emacs",
        "shell.autosuggest": true,
        "shell.auto_cd": true,
        "shell.cdpath": [String](),
        "shell.confirm_exit_with_jobs": true,
        "shell.notify_after_secs": 10,
        "shell.terminal_integration": true,
        "shell.ssh_integration": true,
        "shell.suggest_typos": true,
        "shell.rc_file": "init.xsh",
        "shell.import_rc": "auto",
        // ui
        "ui.theme": "neon",
        "ui.screen_reader": false,
        "ui.no_color": false,
        "ui.status_bar": true,
        "ui.hot_reload": true,
        "ui.highlight": true,
        "ui.right_prompt": true,
        "ui.transient_prompt": false,
        // mux
        "mux.prefix": "C-b",
        "mux.shell": "",
        // bundles
        "bundles.allow_hooks": true,
        "bundles.disabled": [String](),
        // history
        "history.enabled": true,
        "history.editor_entries": 5_000,
        "history.key_source": "auto",
        "history.ignore_dups": true,
        "history.ignore_space": true,
        // ai
        "ai.default.provider": "openai",
        "ai.default.model": "",
        "ai.default.temperature": 0.2,
        "ai.default.review_model": "",
        "ai.default.timeout_secs": 120,
        "ai.default.max_tokens": 1_024,
        "ai.default.max_context_tokens": 8_000,
        "ai.default.safety_review": true,
        "ai.default.approve_each_step": true,
        "ai.default.autopilot": false,
        "ai.context.listing": true,
        "ai.context.shell": true,
        "ai.context.bundles": true,
        "ai.context.git_status": true,
        "ai.context.history": 20,
    ]

    private struct PendingWrite {
        let work: DispatchWorkItem
        let args: [String]
        let value: Any
    }

    private struct WatchPaths {
        let configFile: String
        let aiFile: String
        let configDir: String
        let themesDir: String
        let bundlesDir: String

        var isEmpty: Bool {
            configFile.isEmpty && aiFile.isEmpty && themesDir.isEmpty && bundlesDir.isEmpty
        }
    }

    private static var cacheURL: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Caches")
        return base.appendingPathComponent("xsh/app-state.json")
    }

    @Published private(set) var root: [String: Any] = [:]
    @Published var error: String?

    private let writer = DispatchQueue(label: "xsh.settings.writer")
    private var pending: [String: PendingWrite] = [:]
    private var inFlight: [String: (id: UUID, value: Any)] = [:]
    private var flat: [String: Any] = [:]
    private var lastOut = Data()
    private var watchPaths = WatchPaths(configFile: "", aiFile: "", configDir: "", themesDir: "", bundlesDir: "")
    private var watchedDirsKey = ""
    private var dirSources: [DispatchSourceFileSystemObject] = []
    private var watchDebounce: DispatchWorkItem?
    private var stamp = ""
    private var timer: Timer?

    private init() {}

    // MARK: Read

    var config: [String: Any] { root["config"] as? [String: Any] ?? [:] }
    var ai: [String: Any] { root["ai"] as? [String: Any] ?? [:] }
    var paths: [String: Any] { root["paths"] as? [String: Any] ?? [:] }
    var themes: [[String: Any]] { root["themes"] as? [[String: Any]] ?? [] }
    var bundles: [[String: Any]] { root["bundles"] as? [[String: Any]] ?? [] }
    var profiles: [[String: Any]] { config["profiles"] as? [[String: Any]] ?? [] }
    var allKeys: [String] { root["keys"] as? [String] ?? [] }
    var version: String { root["version"] as? String ?? "" }
    var saveError: String? { error ?? (root["config_error"] as? String) }

    var profilesStamp: String {
        guard let data = try? JSONSerialization.data(withJSONObject: profiles, options: [.sortedKeys]) else { return "" }
        return String(decoding: data, as: UTF8.self)
    }

    func path(_ name: String) -> String { paths[name] as? String ?? "" }

    func value(_ key: String) -> Any? { flat[key] ?? Self.defaults[key] }

    func bool(_ key: String) -> Bool { value(key) as? Bool ?? false }
    func int(_ key: String) -> Int { (value(key) as? NSNumber)?.intValue ?? 0 }
    func double(_ key: String) -> Double { (value(key) as? NSNumber)?.doubleValue ?? 0 }
    func string(_ key: String) -> String { value(key) as? String ?? "" }
    func strings(_ key: String) -> [String] { value(key) as? [String] ?? [] }

    /// Whether `key` currently differs from its built-in default.
    func isModified(_ key: String) -> Bool {
        guard let def = Self.defaults[key], let cur = value(key) else { return false }
        if key == "font.family", let s = cur as? String, s == "Consolas", !Fonts.fixedPitchFamilies.contains("Consolas") {
            return false
        }
        if let b1 = cur as? Bool, let b2 = def as? Bool { return b1 != b2 }
        if let n1 = cur as? NSNumber, let n2 = def as? NSNumber {
            return abs(n1.doubleValue - n2.doubleValue) > 0.0001
        }
        if let s1 = cur as? String, let s2 = def as? String { return s1 != s2 }
        if let a1 = cur as? [String], let a2 = def as? [String] { return a1 != a2 }
        return false
    }

    // MARK: Load

    func start() {
        loadCachedState()
        let wp = currentWatchPaths()
        writer.async { [weak self] in
            guard let self else { return }
            self.watchPaths = wp
            self.stamp = Self.fileStamp(for: wp)
            self.rebuildDirectoryWatchers(for: wp)
        }
        reload()
        let t = Timer(timeInterval: 1, repeats: true) { [weak self] _ in self?.poll() }
        t.tolerance = 0.3
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    private func loadCachedState() {
        guard let data = try? Data(contentsOf: Self.cacheURL),
              let parsed = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        else { return }
        root = parsed
        flat = Self.flatten(parsed)
        lastOut = data
    }

    private static func writeCache(_ data: Data) {
        let url = cacheURL
        do {
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try data.write(to: url, options: .atomic)
        } catch {
            // Non-fatal: cache is best-effort.
        }
    }

    func reload() {
        writer.async { [weak self] in
            let r = XshCLI.run(["app", "state"])
            if r.status == 0, !r.out.isEmpty {
                Self.writeCache(r.out)
            }
            DispatchQueue.main.async { self?.apply(r) }
        }
    }

    private static func flatten(_ root: [String: Any]) -> [String: Any] {
        var out: [String: Any] = [:]
        func walk(_ dict: [String: Any], prefix: String) {
            for (k, v) in dict {
                let full = prefix.isEmpty ? k : "\(prefix).\(k)"
                out[full] = v
                if let nested = v as? [String: Any] {
                    walk(nested, prefix: full)
                }
            }
        }
        if let cfg = root["config"] as? [String: Any] { walk(cfg, prefix: "") }
        if let ai = root["ai"] as? [String: Any] { walk(ai, prefix: "ai") }
        return out
    }

    private func apply(_ r: XshCLI.Result) {
        if error == nil, r.status == 0, r.out == lastOut, pending.isEmpty, inFlight.isEmpty {
            return
        }
        guard r.status == 0,
              var next = (try? JSONSerialization.jsonObject(with: r.out)) as? [String: Any]
        else {
            error = r.err.isEmpty ? "`xsh app state` failed" : r.err.trimmingCharacters(in: .whitespacesAndNewlines)
            return
        }
        lastOut = r.out
        // A value still waiting to be saved wins over the older value on disk.
        for (key, f) in inFlight { Self.put(&next, key, f.value) }
        for (key, p) in pending { Self.put(&next, key, p.value) }

        let changed = !NSDictionary(dictionary: next).isEqual(to: root)
        let wp = WatchPaths(
            configFile: (next["paths"] as? [String: Any])?["config_file"] as? String ?? "",
            aiFile: (next["paths"] as? [String: Any])?["ai_file"] as? String ?? "",
            configDir: (next["paths"] as? [String: Any])?["config_dir"] as? String ?? "",
            themesDir: (next["paths"] as? [String: Any])?["themes_dir"] as? String ?? "",
            bundlesDir: ((next["paths"] as? [String: Any])?["config_dir"] as? String).map { $0 + "/bundles" } ?? "")
        writer.async { [weak self] in
            guard let self else { return }
            self.watchPaths = wp
            self.stamp = Self.fileStamp(for: wp)
            self.rebuildDirectoryWatchers(for: wp)
        }
        guard changed else { return }
        root = next
        flat = Self.flatten(next)
        NotificationCenter.default.post(name: .xshSettingsChanged, object: nil)
    }

    private func currentWatchPaths() -> WatchPaths {
        let cfgDir = path("config_dir")
        return WatchPaths(
            configFile: path("config_file"),
            aiFile: path("ai_file"),
            configDir: cfgDir,
            themesDir: path("themes_dir"),
            bundlesDir: cfgDir.isEmpty ? "" : cfgDir + "/bundles")
    }

    private func rebuildDirectoryWatchers(for wp: WatchPaths) {
        let dirs = [wp.configDir, wp.themesDir, wp.bundlesDir].filter { !$0.isEmpty }
        let key = dirs.joined(separator: "|")
        guard key != watchedDirsKey else { return }
        watchedDirsKey = key
        dirSources.forEach { $0.cancel() }
        dirSources = []
        for dir in dirs {
            let fd = open(dir, O_EVTONLY)
            guard fd >= 0 else { continue }
            let src = DispatchSource.makeFileSystemObjectSource(
                fileDescriptor: fd,
                eventMask: [.write, .rename, .delete, .extend, .attrib],
                queue: writer)
            src.setEventHandler { [weak self] in
                self?.scheduleImmediatePoll()
            }
            src.setCancelHandler { close(fd) }
            src.resume()
            dirSources.append(src)
        }
    }

    private func scheduleImmediatePoll() {
        watchDebounce?.cancel()
        let item = DispatchWorkItem { [weak self] in
            self?.checkChangesOnWriter()
        }
        watchDebounce = item
        writer.asyncAfter(deadline: .now() + 0.12, execute: item)
    }

    /// Computes a deterministic stamp covering config files, every theme `*.toml`,
    /// and every `bundles/*/bundle.toml` so edits to existing files hot-reload.
    private static func fileStamp(for wp: WatchPaths) -> String {
        let fm = FileManager.default
        var parts: [String] = []
        func record(_ path: String) {
            guard !path.isEmpty else { return }
            if let attrs = try? fm.attributesOfItem(atPath: path) {
                let mtime = (attrs[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
                let size = (attrs[.size] as? NSNumber)?.int64Value ?? 0
                parts.append("\(path)=\(mtime):\(size)")
            } else {
                parts.append("\(path)=0")
            }
        }
        record(wp.configFile)
        record(wp.aiFile)
        if !wp.themesDir.isEmpty {
            record(wp.themesDir)
            if let names = try? fm.contentsOfDirectory(atPath: wp.themesDir) {
                for name in names.sorted() where name.hasSuffix(".toml") {
                    record(wp.themesDir + "/" + name)
                }
            }
        }
        if !wp.bundlesDir.isEmpty {
            record(wp.bundlesDir)
            if let names = try? fm.contentsOfDirectory(atPath: wp.bundlesDir) {
                for name in names.sorted() where !name.hasPrefix(".") {
                    let sub = wp.bundlesDir + "/" + name
                    record(sub)
                    record(sub + "/bundle.toml")
                }
            }
        }
        return parts.joined(separator: "|")
    }

    private func checkChangesOnWriter() {
        guard !watchPaths.isEmpty else { return }
        let now = Self.fileStamp(for: watchPaths)
        guard now != stamp else { return }
        stamp = now
        let r = XshCLI.run(["app", "state"])
        if r.status == 0, !r.out.isEmpty {
            Self.writeCache(r.out)
        }
        DispatchQueue.main.async { [weak self] in self?.apply(r) }
    }

    private func poll() {
        writer.async { [weak self] in
            self?.checkChangesOnWriter()
        }
    }

    // MARK: Write

    private static func put(_ root: inout [String: Any], _ key: String, _ value: Any) {
        var parts = key.split(separator: ".").map(String.init)
        guard !parts.isEmpty else { return }
        let top = parts.first == "ai" ? parts.removeFirst() : "config"
        func set(_ d: [String: Any], _ path: ArraySlice<String>) -> [String: Any] {
            var d = d
            guard let head = path.first else { return d }
            if path.count == 1 {
                d[head] = value
            } else {
                d[head] = set(d[head] as? [String: Any] ?? [:], path.dropFirst())
            }
            return d
        }
        root[top] = set(root[top] as? [String: Any] ?? [:], parts[...])
    }

    private static func toml(_ v: Any) -> String {
        if let b = v as? Bool { return b ? "true" : "false" }
        if let n = v as? NSNumber { return n.stringValue }
        let opts: JSONSerialization.WritingOptions = [.fragmentsAllowed, .withoutEscapingSlashes]
        guard let d = try? JSONSerialization.data(withJSONObject: v, options: opts) else { return "\"\"" }
        return String(decoding: d, as: UTF8.self)
    }

    /// Changes the value now and saves it after a short pause, so a slider
    /// or a typed word gives one write and not one per step.
    func set(_ key: String, _ value: Any) {
        Self.put(&root, key, value)
        flat[key] = value
        lastOut = Data()
        NotificationCenter.default.post(name: .xshSettingsChanged, object: nil)
        pending[key]?.work.cancel()
        let isAI = key.hasPrefix("ai.")
        let name = isAI ? String(key.dropFirst(3)) : key
        // Blank lines of a list are only there while the user types.
        let raw = Self.toml((value as? [String])?.filter { !$0.isEmpty } ?? value)
        // In `ai.toml`, an empty text means "use the default", which is no entry.
        let args = isAI
            ? (value as? String == "" ? ["app", "ai-unset", name] : ["app", "ai-set", name, raw])
            : ["config", "set", name, raw]
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pending[key] = nil
            let token = UUID()
            self.inFlight[key] = (token, value)
            self.save(args, clearingInFlight: (key, token))
        }
        pending[key] = PendingWrite(work: work, args: args, value: value)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25, execute: work)
    }

    /// Goes back to the default value.
    func unset(_ key: String) {
        pending[key]?.work.cancel()
        pending[key] = nil
        inFlight[key] = nil
        lastOut = Data()
        if let def = Self.defaults[key] {
            Self.put(&root, key, def)
            flat[key] = def
            NotificationCenter.default.post(name: .xshSettingsChanged, object: nil)
        }
        let isAI = key.hasPrefix("ai.")
        save(isAI ? ["app", "ai-unset", String(key.dropFirst(3))] : ["config", "unset", key])
    }

    func save(
        _ args: [String],
        stdin: Data? = nil,
        clearingInFlight: (key: String, token: UUID)? = nil,
        done: ((XshCLI.Result) -> Void)? = nil
    ) {
        writer.async { [weak self] in
            let r = XshCLI.run(args, stdin: stdin)
            let state = XshCLI.run(["app", "state"])
            if state.status == 0, !state.out.isEmpty {
                Self.writeCache(state.out)
            }
            if let self { self.stamp = Self.fileStamp(for: self.watchPaths) }
            DispatchQueue.main.async {
                guard let self else { return }
                // Clear inFlight BEFORE apply(state) so failed/rejected writes roll back cleanly.
                if let clear = clearingInFlight, self.inFlight[clear.key]?.id == clear.token {
                    self.inFlight[clear.key] = nil
                }
                self.error = r.status == 0 ? nil : r.err.trimmingCharacters(in: .whitespacesAndNewlines)
                self.apply(state)
                done?(r)
            }
        }
    }

    /// Flushes any debounced writes synchronously before application termination.
    func flushPendingWrites() {
        let items = pending.values.map { item -> [String] in
            item.work.cancel()
            return item.args
        }
        pending.removeAll()
        inFlight.removeAll()
        guard !items.isEmpty else {
            writer.sync {}
            return
        }
        writer.sync {
            for args in items {
                _ = XshCLI.run(args, timeout: 5)
            }
            let state = XshCLI.run(["app", "state"], timeout: 5)
            if state.status == 0, !state.out.isEmpty {
                Self.writeCache(state.out)
            }
        }
    }

    func saveProfiles(_ list: [[String: Any]]) {
        guard let d = try? JSONSerialization.data(withJSONObject: list) else { return }
        save(["app", "set-profiles"], stdin: d)
    }
}
