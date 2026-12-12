//! Option suggestions taken from man pages and `--help` output.
//!
//! After you run a command, xsh reads its man page (or falls back to safe
//! `--help` parsing for modern CLI tools) in the background and caches the
//! parsed options in memory (LRU) and optionally on disk (`man-cache.json`,
//! 7-day TTL). Pressing `-<Tab>` deduplicates in-flight lookups and never
//! blocks the prompt for more than 350 ms.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAN_TIMEOUT: Duration = Duration::from_secs(2);
const HELP_TIMEOUT: Duration = Duration::from_millis(500);
const SYNC_LOAD_TIMEOUT: Duration = Duration::from_millis(350);
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_MAN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_HELP_BYTES: u64 = 512 * 1024;
const MAX_OPTIONS: usize = 400;
const MAX_HELP: usize = 70;
const MAX_CACHE_ENTRIES: usize = 128;
const CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const CACHE_VERSION: u64 = 1;
const CACHE_FILE: &str = "man-cache.json";

/// Shell builtins, destructive utilities, and interactive programs that must
/// never be invoked with `--help` during completion fallback.
const UNSAFE_HELP_COMMANDS: &[&str] = &[
    ".",
    "[",
    "alias",
    "bash",
    "bg",
    "break",
    "btop",
    "builtin",
    "cat",
    "cd",
    "chmod",
    "chown",
    "chsh",
    "clear",
    "command",
    "continue",
    "csh",
    "dash",
    "dd",
    "declare",
    "diskutil",
    "doas",
    "echo",
    "ed",
    "emacs",
    "eval",
    "ex",
    "exec",
    "exit",
    "export",
    "false",
    "fdisk",
    "fg",
    "fish",
    "fsck",
    "ftp",
    "halt",
    "hash",
    "head",
    "history",
    "htop",
    "init",
    "irb",
    "jobs",
    "kill",
    "killall",
    "ksh",
    "launchctl",
    "less",
    "local",
    "login",
    "logout",
    "mail",
    "mkfs",
    "mongo",
    "more",
    "mount",
    "mysql",
    "nano",
    "nc",
    "netcat",
    "node",
    "nvim",
    "open",
    "osascript",
    "passwd",
    "perl",
    "pkill",
    "poweroff",
    "psql",
    "pwd",
    "python",
    "python3",
    "read",
    "readonly",
    "reboot",
    "redis-cli",
    "reset",
    "return",
    "rm",
    "rmdir",
    "ruby",
    "scp",
    "screen",
    "set",
    "sftp",
    "sh",
    "shift",
    "shutdown",
    "sleep",
    "source",
    "sqlite3",
    "ssh",
    "stty",
    "su",
    "sudo",
    "tail",
    "tcsh",
    "tee",
    "telnet",
    "test",
    "times",
    "tmux",
    "top",
    "tput",
    "trap",
    "true",
    "typeset",
    "ulimit",
    "umask",
    "umount",
    "unalias",
    "unset",
    "vi",
    "vim",
    "wait",
    "wall",
    "watch",
    "write",
    "yes",
    "zsh",
];

/// Modern subcommand-oriented CLIs where `<cmd> <sub> --help` is safe and useful.
const SUBCOMMAND_HELP_CLIS: &[&str] = &[
    "aws",
    "brew",
    "bun",
    "cargo",
    "conda",
    "docker",
    "fly",
    "gcloud",
    "gh",
    "git",
    "go",
    "helm",
    "jj",
    "kubectl",
    "mise",
    "nix",
    "npm",
    "pip",
    "pnpm",
    "podman",
    "poetry",
    "prisma",
    "rustup",
    "stripe",
    "supabase",
    "terraform",
    "uv",
    "vercel",
    "wrangler",
    "xsh",
    "yarn",
];

/// One option found in a man page or `--help` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opt {
    /// The flag, such as `-x` or `--verbose`.
    pub flag: String,
    /// A short description.
    pub help: String,
}

/// Whether `name` is safe to pass to `man` as a page name.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

/// Removes terminal overstrikes (`x\bx`, `_\bx`) and ANSI/OSC escapes.
#[must_use]
pub fn clean(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{8}' => {
                out.pop();
            }
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

