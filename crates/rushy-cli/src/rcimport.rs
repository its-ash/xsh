//! Imports environment and aliases from `~/.zshrc` / `~/.zprofile` or
//! `~/.bashrc` / `~/.bash_profile`.
//!
//! The login shell runs its startup files once; the non-secret result is cached
//! in the data directory under a SHA-256 of the rc files. A changed checksum
//! re-runs it.

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::App;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);
const MIN_TIMEOUT_SECS: u64 = 1;
const MAX_TIMEOUT_SECS: u64 = 60;
const SEP: &str = "\u{1}XSH-ALIASES\u{1}";
const CACHE: &str = "rc-cache.json";
const CACHE_VERSION: &str = "v2";

const SKIP: &[&str] = &[
    "_",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "SHELL",
    "HISTFILE",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "RPS1",
    "PROMPT",
    "RPROMPT",
    "TERM",
    "COLUMNS",
    "LINES",
    "ZSH_VERSION",
    "BASH_VERSION",
    "TMUX",
    "TMUX_PANE",
    "ITERM_SESSION_ID",
    "TERM_SESSION_ID",
    "XSH_RC_IMPORT",
];

/// Non-secret environment variable names that contain words like `AUTH` or `KEY`.
const SAFE_ENV_KEYS: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_TTY",
    "KEYTIMEOUT",
    "KEYMAP",
    "LESSKEY",
    "XAUTHORITY",
];

/// Substrings indicating an environment variable key likely holds a secret.
const SECRET_KEY_PARTS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASS",
    "AUTH",
    "CREDENTIAL",
    "PRIVATE",
    "COOKIE",
    "BEARER",
    "DATABASE_URL",
    "DB_URL",
    "REDIS_URL",
    "MONGO_URL",
    "CONNECTION_STRING",
    "PGPASSWORD",
    "MYSQL_PWD",
    "_DSN",
];

/// Returns `true` if `key`/`value` appears to contain a secret that must never
/// be persisted in plaintext on disk.
#[must_use]
pub fn is_sensitive_env(key: &str, value: &str) -> bool {
    if rushy_ai::redact_secrets(value) != value {
        return true;
    }
    if SAFE_ENV_KEYS
        .iter()
        .any(|safe| key.eq_ignore_ascii_case(safe))
    {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    SECRET_KEY_PARTS.iter().any(|part| upper.contains(part))
}

/// Filters out secret env vars before persisting to `rc-cache.json`.
fn filter_cacheable_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, v)| !is_sensitive_env(k, v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Filters out aliases whose body matches secret redaction before persisting.
fn filter_cacheable_aliases(aliases: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter(|(_, v)| rushy_ai::redact_secrets(v) == **v)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Merges `imported` `PATH` segments with `current`, preserving subshell/venv
/// entries unique to `current` first and then applying `imported` order without
/// duplicates.
#[must_use]
pub fn merge_path(current: Option<&str>, imported: &str) -> String {
    let imp_parts: Vec<&str> = imported.split(':').filter(|s| !s.is_empty()).collect();
    let imp_set: HashSet<&str> = imp_parts.iter().copied().collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut merged: Vec<&str> = Vec::new();

    if let Some(cur) = current {
        for seg in cur.split(':').filter(|s| !s.is_empty()) {
            if !imp_set.contains(seg) && seen.insert(seg) {
                merged.push(seg);
            }
        }
    }
    for seg in imp_parts {
        if seen.insert(seg) {
            merged.push(seg);
        }
    }
    merged.join(":")
}

fn zsh_rc_files(home: &Path, zdotdir: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let dir = zdotdir
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.to_path_buf(), PathBuf::from);
    vec![
        dir.join(".zshenv"),
        dir.join(".zprofile"),
        dir.join(".zshrc"),
    ]
}

fn bash_rc_files(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".bash_profile"),
        home.join(".bash_login"),
        home.join(".profile"),
        home.join(".bashrc"),
    ]
}

