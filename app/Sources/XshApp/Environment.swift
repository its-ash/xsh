import AppKit
import Darwin

/// Facts about the user's session and about running processes.
enum Session {
    /// The user's login shell from the account database.
    static let loginShell: String = {
        if let e = getpwuid(getuid()), let s = e.pointee.pw_shell, let v = String(validatingUTF8: s), !v.isEmpty {
            return v
        }
        return "/bin/zsh"
    }()

    private static let pathLock = NSLock()
    private static var pathStarted = false
    private static var cachedLoginPath: String?
    private static var pathCacheKey: String { "xsh.loginPath.\(loginShell)" }

    private static let fastDefaultPath: String = {
        let envPath = ProcessInfo.processInfo.environment["PATH"] ?? ""
        let extras = ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        var parts = envPath.split(separator: ":").map(String.init)
        for p in extras where !parts.contains(p) { parts.append(p) }
        return parts.joined(separator: ":")
    }()

    private static let knownShells: Set<String> = [
        "xsh", "rushy", "zsh", "bash", "sh", "fish", "dash", "tcsh", "csh", "ksh", "nu", "elvish", "pwsh", "ion",
    ]

    /// Starts resolving the login shell `PATH` in the background. Uses the cached
    /// `PATH` from earlier launches immediately so the main thread never stalls.
    static func warmLoginPath() {
        pathLock.lock()
        if pathStarted {
            pathLock.unlock()
            return
        }
        pathStarted = true
        if let saved = UserDefaults.standard.string(forKey: pathCacheKey), !saved.isEmpty {
            cachedLoginPath = saved
        }
        pathLock.unlock()

        DispatchQueue.global(qos: .userInitiated).async {
            let fresh = fetchLoginPath()
            guard let fresh, !fresh.isEmpty else { return }
            pathLock.lock()
            cachedLoginPath = fresh
            UserDefaults.standard.set(fresh, forKey: pathCacheKey)
            pathLock.unlock()
        }
    }

    private static func fetchLoginPath() -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: loginShell)
        p.arguments = ["-lc", "printf %s \"$PATH\""]
        let out = Pipe()
        p.standardOutput = out
        p.standardError = FileHandle.nullDevice
        p.standardInput = FileHandle.nullDevice
        guard (try? p.run()) != nil else { return nil }
        var data = Data()
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            data = out.fileHandleForReading.readDataToEndOfFile()
            p.waitUntilExit()
            done.signal()
        }
        if done.wait(timeout: .now() + 2) == .timedOut {
            if p.isRunning { p.terminate() }
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.5) {
                if p.isRunning { kill(p.processIdentifier, SIGKILL) }
            }
            return nil
        }
        let text = String(decoding: data, as: UTF8.self)
        return p.terminationStatus == 0 && !text.isEmpty ? text : nil
    }

    /// Non-blocking `PATH` of a login shell. Returns cached login `PATH` or a
    /// fast default immediately while background resolution refreshes the cache.
    static var loginPath: String {
        warmLoginPath()
        pathLock.lock()
        let path = cachedLoginPath
        pathLock.unlock()
        return path ?? fastDefaultPath
    }

    /// Locates an executable by name along `loginPath`.
    static func findExecutable(_ name: String) -> String? {
        guard !name.isEmpty else { return nil }
        let fm = FileManager.default
        if name.contains("/") {
            let expanded = (name as NSString).expandingTildeInPath
            return fm.isExecutableFile(atPath: expanded) ? expanded : nil
        }
        for dir in loginPath.split(separator: ":") {
            let candidate = "\(dir)/\(name)"
            if fm.isExecutableFile(atPath: candidate) { return candidate }
        }
        return nil
    }

    /// The environment of a new session.
    static func environment(extra: [String]) -> [String] {
        var env = ProcessInfo.processInfo.environment
        env.removeValue(forKey: "XSH_BIN")
        let term = Store.shared.string("terminal.term")
        env["TERM"] = term.isEmpty ? "xterm-256color" : term
        env["COLORTERM"] = "truecolor"
        env["TERM_PROGRAM"] = "xsh"
        env["TERM_PROGRAM_VERSION"] = Store.shared.version
        env["SHELL"] = env["SHELL"] ?? loginShell
        if env["LANG"] == nil {
            let base = Locale.current.identifier.split(separator: "@", maxSplits: 1).first.map(String.init) ?? "en_US"
            env["LANG"] = (base.isEmpty ? "en_US" : base) + ".UTF-8"
        }
        // The `xsh` of this app comes first: an older copy can be on the `PATH`.
        env["PATH"] = XshCLI.binary.deletingLastPathComponent().path + ":" + loginPath
        for pair in Store.shared.strings("terminal.env") + extra {
            guard let eq = pair.firstIndex(of: "="), eq != pair.startIndex else { continue }
            env[String(pair[..<eq])] = String(pair[pair.index(after: eq)...])
        }
        return env.map { "\($0.key)=\($0.value)" }
    }

    /// Short process name for `pid`, if available.
    static func processName(_ pid: pid_t) -> String? {
        guard pid > 0 else { return nil }
        var buf = [CChar](repeating: 0, count: 256)
        let len = proc_name(pid, &buf, UInt32(buf.count))
        guard len > 0 else { return nil }
        return String(cString: buf)
    }

    private static func childPids(of pid: pid_t) -> [pid_t] {
        guard pid > 0 else { return [] }
        var ids = [pid_t](repeating: 0, count: 64)
        let bytes = ids.withUnsafeMutableBytes { buf in
            proc_listpids(UInt32(PROC_PPID_ONLY), UInt32(pid), buf.baseAddress, Int32(buf.count))
        }
        guard bytes > 0 else { return [] }
        let count = min(ids.count, Int(bytes) / MemoryLayout<pid_t>.size)
        return ids.prefix(count).filter { $0 > 0 }
    }

    /// Whether `pid` has child processes.
    static func hasChildren(_ pid: pid_t) -> Bool {
        !childPids(of: pid).isEmpty
    }

    /// Whether the session is actively running a foreground program.
    /// Detects both foreground job groups (`tcgetpgrp != shellPid`) and `exec`ed
    /// programs (`exec vim`/`exec ssh`), while avoiding false alarms from
    /// detached background daemons in separate process groups.
    static func hasForegroundProcess(masterFd: Int32, shellPid: pid_t) -> Bool {
        guard shellPid > 0 else { return false }
        let fgPgrp: pid_t = masterFd >= 0 ? tcgetpgrp(masterFd) : -1
        if fgPgrp > 0 && fgPgrp != shellPid {
            return true
        }
        if let name = processName(shellPid) {
            let trimmed = name.hasPrefix("-") ? String(name.dropFirst()) : name
            if !trimmed.isEmpty && !knownShells.contains(trimmed.lowercased()) {
                return true
            }
        }
        if fgPgrp > 0 {
            return childPids(of: shellPid).contains { getpgid($0) == fgPgrp }
        }
        return hasChildren(shellPid)
    }

    /// The working folder of `pid`.
    static func cwd(_ pid: pid_t) -> String? {
        guard pid > 0 else { return nil }
        var info = proc_vnodepathinfo()
        let size = Int32(MemoryLayout<proc_vnodepathinfo>.size)
        guard proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, &info, size) == size else { return nil }
        return withUnsafePointer(to: &info.pvi_cdir.vip_path) { p in
            p.withMemoryRebound(to: CChar.self, capacity: Int(MAXPATHLEN)) { String(cString: $0) }
        }
    }
}