fn clip(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = one_line
        .split_once(". ")
        .map_or(one_line.as_str(), |(a, _)| a)
        .trim_end_matches('.');
    if first.chars().count() <= MAX_HELP {
        first.to_owned()
    } else {
        let cut: String = first.chars().take(MAX_HELP - 1).collect();
        format!("{cut}…")
    }
}

/// Turns one word of the flag column into a flag, or `None`.
fn as_flag(token: &str) -> Option<String> {
    let token = token.trim_matches(|c: char| matches!(c, ',' | ';' | '|'));
    let name = token.split(['=', '[', '<']).next().unwrap_or_default();
    let body = name.trim_start_matches('-');
    let dashes = name.len() - body.len();
    let valid = (1..=2).contains(&dashes)
        && !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && (dashes == 2 || body.chars().all(|c| c.is_ascii_alphanumeric()))
        && body.chars().next().is_some_and(char::is_alphanumeric);
    valid.then(|| name.to_owned())
}

/// The flags of an option header such as `-C DIR, --directory=DIR` or
/// `-t, --type <TYPE>...`, or `None` when the text is prose.
fn flags_of(column: &str) -> Option<Vec<String>> {
    let mut flags = Vec::new();
    let mut after_flag = false;
    for tok in column
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
    {
        if let Some(f) = as_flag(tok) {
            flags.push(f);
            after_flag = true;
        } else if after_flag && tok.len() <= 24 && (!tok.ends_with('.') || tok.ends_with("...")) {
            after_flag = false;
        } else {
            return None;
        }
    }
    (!flags.is_empty()).then_some(flags)
}

/// Finds the options in the text of a man page or `--help` output.
///
/// Reads lines starting with a flag (`-v, --verbose  Be loud.`,
/// `-g, --glob <GLOB>  Filter files`). The description is the rest of the
/// line, or the next non-flag line when the flags stand alone.
#[must_use]
pub fn parse_options(text: &str) -> Vec<Opt> {
    let lines: Vec<&str> = text.lines().collect();
    // Each option with the indent of the line that defined it. Wrapped prose
    // can start with a flag too (`-F, -d, or -l options are ...`); the real
    // entry sits further left, so the smaller indent wins.
    let mut out: Vec<(Opt, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if !t.starts_with('-') || t.starts_with("--  ") || t == "--" {
            continue;
        }
        let split = t.find("  ").or_else(|| t.find('\t'));
        let (flags, mut help) = match split {
            Some(at) => (&t[..at], t[at..].trim().to_owned()),
            None => (t, String::new()),
        };
        if help.is_empty() {
            lines
                .iter()
                .skip(i + 1)
                .map(|l| l.trim())
                .find(|l| !l.is_empty())
                .filter(|l| !l.starts_with('-'))
                .unwrap_or_default()
                .clone_into(&mut help);
        }
        let Some(flags) = flags_of(flags) else {
            continue;
        };
        let help = clip(&help);
        for flag in flags {
            match out.iter_mut().find(|(o, _)| o.flag == flag) {
                Some((o, old)) => {
                    if indent < *old {
                        o.help.clone_from(&help);
                        *old = indent;
                    }
                }
                None => out.push((
                    Opt {
                        flag,
                        help: help.clone(),
                    },
                    indent,
                )),
            }
        }
        if out.len() >= MAX_OPTIONS {
            break;
        }
    }
    out.into_iter().map(|(o, _)| o).collect()
}

/// Runs `man <page>` and returns its text; `None` when there is no page, no
/// `man`, or it takes longer than two seconds.
fn fetch(page: &str) -> Option<String> {
    if !valid_name(page) {
        return None;
    }
    let mut child = Command::new("man")
        .arg(page)
        .env("MANPAGER", "cat")
        .env("PAGER", "cat")
        .env("MANWIDTH", "100")
        .env("TERM", "dumb")
        .env_remove("MAN_KEEP_FORMATTING")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(MAX_MAN_BYTES).read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() < MAN_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if !status.is_some_and(|s| s.success()) {
        return None;
    }
    let bytes = rx.recv_timeout(READER_DRAIN_TIMEOUT).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn is_safe_for_help(cmd: &str) -> bool {
    valid_name(cmd) && !cmd.contains('/') && !UNSAFE_HELP_COMMANDS.contains(&cmd)
}

fn allows_subcommand_help(cmd: &str, sub: &str) -> bool {
    valid_name(sub)
        && !sub.contains('.')
        && (SUBCOMMAND_HELP_CLIS.contains(&cmd)
            || crate::subcmds::TABLE.iter().any(|(c, _)| *c == cmd))
}

fn resolve_on_path(cmd: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let cand = dir.join(cmd);
        if cand
            .metadata()
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        {
            return Some(cand);
        }
    }
    None
}