/// Returns the shell name and the rc/profile files it reads.
fn target(mode: &str) -> Option<(&'static str, Vec<PathBuf>)> {
    let home = PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?);
    let shell = match mode {
        "off" | "none" => return None,
        "zsh" | "bash" => mode.to_owned(),
        _ => std::env::var("SHELL")
            .ok()
            .and_then(|s| {
                Path::new(&s)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_default(),
    };
    let zdot = std::env::var_os("ZDOTDIR");
    match shell.as_str() {
        "zsh" => Some(("zsh", zsh_rc_files(&home, zdot.as_deref()))),
        "bash" => Some(("bash", bash_rc_files(&home))),
        _ => {
            // When `$SHELL` is `xsh` (e.g. VS Code profile or login shell),
            // fall back to whichever macOS shell rc files exist in `$HOME`.
            let zsh = zsh_rc_files(&home, zdot.as_deref());
            if zsh.iter().any(|p| p.is_file()) {
                return Some(("zsh", zsh));
            }
            let bash = bash_rc_files(&home);
            if bash.iter().any(|p| p.is_file()) {
                return Some(("bash", bash));
            }
            None
        }
    }
}

/// SHA-256 of the cache version, shell name, and each rc/profile file's
/// contents; `None` if none of the files exist.
fn checksum(shell: &str, files: &[PathBuf]) -> Option<String> {
    let mut h = Sha256::new();
    h.update(CACHE_VERSION);
    h.update([0]);
    h.update(shell);
    let mut any = false;
    for f in files {
        h.update(f.to_string_lossy().as_bytes());
        h.update([0]);
        if let Ok(b) = std::fs::read(f) {
            any = true;
            h.update(&b);
        }
        h.update([0]);
    }
    any.then(|| format!("{:x}", h.finalize()))
}

fn decode_hex_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    max_digits: usize,
) -> Option<u32> {
    let mut val = 0u32;
    let mut count = 0usize;
    while count < max_digits {
        let Some(&ch) = chars.peek() else { break };
        let Some(d) = ch.to_digit(16) else { break };
        chars.next();
        val = (val << 4) | d;
        count += 1;
    }
    (count > 0).then_some(val)
}

fn push_ansi_c_escape(out: &mut String, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(esc) = chars.next() else {
        out.push('\\');
        return;
    };
    match esc {
        'a' => out.push('\x07'),
        'b' => out.push('\x08'),
        'e' | 'E' => out.push('\x1b'),
        'f' => out.push('\x0c'),
        'n' => out.push('\n'),
        'r' => out.push('\r'),
        't' => out.push('\t'),
        'v' => out.push('\x0b'),
        '\\' | '\'' | '"' | '?' => out.push(esc),
        'x' => {
            if let Some(v) = decode_hex_escape(chars, 2)
                && let Some(c) = char::from_u32(v)
            {
                out.push(c);
            }
        }
        'u' => {
            if let Some(v) = decode_hex_escape(chars, 4)
                && let Some(c) = char::from_u32(v)
            {
                out.push(c);
            }
        }
        'U' => {
            if let Some(v) = decode_hex_escape(chars, 8)
                && let Some(c) = char::from_u32(v)
            {
                out.push(c);
            }
        }
        'c' => {
            if let Some(ctrl) = chars.next() {
                let b = (ctrl as u32) & 0x1f;
                if let Some(c) = char::from_u32(b) {
                    out.push(c);
                }
            }
        }
        '0'..='7' => {
            let mut val = esc.to_digit(8).unwrap_or(0);
            for _ in 0..2 {
                if let Some(&next) = chars.peek()
                    && let Some(d) = next.to_digit(8)
                {
                    chars.next();
                    val = (val << 3) | d;
                } else {
                    break;
                }
            }
            if let Some(c) = char::from_u32(val & 0xff) {
                out.push(c);
            }
        }
        other => {
            out.push('\\');
            out.push(other);
        }
    }
}

/// Parses shell `alias` output, supporting single quotes, double quotes
/// (with `\"`, `\\`, `\$`, `` \` `` escapes), `$'...'` ANSI-C quoting,
/// concatenated quote segments (`'it'\''s'`), and multi-line alias bodies.
fn parse_aliases(text: &str) -> BTreeMap<String, String> {
    let mut aliases = BTreeMap::new();
    let mut chars = text.chars().peekable();

    while chars.peek().is_some() {
        // Skip empty lines and leading horizontal whitespace.
        while matches!(chars.peek(), Some('\n' | '\r' | ' ' | '\t')) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        // Read alias name (possibly prefixed with `alias `) up to `=` or `\n`.
        let mut raw_name = String::new();
        let mut saw_eq = false;
        while let Some(&c) = chars.peek() {
            chars.next();
            if c == '=' {
                saw_eq = true;
                break;
            }
            if c == '\n' {
                break;
            }
            raw_name.push(c);
        }
        if !saw_eq {
            continue;
        }

        let name = unquote_word(raw_name.strip_prefix("alias ").unwrap_or(&raw_name).trim());
        let val = read_shell_value(&mut chars);

        if !name.is_empty() && !name.contains(char::is_whitespace) {
            aliases.insert(name, val);
        }
    }
    aliases
}

/// Reads one shell-quoted alias value up to the terminating unquoted newline.
fn read_shell_value(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.peek() {
        match c {
            '\n' => {
                chars.next();
                break;
            }
            '\r' => {
                chars.next();
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    break;
                }
                out.push('\r');
            }
            '\'' => {
                chars.next();
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                    out.push(ch);
                }
            }
            '$' => {
                chars.next();
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\'' {
                            break;
                        }
                        if ch == '\\' {
                            push_ansi_c_escape(&mut out, chars);
                        } else {
                            out.push(ch);
                        }
                    }
                } else {
                    out.push('$');
                }
            }
            '"' => {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '"' {
                        break;
                    }
                    if ch == '\\' {
                        match chars.next() {
                            Some(esc @ ('"' | '\\' | '$' | '`')) => out.push(esc),
                            Some('\n') => {}
                            Some(other) => {
                                out.push('\\');
                                out.push(other);
                            }
                            None => out.push('\\'),
                        }
                    } else {
                        out.push(ch);
                    }
                }
            }
            '\\' => {
                chars.next();
                match chars.next() {
                    Some('\n') => {}
                    Some(esc) => out.push(esc),
                    None => out.push('\\'),
                }
            }
            _ => {
                chars.next();
                out.push(c);
            }
        }
    }
    out
}

fn unquote_word(word: &str) -> String {
    let mut chars = word.chars().peekable();
    read_shell_value(&mut chars)
}

/// Whether `k` is a valid variable name.
fn is_name(k: &str) -> bool {
    k.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The first `NAME=value` entry of `env -0`, without the text that the rc
/// file printed in front of it.
fn skip_banner(first: &str) -> &str {
    let starts_entry = |s: &str| s.split_once('=').is_some_and(|(k, _)| is_name(k));
    if starts_entry(first) {
        return first;
    }
    first
        .match_indices('\n')
        .map(|(i, _)| &first[i + 1..])
        .find(|s| starts_entry(s))
        .unwrap_or(first)
}

fn parse(out: &[u8]) -> Option<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    let text = String::from_utf8_lossy(out);
    let (env_part, alias_part) = text.split_once(SEP)?;
    let env = env_part
        .split('\0')
        .enumerate()
        .map(|(i, kv)| if i == 0 { skip_banner(kv) } else { kv })
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| is_name(k) && !SKIP.contains(k))
        .filter(|(k, v)| *k == "PATH" || std::env::var(k).ok().as_deref() != Some(*v))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let aliases = parse_aliases(alias_part);
    Some((env, aliases))
}

fn resolve_timeout(app: &App) -> Duration {
    let raw = app
        .shell
        .state()
        .var("XSH_RC_IMPORT_TIMEOUT")
        .or_else(|| app.shell.state().var("XSH_RC_IMPORT_TIMEOUT_SECS"))
        .map(str::to_owned)
        .or_else(|| std::env::var("XSH_RC_IMPORT_TIMEOUT").ok())
        .or_else(|| std::env::var("XSH_RC_IMPORT_TIMEOUT_SECS").ok());
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_TIMEOUT, |secs| {
            Duration::from_secs(secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
        })
}