/// Runs `<cmd> [sub] --help` safely on `PATH` binaries with a 500 ms timeout
/// and returns parsed options from stdout (or stderr if stdout has none).
fn fetch_help_options(cmd: &str, sub: Option<&str>) -> Vec<Opt> {
    if !is_safe_for_help(cmd) {
        return Vec::new();
    }
    if let Some(s) = sub
        && !allows_subcommand_help(cmd, s)
    {
        return Vec::new();
    }
    let Some(bin) = resolve_on_path(cmd) else {
        return Vec::new();
    };
    let mut command = Command::new(bin);
    if let Some(s) = sub {
        command.arg(s);
    }
    command
        .arg("--help")
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("TERM", "dumb")
        .env("PAGER", "cat")
        .env("COLUMNS", "100")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let Ok(mut child) = command.spawn() else {
        return Vec::new();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let (tx_out, rx_out) = std::sync::mpsc::channel();
    let (tx_err, rx_err) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(MAX_HELP_BYTES).read_to_end(&mut bytes);
        let _ = tx_out.send(bytes);
    });
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.take(MAX_HELP_BYTES).read_to_end(&mut bytes);
        let _ = tx_err.send(bytes);
    });

    let started = Instant::now();
    let finished = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if started.elapsed() < HELP_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    if !finished {
        return Vec::new();
    }
    if let Ok(bytes) = rx_out.recv_timeout(READER_DRAIN_TIMEOUT) {
        let text = String::from_utf8_lossy(&bytes);
        let opts = parse_options(&clean(&text));
        if !opts.is_empty() {
            return opts;
        }
    }
    if let Ok(bytes) = rx_err.recv_timeout(READER_DRAIN_TIMEOUT) {
        let text = String::from_utf8_lossy(&bytes);
        return parse_options(&clean(&text));
    }
    Vec::new()
}

fn fetch_page_options(page: &str, cmd: &str, sub: Option<&str>) -> Vec<Opt> {
    if let Some(text) = fetch(page) {
        let opts = parse_options(&clean(&text));
        if !opts.is_empty() {
            return opts;
        }
    }
    fetch_help_options(cmd, sub)
}

/// The programs named in a command line: the first word of every pipeline
/// stage, with the next word as a possible subcommand.
#[must_use]
pub fn programs(line: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for seg in crate::exec::split_top_level(line) {
        for stage in seg.split('|') {
            let mut words = stage
                .split_whitespace()
                .skip_while(|w| w.contains('=') && !w.starts_with(['/', '.']));
            let Some(cmd) = words.next().filter(|w| valid_name(w)) else {
                continue;
            };
            let sub = words.next().filter(|w| valid_name(w)).map(str::to_owned);
            out.push((cmd.to_owned(), sub));
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone)]
struct CacheEntry {
    opts: Arc<Vec<Opt>>,
    ts: u64,
}

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<String, CacheEntry>,
    /// LRU order: front = least-recently used, back = most-recently used.
    order: VecDeque<String>,
    in_flight: HashSet<String>,
    cache_path: Option<PathBuf>,
    persist_scheduled: bool,
}