async fn capture(shell: &str, timeout: Duration) -> Option<Vec<u8>> {
    let script = format!("env -0; printf '%s' '{SEP}'; alias");
    let mut cmd = tokio::process::Command::new(shell);
    cmd.args(["-l", "-i", "-c", &script])
        .env("XSH_RC_IMPORT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn to_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn save_cache(
    data_dir: &Path,
    path: &Path,
    sum: &str,
    shell: &str,
    env: &BTreeMap<String, String>,
    aliases: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let safe_env = filter_cacheable_env(env);
    let safe_aliases = filter_cacheable_aliases(aliases);
    let doc = json!({
        "version": CACHE_VERSION,
        "sha256": sum,
        "shell": shell,
        "env": safe_env,
        "aliases": safe_aliases,
    });
    std::fs::create_dir_all(data_dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(data_dir)?;
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    tmp.write_all(doc.to_string().as_bytes())?;
    tmp.persist(path).map(|_| ()).map_err(|e| e.error)
}

/// Loads env and aliases from the cache, or runs the login shell rc/profile
/// files when their checksum changed.
pub async fn import(app: &mut App) {
    let timeout = resolve_timeout(app);
    import_with_timeout(app, timeout).await;
}

/// Same as [`import`], using an explicit subprocess `timeout`.
pub async fn import_with_timeout(app: &mut App, timeout: Duration) {
    if std::env::var_os("XSH_RC_IMPORT").is_some() {
        return;
    }
    let Some((shell, files)) = target(&app.cfg.shell.import_rc) else {
        return;
    };
    let Some(sum) = checksum(shell, &files) else {
        return;
    };
    let path = app.paths.data_dir().join(CACHE);
    let cached = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(|v| {
            v["version"].as_str() == Some(CACHE_VERSION)
                && v["sha256"].as_str() == Some(sum.as_str())
        });
    let (env, aliases) = if let Some(v) = cached {
        (to_map(&v["env"]), to_map(&v["aliases"]))
    } else {
        let Some((env, aliases)) = capture(shell, timeout).await.as_deref().and_then(parse) else {
            eprintln!("xsh: could not import ~/.{shell}rc");
            return;
        };
        if let Err(e) = save_cache(app.paths.data_dir(), &path, &sum, shell, &env, &aliases) {
            eprintln!("xsh: {}: {e}", path.display());
        }
        (env, aliases)
    };
    let s = app.shell.state_mut();
    for (k, v) in &env {
        if k == "PATH" {
            let merged = merge_path(s.var("PATH"), v);
            s.set_env("PATH", merged);
        } else {
            s.set_env(k, v);
        }
    }
    for (k, v) in &aliases {
        s.set_alias(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_and_both_alias_styles() {
        let out = format!(
            "XSH_T_A=1\0PWD=/x\0ZSH_VERSION=5.9\0TMUX=/tmp/t\0SHELL=/bin/zsh\0HISTFILE=/h\0PATH=/opt/homebrew/bin:/usr/bin\0{SEP}\
             alias ll='ls -l'\ngs='git status'\nq='it'\\''s'\n"
        );
        let (env, al) = parse(out.as_bytes()).unwrap_or_default();
        assert_eq!(env.get("XSH_T_A").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        for skipped in ["PWD", "ZSH_VERSION", "TMUX", "SHELL", "HISTFILE"] {
            assert!(!env.contains_key(skipped), "{skipped} must be skipped");
        }
        assert_eq!(al.get("ll").map(String::as_str), Some("ls -l"));
        assert_eq!(al.get("gs").map(String::as_str), Some("git status"));
        assert_eq!(al.get("q").map(String::as_str), Some("it's"));
    }

    #[test]
    fn parses_multiline_and_ansi_c_and_double_quoted_aliases() {
        let raw = concat!(
            "alias multi='echo line1\necho line2'\n",
            "ansic=$'hello\\tworld\\n\\x21'\n",
            "dbl=\"a\\\"b\\\\c\\$HOME\"\n",
            "mix='it'\\''s'$'\\n''done'\n",
        );
        let al = parse_aliases(raw);
        assert_eq!(
            al.get("multi").map(String::as_str),
            Some("echo line1\necho line2")
        );
        assert_eq!(al.get("ansic").map(String::as_str), Some("hello\tworld\n!"));
        assert_eq!(al.get("dbl").map(String::as_str), Some("a\"b\\c$HOME"));
        assert_eq!(al.get("mix").map(String::as_str), Some("it's\ndone"));
    }

    #[test]
    fn filters_sensitive_env_vars_and_keeps_safe_ones() {
        assert!(is_sensitive_env("OPENAI_API_KEY", "plain"));
        assert!(is_sensitive_env("GITHUB_TOKEN", "plain"));
        assert!(is_sensitive_env("AWS_SECRET_ACCESS_KEY", "plain"));
        assert!(is_sensitive_env("DB_PASSWORD", "plain"));
        assert!(is_sensitive_env("DATABASE_URL", "postgres://localhost/db"));
        assert!(is_sensitive_env(
            "INNOCENT_VAR",
            "https://user:supersecret@example.com/db"
        ));
        assert!(is_sensitive_env(
            "INNOCENT_VAR",
            "ghp_1234567890abcdefghijklmnopqrstuvwxyz"
        ));

        assert!(!is_sensitive_env(
            "SSH_AUTH_SOCK",
            "/private/tmp/com.apple.launchd.abc/Listeners"
        ));
        assert!(!is_sensitive_env("GPG_TTY", "/dev/ttys001"));
        assert!(!is_sensitive_env("PATH", "/opt/homebrew/bin:/usr/bin"));
        assert!(!is_sensitive_env("EDITOR", "nvim"));
    }

    #[test]
    fn merges_path_preserving_venv_and_homebrew_precedence() {
        assert_eq!(
            merge_path(
                Some("/usr/bin:/bin"),
                "/opt/homebrew/bin:/Users/me/.cargo/bin:/usr/bin:/bin"
            ),
            "/opt/homebrew/bin:/Users/me/.cargo/bin:/usr/bin:/bin"
        );
        assert_eq!(
            merge_path(
                Some("/proj/.venv/bin:/opt/homebrew/bin:/usr/bin"),
                "/opt/homebrew/bin:/Users/me/.cargo/bin:/usr/bin:/bin"
            ),
            "/proj/.venv/bin:/opt/homebrew/bin:/Users/me/.cargo/bin:/usr/bin:/bin"
        );
    }

    /// An rc file that prints a banner must not turn it into a variable name.
    #[test]
    fn output_of_the_rc_file_is_not_a_variable() {
        let mut out = b"Welcome \xff \xc3\xa9 = x\nmore text\nXSH_T_B=2\0".to_vec();
        out.extend_from_slice(b"1BAD=x\0=y\0A B=z\0");
        out.extend_from_slice(SEP.as_bytes());
        let (env, _) = parse(&out).unwrap_or_default();
        assert_eq!(env.get("XSH_T_B").map(String::as_str), Some("2"));
        assert_eq!(env.len(), 1, "{env:?}");
        assert!(parse(b"no separator at all").is_none());
    }

    #[test]
    fn empty_zdotdir_falls_back_to_home() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            zsh_rc_files(home, Some(std::ffi::OsStr::new(""))),
            vec![
                PathBuf::from("/Users/tester/.zshenv"),
                PathBuf::from("/Users/tester/.zprofile"),
                PathBuf::from("/Users/tester/.zshrc"),
            ]
        );
        assert_eq!(
            zsh_rc_files(home, Some(std::ffi::OsStr::new("/custom"))),
            vec![
                PathBuf::from("/custom/.zshenv"),
                PathBuf::from("/custom/.zprofile"),
                PathBuf::from("/custom/.zshrc"),
            ]
        );
    }

    #[test]
    fn checksum_changes_with_content() -> std::io::Result<()> {
        let d = tempfile::tempdir()?;
        let f = d.path().join(".zshrc");
        assert!(checksum("zsh", std::slice::from_ref(&f)).is_none());
        std::fs::write(&f, "alias a=b")?;
        let one = checksum("zsh", std::slice::from_ref(&f));
        std::fs::write(&f, "alias a=c")?;
        assert_ne!(one, checksum("zsh", std::slice::from_ref(&f)));
        Ok(())
    }
}