impl CacheInner {
    fn touch(&mut self, page: &str) {
        if self.order.back().is_some_and(|k| k == page) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|k| k == page) {
            self.order.remove(pos);
        }
        self.order.push_back(page.to_owned());
    }

    fn is_fresh(entry: &CacheEntry, now: u64) -> bool {
        now.saturating_sub(entry.ts) <= CACHE_TTL_SECS
    }

    fn get_fresh(&mut self, page: &str) -> Option<Arc<Vec<Opt>>> {
        let now = now_secs();
        let fresh = self
            .map
            .get(page)
            .filter(|e| Self::is_fresh(e, now))
            .map(|e| Arc::clone(&e.opts));
        if fresh.is_some() {
            self.touch(page);
            return fresh;
        }
        // Drop expired entry lazily.
        if self.map.remove(page).is_some()
            && let Some(pos) = self.order.iter().position(|k| k == page)
        {
            self.order.remove(pos);
        }
        None
    }

    fn insert_entry(&mut self, page: &str, opts: Arc<Vec<Opt>>, ts: u64) {
        if !self.map.contains_key(page) {
            while self.map.len() >= MAX_CACHE_ENTRIES {
                let Some(lru) = self.order.pop_front() else {
                    break;
                };
                self.map.remove(&lru);
            }
        }
        self.map.insert(page.to_owned(), CacheEntry { opts, ts });
        self.touch(page);
    }

    fn snapshot_json(&self) -> serde_json::Value {
        let now = now_secs();
        let mut entries = serde_json::Map::new();
        for (page, entry) in &self.map {
            if !Self::is_fresh(entry, now) {
                continue;
            }
            let opts: Vec<serde_json::Value> = entry
                .opts
                .iter()
                .map(|o| serde_json::json!([o.flag, o.help]))
                .collect();
            entries.insert(
                page.clone(),
                serde_json::json!({
                    "ts": entry.ts,
                    "opts": opts,
                }),
            );
        }
        serde_json::json!({
            "version": CACHE_VERSION,
            "entries": entries,
        })
    }

    fn load_from_disk(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        if val.get("version").and_then(serde_json::Value::as_u64) != Some(CACHE_VERSION) {
            return;
        }
        let Some(obj) = val.get("entries").and_then(serde_json::Value::as_object) else {
            return;
        };
        let now = now_secs();
        let mut loaded: Vec<(u64, String, Vec<Opt>)> = Vec::new();
        for (page, entry) in obj {
            if !valid_name(page) {
                continue;
            }
            let Some(ts) = entry.get("ts").and_then(serde_json::Value::as_u64) else {
                continue;
            };
            if now.saturating_sub(ts) > CACHE_TTL_SECS {
                continue;
            }
            let Some(arr) = entry.get("opts").and_then(serde_json::Value::as_array) else {
                continue;
            };
            let mut opts = Vec::with_capacity(arr.len().min(MAX_OPTIONS));
            for item in arr.iter().take(MAX_OPTIONS) {
                if let Some(pair) = item.as_array()
                    && let (Some(flag), Some(help)) = (
                        pair.first().and_then(serde_json::Value::as_str),
                        pair.get(1).and_then(serde_json::Value::as_str),
                    )
                {
                    opts.push(Opt {
                        flag: flag.to_owned(),
                        help: help.to_owned(),
                    });
                }
            }
            loaded.push((ts, page.clone(), opts));
        }
        // Insert oldest first so newest entries sit at the MRU end.
        loaded.sort_by_key(|(ts, _, _)| *ts);
        for (ts, page, opts) in loaded {
            self.insert_entry(&page, Arc::new(opts), ts);
        }
    }
}

#[derive(Debug, Default)]
struct Shared {
    inner: Mutex<CacheInner>,
    ready: Condvar,
}

struct FlightGuard {
    cache: ManCache,
    page: String,
}

impl FlightGuard {
    fn new(cache: ManCache, page: String) -> Self {
        Self { cache, page }
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.cache.0.inner.lock() {
            inner.in_flight.remove(&self.page);
        }
        self.cache.0.ready.notify_all();
    }
}

fn write_atomic_json(path: &Path, payload: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent) else {
        return;
    };
    if tmp.write_all(payload).is_ok() && tmp.flush().is_ok() {
        let _ = tmp.persist(path);
    }
}

/// Parsed options per man page / `--help` command, shared between the prompt
/// and background lookups with LRU eviction and optional disk persistence.
#[derive(Debug, Clone, Default)]
pub struct ManCache(Arc<Shared>);

impl ManCache {
    /// Creates an in-memory option cache with no disk backing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an option cache backed by `<dir>/man-cache.json` (7-day TTL),
    /// loading any fresh cached entries immediately.
    #[must_use]
    pub fn with_cache_dir(dir: impl Into<PathBuf>) -> Self {
        let path = dir.into().join(CACHE_FILE);
        let mut inner = CacheInner {
            cache_path: Some(path.clone()),
            ..CacheInner::default()
        };
        inner.load_from_disk(&path);
        Self(Arc::new(Shared {
            inner: Mutex::new(inner),
            ready: Condvar::new(),
        }))
    }

    /// The cached options of `page`, if present and within TTL (updates LRU).
    #[must_use]
    pub fn get(&self, page: &str) -> Option<Arc<Vec<Opt>>> {
        self.0.inner.lock().ok()?.get_fresh(page)
    }

    /// Cached options for `cmd` (or its subcommand page `cmd-sub`) without
    /// spawning any subprocess.
    #[must_use]
    pub fn get_cached(&self, cmd: &str, sub: Option<&str>) -> Option<Arc<Vec<Opt>>> {
        if let Some(sub) = sub.filter(|s| valid_name(s))
            && let Some(opts) = self.get(&format!("{cmd}-{sub}"))
            && !opts.is_empty()
        {
            return Some(opts);
        }
        self.get(cmd)
    }

    fn schedule_persist(&self) {
        let should_spawn = {
            let Ok(mut inner) = self.0.inner.lock() else {
                return;
            };
            if inner.cache_path.is_none() || inner.persist_scheduled {
                false
            } else {
                inner.persist_scheduled = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let cache = self.clone();
        std::thread::spawn(move || {
            // Brief coalesce window so bursts of prefetch inserts share one write.
            std::thread::sleep(Duration::from_millis(50));
            cache.flush_cache();
        });
    }

    /// Atomically writes the current cache snapshot to `man-cache.json` if a
    /// cache directory was configured.
    pub fn flush_cache(&self) {
        let (path, payload) = {
            let Ok(mut inner) = self.0.inner.lock() else {
                return;
            };
            inner.persist_scheduled = false;
            let Some(path) = inner.cache_path.clone() else {
                return;
            };
            let Ok(bytes) = serde_json::to_vec(&inner.snapshot_json()) else {
                return;
            };
            (path, bytes)
        };
        write_atomic_json(&path, &payload);
    }

    /// Stores options for `page`, evicting the least-recently-used entry if full.
    pub fn insert(&self, page: &str, opts: Vec<Opt>) -> Arc<Vec<Opt>> {
        let opts = Arc::new(opts);
        let should_persist = if let Ok(mut inner) = self.0.inner.lock() {
            inner.insert_entry(page, Arc::clone(&opts), now_secs());
            inner.cache_path.is_some()
        } else {
            false
        };
        if should_persist {
            self.schedule_persist();
        }
        opts
    }

    fn claim(&self, page: &str) -> bool {
        let Ok(mut inner) = self.0.inner.lock() else {
            return false;
        };
        if inner.get_fresh(page).is_some() || inner.in_flight.contains(page) {
            return false;
        }
        inner.in_flight.insert(page.to_owned());
        true
    }

    /// Starts a background lookup for `page` unless it is already cached or in-flight.
    fn ensure_fetch(&self, page: &str, cmd: &str, sub: Option<&str>) {
        if !self.claim(page) {
            return;
        }
        let cache = self.clone();
        let page = page.to_owned();
        let cmd = cmd.to_owned();
        let sub = sub.map(str::to_owned);
        std::thread::spawn(move || {
            let _guard = FlightGuard::new(cache.clone(), page.clone());
            let opts = fetch_page_options(&page, &cmd, sub.as_deref());
            let _ = cache.insert(&page, opts);
        });
    }

    /// Waits up to `deadline` for `page` to finish fetching (if in-flight) and
    /// returns the cached options if ready.
    fn load_page_until(
        &self,
        page: &str,
        cmd: &str,
        sub: Option<&str>,
        deadline: Instant,
    ) -> Option<Arc<Vec<Opt>>> {
        if let Some(hit) = self.get(page) {
            return Some(hit);
        }
        self.ensure_fetch(page, cmd, sub);

        let Ok(mut inner) = self.0.inner.lock() else {
            return None;
        };
        loop {
            if let Some(hit) = inner.get_fresh(page) {
                return Some(hit);
            }
            if !inner.in_flight.contains(page) {
                return None;
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            if rem.is_zero() {
                return None;
            }
            let Ok((guard, wait_res)) = self.0.ready.wait_timeout(inner, rem) else {
                return None;
            };
            inner = guard;
            if wait_res.timed_out() {
                return inner.get_fresh(page);
            }
        }
    }

    /// Options for `cmd`, or for its subcommand page (`cmd-sub`) when that
    /// exists. Deduplicates with any in-flight `prefetch` and caps synchronous
    /// waiting at 350 ms (letting background lookups finish for the next Tab).
    #[must_use]
    pub fn load(&self, cmd: &str, sub: Option<&str>) -> Arc<Vec<Opt>> {
        if !valid_name(cmd) {
            return Arc::new(Vec::new());
        }
        if let Some(hit) = self.get_cached(cmd, sub)
            && (!hit.is_empty() || sub.is_none())
        {
            return hit;
        }
        let deadline = Instant::now() + SYNC_LOAD_TIMEOUT;
        if let Some(s) = sub.filter(|s| valid_name(s)) {
            let sub_page = format!("{cmd}-{s}");
            if let Some(opts) = self.load_page_until(&sub_page, cmd, Some(s), deadline)
                && !opts.is_empty()
            {
                return opts;
            }
        }
        self.load_page_until(cmd, cmd, None, deadline)
            .unwrap_or_else(|| Arc::new(Vec::new()))
    }

    /// Looks up the programs of `line` in the background (deduplicated via `in_flight`).
    pub fn prefetch(&self, line: &str) {
        for (cmd, sub) in programs(line) {
            let valid_sub = sub.filter(|s| valid_name(s));
            let sub_page = valid_sub.as_deref().map(|s| format!("{cmd}-{s}"));
            if let Some(p) = &sub_page
                && self.get(p).is_some_and(|opts| !opts.is_empty())
            {
                continue;
            }
            let need_sub = sub_page.as_deref().is_some_and(|p| self.claim(p));
            let need_cmd = self.claim(&cmd);
            if !need_sub && !need_cmd {
                continue;
            }
            let cache = self.clone();
            let work = move || {
                let _g_sub = sub_page
                    .as_deref()
                    .filter(|_| need_sub)
                    .map(|p| FlightGuard::new(cache.clone(), p.to_owned()));
                let _g_cmd = need_cmd.then(|| FlightGuard::new(cache.clone(), cmd.clone()));
                if need_sub && let Some(p) = sub_page.as_deref() {
                    let opts = fetch_page_options(p, &cmd, valid_sub.as_deref());
                    let stored = cache.insert(p, opts);
                    if !stored.is_empty() {
                        return;
                    }
                }
                if need_cmd {
                    let opts = fetch_page_options(&cmd, &cmd, None);
                    let _ = cache.insert(&cmd, opts);
                }
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(work);
            } else {
                std::thread::spawn(work);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GNU: &str = "\
TAR(1)

OPTIONS
       -c, --create
              create a new archive

       -x, --extract, --get
              extract files from an archive

       -f, --file=ARCHIVE
              use archive file or device ARCHIVE

       --color[=WHEN]  Colorize the output. More text here.

       -C DIR, --directory=DIR  change to directory DIR
";

    const BSD: &str = "\
     -a      Include hidden entries.
     -l      Long format, one entry per line.
     -h      Use unit suffixes.  Always combined with -l.
";

    const CLAP_HELP: &str = "\
Usage: rg [OPTIONS] PATTERN [PATH ...]

Options:
  -i, --ignore-case
          Case insensitive search.
  -g, --glob <GLOB>          Include or exclude files and directories
  -t, --type <TYPE>...       Only search files matching TYPE
  -n, --namespace string     Namespace scope for request
      --hidden               Search hidden files and directories
";

    #[test]
    fn parses_gnu_style_pages() {
        let o = parse_options(GNU);
        let flags: Vec<&str> = o.iter().map(|o| o.flag.as_str()).collect();
        assert_eq!(
            flags,
            [
                "-c",
                "--create",
                "-x",
                "--extract",
                "--get",
                "-f",
                "--file",
                "--color",
                "-C",
                "--directory"
            ]
        );
        let get = |f: &str| o.iter().find(|o| o.flag == f).map(|o| o.help.as_str());
        assert_eq!(get("--create"), Some("create a new archive"));
        assert_eq!(get("-f"), Some("use archive file or device ARCHIVE"));
        assert_eq!(get("--color"), Some("Colorize the output"));
        assert_eq!(get("-C"), Some("change to directory DIR"));
    }

    #[test]
    fn parses_clap_and_cobra_help_output() {
        let o = parse_options(CLAP_HELP);
        let get = |f: &str| o.iter().find(|o| o.flag == f).map(|o| o.help.as_str());
        assert_eq!(get("-i"), Some("Case insensitive search"));
        assert_eq!(get("--ignore-case"), Some("Case insensitive search"));
        assert_eq!(get("-g"), Some("Include or exclude files and directories"));
        assert_eq!(
            get("--glob"),
            Some("Include or exclude files and directories")
        );
        assert_eq!(get("-t"), Some("Only search files matching TYPE"));
        assert_eq!(get("--type"), Some("Only search files matching TYPE"));
        assert_eq!(get("--namespace"), Some("Namespace scope for request"));
        assert_eq!(get("--hidden"), Some("Search hidden files and directories"));
    }

    #[test]
    fn parses_bsd_style_pages() {
        let o = parse_options(BSD);
        assert_eq!(
            o,
            [
                Opt {
                    flag: "-a".into(),
                    help: "Include hidden entries".into()
                },
                Opt {
                    flag: "-l".into(),
                    help: "Long format, one entry per line".into()
                },
                Opt {
                    flag: "-h".into(),
                    help: "Use unit suffixes".into()
                },
            ]
        );
    }

    #[test]
    fn ignores_noise_and_duplicates() {
        let text = "  -- end of options\n  --\n  - alone\n  -v  verbose\n  -v  again\n  -?  help\n";
        let o = parse_options(text);
        assert_eq!(
            o,
            [Opt {
                flag: "-v".into(),
                help: "verbose".into()
            }]
        );
    }

    /// Found with the real `man ls`: a wrapped line that starts with flags is
    /// prose, not an option entry.
    #[test]
    fn wrapped_prose_does_not_pose_as_an_option() {
        let text = "     -H      Symbolic links are followed.  This is assumed if none of the\n             -F, -d, or -l options are specified.\n\n     -l      List files in the long format.\n";
        let o = parse_options(text);
        let help = |f: &str| o.iter().find(|o| o.flag == f).map(|o| o.help.as_str());
        assert_eq!(help("-l"), Some("List files in the long format"));
        assert_eq!(help("-H"), Some("Symbolic links are followed"));
        assert!(help("-F").is_none() && help("-d").is_none());
    }

    #[test]
    fn cleans_overstrikes_and_escapes() {
        assert_eq!(
            clean("N\u{8}NA\u{8}AM\u{8}ME\u{8}E \u{1b}[1mbold\u{1b}[0m\r\n"),
            "NAME bold\n"
        );
        assert_eq!(
            clean("\u{1b}]0;title\u{7}ok\u{1b}]8;;https://x\u{1b}\\end"),
            "okend"
        );
    }

    #[test]
    fn odd_man_output_does_not_panic() {
        assert_eq!(clean("\u{8}\u{8}a\u{1b}"), "a");
        assert_eq!(clean("é\u{8}éx\u{1b}["), "éx");
        let text = "\u{a0}\u{a0}-é  accent\n\u{2003}-a\u{3000}\u{3000}ideographic\n  --日本\n  -\n  -x\t\ttab ü\n";
        let o = parse_options(text);
        assert!(
            o.iter().any(|o| o.flag == "-x" && o.help == "tab ü"),
            "{o:?}"
        );
        let long = format!("  -v  {}\n", "é".repeat(5_000));
        let o = parse_options(&long);
        assert_eq!(o[0].help.chars().count(), MAX_HELP);
    }

    #[test]
    fn page_names_and_help_safety_are_validated() {
        for ok in ["ls", "git-commit", "g++", "python3.12"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-k", "a b", "../x", "a;b", "$(x)", "a/b"] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(fetch("../../etc/passwd").is_none());
        assert!(!is_safe_for_help("rm"));
        assert!(!is_safe_for_help("sudo"));
        assert!(!is_safe_for_help("cd"));
        assert!(is_safe_for_help("rg"));
        assert!(is_safe_for_help("kubectl"));
    }

    #[test]
    fn finds_programs_in_a_line() {
        assert_eq!(
            programs("FOO=1 git commit -m x | grep a; ls"),
            [
                ("git".to_owned(), Some("commit".to_owned())),
                ("grep".to_owned(), Some("a".to_owned())),
                ("ls".to_owned(), None),
            ]
        );
        assert!(programs("./run.sh").is_empty(), "paths are not man pages");
    }

    /// Runs against the real `man` of this machine. It does nothing where
    /// there is no man page for `ls`.
    #[test]
    fn reads_a_real_man_page() {
        let Some(text) = fetch("ls") else {
            eprintln!("skipped: no man page for ls on this machine");
            return;
        };
        let opts = parse_options(&clean(&text));
        let flags: Vec<&str> = opts.iter().map(|o| o.flag.as_str()).collect();
        assert!(flags.contains(&"-l") && flags.contains(&"-a"), "{flags:?}");
        assert!(opts.iter().any(|o| o.flag == "-l" && !o.help.is_empty()));
        assert!(flags.iter().all(|f| f.starts_with('-')), "{flags:?}");
    }

    #[test]
    fn cache_prefers_the_subcommand_page() {
        let c = ManCache::new();
        c.insert(
            "git",
            vec![Opt {
                flag: "--version".into(),
                help: String::new(),
            }],
        );
        c.insert(
            "git-commit",
            vec![Opt {
                flag: "--amend".into(),
                help: String::new(),
            }],
        );
        assert_eq!(c.load("git", Some("commit"))[0].flag, "--amend");
        assert_eq!(c.load("git", None)[0].flag, "--version");
        // An unknown subcommand page is cached as empty; the main page is used.
        c.insert("git-nosuch", Vec::new());
        assert_eq!(c.load("git", Some("nosuch"))[0].flag, "--version");
    }

    #[test]
    fn cache_evicts_past_limit_using_lru() {
        let c = ManCache::new();
        for i in 0..MAX_CACHE_ENTRIES {
            c.insert(&format!("p{i}"), Vec::new());
        }
        // Touch p0 so p1 becomes the least-recently-used entry.
        assert!(c.get("p0").is_some());
        c.insert("p_new", Vec::new());
        assert!(
            c.get("p0").is_some(),
            "recently read entry must stay cached"
        );
        assert!(
            c.get("p1").is_none(),
            "least-recently-used entry must evict"
        );
        assert!(c.get("p_new").is_some());
    }

    #[test]
    fn disk_cache_persists_and_expires_after_ttl() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let c = ManCache::with_cache_dir(dir.path());
        c.insert(
            "rg",
            vec![Opt {
                flag: "--hidden".into(),
                help: "Search hidden files".into(),
            }],
        );
        c.flush_cache();

        let reloaded = ManCache::with_cache_dir(dir.path());
        let hit = reloaded.get("rg").expect("reloaded from man-cache.json");
        assert_eq!(hit[0].flag, "--hidden");
        assert_eq!(hit[0].help, "Search hidden files");

        // Write an expired entry (> 7 days old) and verify it is discarded on load.
        let expired_ts = now_secs().saturating_sub(CACHE_TTL_SECS + 60);
        let stale = serde_json::json!({
            "version": CACHE_VERSION,
            "entries": {
                "oldcmd": { "ts": expired_ts, "opts": [["-x", "old"]] },
                "freshcmd": { "ts": now_secs(), "opts": [["-v", "fresh"]] }
            }
        });
        std::fs::write(dir.path().join(CACHE_FILE), serde_json::to_vec(&stale)?)?;
        let c2 = ManCache::with_cache_dir(dir.path());
        assert!(c2.get("oldcmd").is_none());
        assert_eq!(c2.get("freshcmd").expect("fresh entry")[0].flag, "-v");
        Ok(())
    }

    #[test]
    fn load_deduplicates_in_flight_and_respects_sync_cap() {
        let c = ManCache::new();
        // Simulate an in-flight prefetch that takes longer than SYNC_LOAD_TIMEOUT.
        assert!(c.claim("slowcmd"));
        let c2 = c.clone();
        let handle = std::thread::spawn(move || {
            let _g = FlightGuard::new(c2.clone(), "slowcmd".to_owned());
            std::thread::sleep(Duration::from_millis(500));
            let _ = c2.insert(
                "slowcmd",
                vec![Opt {
                    flag: "--fast".into(),
                    help: "cached for next tab".into(),
                }],
            );
        });

        let started = Instant::now();
        let res = c.load("slowcmd", None);
        let elapsed = started.elapsed();
        assert!(res.is_empty(), "should time out without blocking forever");
        assert!(
            elapsed >= Duration::from_millis(300) && elapsed < Duration::from_millis(480),
            "sync load waited {elapsed:?}"
        );

        let _ = handle.join();
        let cached = c.load("slowcmd", None);
        assert_eq!(cached[0].flag, "--fast");
    }
}
