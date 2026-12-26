//! Shell context injected into every AI request.

use std::fmt::Write as _;
use std::path::Path;

use crate::config::ContextConfig;

const MAX_ENTRIES: usize = 200;
const MAX_SCAN_ENTRIES: usize = MAX_ENTRIES * 10;

/// What the model is told about the shell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// Working directory.
    pub cwd: String,
    /// Operating system.
    pub os: String,
    /// `$SHELL`, if enabled.
    pub shell: Option<String>,
    /// Depth-1 directory listing (directories end in `/`), if enabled.
    pub listing: Vec<String>,
    /// Active bundle names, if enabled.
    pub bundles: Vec<String>,
    /// Recent commands, oldest first, if enabled.
    pub history: Vec<String>,
}

impl Context {
    /// Gathers context as `cfg` allows.
    pub async fn gather(
        cfg: &ContextConfig,
        cwd: &Path,
        shell: Option<&str>,
        bundles: &[String],
        history: &[String],
    ) -> Self {
        let mut listing = Vec::new();
        if cfg.listing {
            if let Ok(mut rd) = tokio::fs::read_dir(cwd).await {
                while listing.len() < MAX_SCAN_ENTRIES
                    && let Ok(Some(e)) = rd.next_entry().await
                {
                    let mut name = e.file_name().to_string_lossy().into_owned();
                    if e.file_type().await.is_ok_and(|t| t.is_dir()) {
                        name.push('/');
                    }
                    listing.push(name);
                }
            }
            listing.sort();
            listing.truncate(MAX_ENTRIES);
        }
        Self {
            cwd: cwd.display().to_string(),
            os: std::env::consts::OS.to_owned(),
            shell: shell.filter(|_| cfg.shell).map(str::to_owned),
            listing,
            bundles: if cfg.bundles {
                bundles.to_vec()
            } else {
                Vec::new()
            },
            history: history
                .iter()
                .skip(history.len().saturating_sub(cfg.history))
                .cloned()
                .collect(),
        }
    }

    /// Plain-text rendering, cut to about `max_tokens` tokens.
    #[must_use]
    pub fn render(&self, max_tokens: u32) -> String {
        const TRUNC_MARKER: &str = "\n[context truncated]\n";
        let budget = usize::try_from(max_tokens)
            .unwrap_or(usize::MAX)
            .saturating_mul(4);
        let clean = |value: &str| redact_secrets(value).replace(char::is_control, " ");
        let mut out = String::new();
        let _ = writeln!(out, "OS: {}", clean(&self.os));
        let _ = writeln!(out, "Working directory: {}", clean(&self.cwd));
        if let Some(s) = &self.shell {
            let _ = writeln!(out, "$SHELL: {} (commands run in xsh)", clean(s));
        }
        if !self.bundles.is_empty() {
            let _ = writeln!(out, "Active bundles: {}", clean(&self.bundles.join(", ")));
        }
        if !self.history.is_empty() {
            out.push_str("Recent commands (newest first):\n");
            for command in self.history.iter().rev() {
                if out.len() > budget {
                    break;
                }
                let _ = writeln!(out, "  {}", clean(command));
            }
        }
        if !self.listing.is_empty() && out.len() <= budget {
            out.push_str("Directory listing:\n");
            for entry in &self.listing {
                let _ = writeln!(out, "  {}", clean(entry));
                if out.len() > budget {
                    break;
                }
            }
        }
        if out.len() > budget {
            let mut end = budget.saturating_sub(TRUNC_MARKER.len());
            while end > 0 && !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            if budget >= TRUNC_MARKER.len() {
                out.push_str(TRUNC_MARKER);
            }
        }
        out
    }
}

const REDACTED: &str = "[REDACTED]";

/// Strips ANSI CSI, OSC, and simple ESC sequences from terminal output so
/// color codes and shell-integration markers do not waste tokens or confuse
/// models.
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if let Some(&next) = bytes.get(i + 1) {
                match next {
                    b'[' => {
                        // CSI: ESC [ ... final byte in 0x40..=0x7E
                        i += 2;
                        while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                        continue;
                    }
                    b']' => {
                        // OSC: ESC ] ... terminated by BEL (0x07) or ST (ESC \)
                        i += 2;
                        while i < bytes.len() {
                            if bytes[i] == 0x07 {
                                i += 1;
                                break;
                            }
                            if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    b'P' | b'X' | b'^' | b'_' => {
                        // DCS / SOS / PM / APC terminated by ST (ESC \)
                        i += 2;
                        while i < bytes.len() {
                            if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    _ => {
                        // Two-byte escape sequence.
                        i += 2;
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn is_b64url_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_horiz_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn token_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && is_token_char(bytes[i]) {
        i += 1;
    }
    i
}

fn value_end(bytes: &[u8], start: usize) -> usize {
    if start >= bytes.len() {
        return start;
    }
    let quote = bytes[start];
    if quote == b'"' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return i + 1;
            }
            i += 1;
        }
        return bytes.len();
    }
    if quote == b'\'' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                return i + 1;
            }
            i += 1;
        }
        return bytes.len();
    }
    let mut i = start;
    while i < bytes.len()
        && !bytes[i].is_ascii_whitespace()
        && !matches!(bytes[i], b';' | b',' | b')' | b']' | b'}' | b'"' | b'\'')
    {
        i += 1;
    }
    i
}

fn is_secret_key_name(name: &[u8]) -> bool {
    const BARE: &[&[u8]] = &[
        b"password",
        b"passwd",
        b"pass",
        b"passphrase",
        b"secret",
        b"token",
        b"api_key",
        b"api-key",
        b"apikey",
        b"auth_token",
        b"auth-token",
        b"access_token",
        b"access-token",
        b"refresh_token",
        b"refresh-token",
        b"client_secret",
        b"client-secret",
        b"private_key",
        b"private-key",
        b"signing_key",
        b"signing-key",
        b"encryption_key",
        b"encryption-key",
        b"bearer",
        b"database_url",
        b"database-url",
        b"db_url",
        b"redis_url",
        b"connection_string",
        b"xsh_history_passphrase",
    ];
    const SUFFIXES: &[&[u8]] = &[
        b"_key",
        b"-key",
        b"_token",
        b"-token",
        b"_secret",
        b"-secret",
        b"_password",
        b"-password",
        b"_passwd",
        b"-passwd",
        b"_pass",
        b"-pass",
        b"_pwd",
        b"-pwd",
        b"_passphrase",
        b"-passphrase",
        b"_apikey",
        b"-apikey",
        b"_credential",
        b"-credential",
        b"_credentials",
        b"-credentials",
        b"_dsn",
        b"_database_url",
    ];
    if BARE.iter().any(|k| name.eq_ignore_ascii_case(k)) {
        return true;
    }
    SUFFIXES.iter().any(|suf| {
        name.len() > suf.len()
            && name
                .len()
                .checked_sub(suf.len())
                .is_some_and(|s| name[s..].eq_ignore_ascii_case(suf))
    })
}

fn match_pem_private_key(text: &str) -> Option<usize> {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    if !text.starts_with(BEGIN) {
        return None;
    }
    let after_begin = text.get(BEGIN.len()..)?;
    let header_end_rel = after_begin.find("-----")?;
    let label = after_begin.get(..header_end_rel)?;
    if header_end_rel > 64 || label.contains('\n') || !label.contains("PRIVATE KEY") {
        return None;
    }
    let body_start = BEGIN.len() + header_end_rel + 5;
    let body = text.get(body_start..)?;
    if let Some(end_rel) = body.find(END) {
        let after_end = body.get(end_rel + END.len()..)?;
        if let Some(close_rel) = after_end.find("-----") {
            return Some(body_start + end_rel + END.len() + close_rel + 5);
        }
    }
    // Truncated PEM block without a closing footer: redact remaining PEM/base64 material.
    let bytes = text.as_bytes();
    let mut i = body_start;
    while i < bytes.len()
        && (is_token_char(bytes[i])
            || bytes[i].is_ascii_whitespace()
            || matches!(bytes[i], b':' | b'\\'))
    {
        i += 1;
    }
    Some(i)
}

fn match_url_credential(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'-' | b'.'))
    {
        i += 1;
    }
    if bytes.get(i..i + 3) != Some(b"://") {
        return None;
    }
    let auth_start = i + 3;
    let mut auth_end = auth_start;
    while auth_end < bytes.len()
        && !bytes[auth_end].is_ascii_whitespace()
        && !matches!(
            bytes[auth_end],
            b'/' | b'?' | b'#' | b'"' | b'\'' | b')' | b']' | b'}' | b';' | b','
        )
    {
        auth_end += 1;
    }
    let authority = &bytes[auth_start..auth_end];
    let at_rel = authority.iter().rposition(|&b| b == b'@')?;
    let userinfo = &authority[..at_rel];
    let colon_rel = userinfo.iter().position(|&b| b == b':')?;
    let pass_start = auth_start + colon_rel + 1;
    let pass_end = auth_start + at_rel;
    if pass_end <= pass_start {
        return None;
    }
    if text.get(pass_start..pass_end) == Some(REDACTED) {
        return None;
    }
    Some((pass_start, pass_end))
}

fn match_auth_header(text: &str) -> Option<(usize, usize)> {
    const AUTH: &[u8] = b"authorization:";
    let bytes = text.as_bytes();
    if bytes.len() >= AUTH.len() && bytes[..AUTH.len()].eq_ignore_ascii_case(AUTH) {
        let mut i = AUTH.len();
        while i < bytes.len() && is_horiz_ws(bytes[i]) {
            i += 1;
        }
        let scheme_len = ["bearer", "basic", "token"].into_iter().find_map(|s| {
            let b = s.as_bytes();
            (bytes.len() >= i + b.len() && bytes[i..i + b.len()].eq_ignore_ascii_case(b))
                .then_some(b.len())
        })?;
        i += scheme_len;
        let ws_start = i;
        while i < bytes.len() && is_horiz_ws(bytes[i]) {
            i += 1;
        }
        if i == ws_start {
            return None;
        }
        if text.get(i..).is_some_and(|r| r.starts_with(REDACTED)) {
            return None;
        }
        let val_end = token_end(bytes, i);
        return (val_end > i).then_some((i, val_end));
    }
    for header in [b"x-api-key:".as_slice(), b"api-key:".as_slice()] {
        if bytes.len() >= header.len() && bytes[..header.len()].eq_ignore_ascii_case(header) {
            let mut i = header.len();
            while i < bytes.len() && is_horiz_ws(bytes[i]) {
                i += 1;
            }
            if i >= bytes.len() || text.get(i..).is_some_and(|r| r.starts_with(REDACTED)) {
                return None;
            }
            let val_end = if matches!(bytes[i], b'"' | b'\'') {
                value_end(bytes, i)
            } else {
                token_end(bytes, i)
            };
            return (val_end > i).then_some((i, val_end));
        }
    }
    None
}

fn match_cli_flag_secret(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    // `-u user:pass` or `--user user:pass` / `--user=user:pass`
    if let Some(after) = text
        .strip_prefix("--user")
        .filter(|r| r.starts_with('=') || r.starts_with(' ') || r.starts_with('\t'))
        .or_else(|| {
            text.strip_prefix("-u")
                .filter(|r| r.starts_with(' ') || r.starts_with('\t'))
        })
    {
        let mut i = text.len() - after.len();
        if bytes.get(i) == Some(&b'=') {
            i += 1;
        } else {
            while i < bytes.len() && is_horiz_ws(bytes[i]) {
                i += 1;
            }
        }
        let val_end = value_end(bytes, i);
        if val_end > i {
            let raw = text.get(i..val_end)?;
            let (inner_start, inner_end) =
                if raw.len() >= 2 && (raw.starts_with('"') || raw.starts_with('\'')) {
                    (i + 1, val_end - 1)
                } else {
                    (i, val_end)
                };
            let inner = text.get(inner_start..inner_end)?;
            if inner.contains("://") {
                return None;
            }
            if let Some(colon) = inner.find(':') {
                let pass_start = inner_start + colon + 1;
                if inner_end > pass_start
                    && !text
                        .get(pass_start..)
                        .is_some_and(|r| r.starts_with(REDACTED))
                {
                    return Some((pass_start, inner_end));
                }
            }
        }
        return None;
    }

    if !text.starts_with("--") {
        return None;
    }
    let mut i = 2;
    while i < bytes.len() && is_key_char(bytes[i]) {
        i += 1;
    }
    if i == 2 || !is_secret_key_name(&bytes[2..i]) {
        return None;
    }
    let val_start = match bytes.get(i) {
        Some(b'=') => i + 1,
        Some(b) if is_horiz_ws(*b) => {
            let mut j = i;
            while j < bytes.len() && is_horiz_ws(bytes[j]) {
                j += 1;
            }
            if bytes.get(j) == Some(&b'-') {
                return None;
            }
            j
        }
        _ => return None,
    };
    if text
        .get(val_start..)
        .is_some_and(|r| r.starts_with(REDACTED))
    {
        return None;
    }
    let val_end = value_end(bytes, val_start);
    (val_end > val_start).then_some((val_start, val_end))
}

fn match_jwt(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if !text.starts_with("eyJ") {
        return None;
    }
    let mut i = 3;
    while i < bytes.len() && is_b64url_char(bytes[i]) {
        i += 1;
    }
    if i < 4 || bytes.get(i..i + 4) != Some(b".eyJ") {
        return None;
    }
    let p2_start = i + 1;
    i += 4;
    while i < bytes.len() && is_b64url_char(bytes[i]) {
        i += 1;
    }
    if i - p2_start < 4 || bytes.get(i) != Some(&b'.') {
        return None;
    }
    let p3_start = i + 1;
    i = p3_start;
    while i < bytes.len() && is_b64url_char(bytes[i]) {
        i += 1;
    }
    if i <= p3_start {
        return None;
    }
    if bytes.get(i).is_some_and(|&b| is_ident_char(b)) {
        return None;
    }
    Some(i)
}

fn match_prefixed_secret(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    // AWS Access Key IDs: AKIA or ASIA followed by 16 ASCII alphanumeric characters (20 total).
    if (text.starts_with("AKIA") || text.starts_with("ASIA"))
        && bytes.len() >= 20
        && bytes[4..20].iter().all(u8::is_ascii_alphanumeric)
        && !bytes.get(20).is_some_and(u8::is_ascii_alphanumeric)
    {
        return Some(20);
    }
    for (prefix, min_rest) in [
        ("sk-ant-", 4usize),
        ("sk_live_", 8usize),
        ("sk_test_", 8usize),
        ("rk_live_", 8usize),
        ("rk_test_", 8usize),
        ("whsec_", 8usize),
        ("github_pat_", 8usize),
        ("ghp_", 8usize),
        ("gho_", 8usize),
        ("ghu_", 8usize),
        ("ghs_", 8usize),
        ("ghr_", 8usize),
        ("AIza", 16usize),
        ("xoxb-", 8usize),
        ("xoxa-", 8usize),
        ("xoxp-", 8usize),
        ("xoxr-", 8usize),
        ("xoxs-", 8usize),
        ("xapp-", 8usize),
        ("npm_", 8usize),
        ("pypi-", 8usize),
        ("hf_", 8usize),
        ("glpat-", 8usize),
        ("sk-", 8usize),
    ] {
        if text.starts_with(prefix) {
            let end = token_end(bytes, prefix.len());
            if end - prefix.len() >= min_rest {
                return Some(end);
            }
        }
    }
    None
}

fn match_env_or_toml_secret(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && is_ident_char(bytes[i]) {
        i += 1;
    }
    if i == 0 || !is_secret_key_name(&bytes[..i]) {
        return None;
    }
    let mut j = i;
    while j < bytes.len() && is_horiz_ws(bytes[j]) {
        j += 1;
    }
    if bytes.get(j) != Some(&b'=') || bytes.get(j + 1) == Some(&b'=') {
        return None;
    }
    let mut val_start = j + 1;
    // Allow TOML-style whitespace after `=` only when there was whitespace before `=` or next is a quote.
    if j > i || bytes.get(val_start).is_some_and(|&b| is_horiz_ws(b)) {
        let mut k = val_start;
        while k < bytes.len() && is_horiz_ws(bytes[k]) {
            k += 1;
        }
        if j > i {
            val_start = k;
        }
    }
    if text
        .get(val_start..)
        .is_some_and(|r| r.starts_with(REDACTED))
    {
        return None;
    }
    let val_end = value_end(bytes, val_start);
    (val_end > val_start).then_some((val_start, val_end))
}

fn match_json_or_yaml_secret(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let (key_slice, after_key) = if matches!(bytes[0], b'"' | b'\'') {
        let q = bytes[0];
        let mut i = 1;
        while i < bytes.len() && is_key_char(bytes[i]) {
            i += 1;
        }
        if i == 1 || bytes.get(i) != Some(&q) {
            return None;
        }
        (&bytes[1..i], i + 1)
    } else {
        let mut i = 0;
        while i < bytes.len() && is_key_char(bytes[i]) {
            i += 1;
        }
        if i == 0 {
            return None;
        }
        (&bytes[..i], i)
    };
    if !is_secret_key_name(key_slice) {
        return None;
    }
    let mut j = after_key;
    if matches!(bytes[0], b'"' | b'\'') {
        while j < bytes.len() && is_horiz_ws(bytes[j]) {
            j += 1;
        }
    }
    if bytes.get(j) != Some(&b':') {
        return None;
    }
    j += 1;
    let ws_start = j;
    while j < bytes.len() && is_horiz_ws(bytes[j]) {
        j += 1;
    }
    // For unquoted YAML keys, require at least one horizontal space after `:` (so `url://` or `a:b` won't match).
    if !matches!(bytes[0], b'"' | b'\'') && j == ws_start {
        return None;
    }
    if j >= bytes.len()
        || matches!(bytes[j], b'{' | b'[' | b'\n' | b'\r')
        || text.get(j..).is_some_and(|r| r.starts_with(REDACTED))
    {
        return None;
    }
    let val_end = value_end(bytes, j);
    (val_end > j).then_some((j, val_end))
}

/// Redacts API keys, bearer/basic/token headers, JWTs, PEM private keys,
/// credentialed URLs, CLI secret flags, and env/JSON/YAML/TOML secret
/// assignments before text is sent to an AI provider.
#[must_use]
pub fn redact_secrets(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = text.get(i..).unwrap_or_default();
        let prev_is_ident = i > 0 && is_ident_char(bytes[i - 1]);
        let prev_is_hyphen = i > 0 && bytes[i - 1] == b'-';
        let prev_is_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();

        if let Some(end) = match_pem_private_key(rest) {
            out.push_str(REDACTED);
            i += end;
            continue;
        }
        if !prev_is_ident && let Some((val_start, val_end)) = match_url_credential(rest) {
            out.push_str(rest.get(..val_start).unwrap_or_default());
            out.push_str(REDACTED);
            i += val_end;
            continue;
        }
        if !prev_is_ident
            && !prev_is_hyphen
            && let Some((val_start, val_end)) = match_auth_header(rest)
        {
            out.push_str(rest.get(..val_start).unwrap_or_default());
            out.push_str(REDACTED);
            i += val_end;
            continue;
        }
        if prev_is_ws && let Some((val_start, val_end)) = match_cli_flag_secret(rest) {
            out.push_str(rest.get(..val_start).unwrap_or_default());
            out.push_str(REDACTED);
            i += val_end;
            continue;
        }
        if !prev_is_ident && let Some(end) = match_jwt(rest) {
            out.push_str(REDACTED);
            i += end;
            continue;
        }
        if !prev_is_ident && let Some(end) = match_prefixed_secret(rest) {
            out.push_str(REDACTED);
            i += end;
            continue;
        }
        if !prev_is_ident
            && !prev_is_hyphen
            && let Some((val_start, val_end)) = match_env_or_toml_secret(rest)
        {
            out.push_str(rest.get(..val_start).unwrap_or_default());
            out.push_str(REDACTED);
            i += val_end;
            continue;
        }
        if !prev_is_ident
            && !prev_is_hyphen
            && let Some((val_start, val_end)) = match_json_or_yaml_secret(rest)
        {
            out.push_str(rest.get(..val_start).unwrap_or_default());
            out.push_str(REDACTED);
            i += val_end;
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_headers_and_env_assignments() {
        assert_eq!(
            redact_secrets("OPENAI_API_KEY=sk-proj-1234567890abcdef"),
            "OPENAI_API_KEY=[REDACTED]"
        );
        assert_eq!(
            redact_secrets("key is sk-ant-api03-abcdef123456"),
            "key is [REDACTED]"
        );
        assert_eq!(
            redact_secrets("token ghp_1234567890abcdef done"),
            "token [REDACTED] done"
        );
        assert_eq!(
            redact_secrets("Authorization: Bearer eyJhbGciOi.payload.sig"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_secrets("export MY_SECRET='hunter2' OTHER=ok"),
            "export MY_SECRET=[REDACTED] OTHER=ok"
        );
        assert_eq!(
            redact_secrets("API_TOKEN=\"abc123\" cargo test"),
            "API_TOKEN=[REDACTED] cargo test"
        );
        assert_eq!(
            redact_secrets("cargo build --release"),
            "cargo build --release"
        );
    }

    #[test]
    fn redacts_bearer_with_multibyte_utf8_at_64_byte_boundary() {
        let input = format!("Authorization: Bearer {}érest", "a".repeat(41));
        assert_eq!(
            redact_secrets(&input),
            "Authorization: Bearer [REDACTED]érest"
        );
    }

    fn assert_redacted_idempotent(cases: &[(&str, &str)]) {
        for (input, expected) in cases {
            let once = redact_secrets(input);
            assert_eq!(once, *expected, "input: {input}");
            let twice = redact_secrets(&once);
            assert_eq!(twice, once, "not idempotent for: {input}");
        }
    }

    #[test]
    fn redacts_headers_prefixes_jwt_pem_and_urls() {
        assert_redacted_idempotent(&[
            (
                "Authorization: Basic dXNlcjpwYXNz+1/2==",
                "Authorization: Basic [REDACTED]",
            ),
            (
                "Authorization: Token tok+abc/def==",
                "Authorization: Token [REDACTED]",
            ),
            (
                "curl -H 'X-API-Key: my+secret/key==' https://api.example.com",
                "curl -H 'X-API-Key: [REDACTED]' https://api.example.com",
            ),
            ("api-key: abc123+/=", "api-key: [REDACTED]"),
            (
                "pat=github_pat_11ABCDEF1234567890 done",
                "pat=[REDACTED] done",
            ),
            (
                "aws AKIAIOSFODNN7EXAMPLE and ASIA1234567890ABCDEF",
                "aws [REDACTED] and [REDACTED]",
            ),
            ("gcp AIzaSyA1234567890abcdef123456", "gcp [REDACTED]"),
            (
                "slack xoxb-1234567890-abcdef xapp-1-A1234567890",
                "slack [REDACTED] [REDACTED]",
            ),
            (
                "stripe sk_live_1234567890 sk_test_abcdefgh rk_live_12345678 whsec_1234567890",
                "stripe [REDACTED] [REDACTED] [REDACTED] [REDACTED]",
            ),
            (
                "pkg npm_1234567890 pypi-AgEI12345678 hf_1234567890 glpat-1234567890",
                "pkg [REDACTED] [REDACTED] [REDACTED] [REDACTED]",
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig_123-abc ok",
                "jwt [REDACTED] ok",
            ),
            (
                "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nafter",
                "before\n[REDACTED]\nafter",
            ),
            (
                "key=-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1rZXktdjE= -----END OPENSSH PRIVATE KEY----- end",
                "key=[REDACTED] end",
            ),
            (
                "psql postgres://alice:s3cr3t@db.local:5432/app",
                "psql postgres://alice:[REDACTED]@db.local:5432/app",
            ),
            (
                "redis-cli -u redis://:mysecret@localhost:6379/0",
                "redis-cli -u redis://:[REDACTED]@localhost:6379/0",
            ),
            (
                "curl https://user:p@ss@example.com/v1",
                "curl https://user:[REDACTED]@example.com/v1",
            ),
            (
                "mongosh mongodb+srv://admin:hunter2@cluster.example.net/db",
                "mongosh mongodb+srv://admin:[REDACTED]@cluster.example.net/db",
            ),
            (
                "curl https://example.com:8080/health",
                "curl https://example.com:8080/health",
            ),
        ]);
    }

    #[test]
    fn redacts_env_flags_and_structured_assignments() {
        assert_redacted_idempotent(&[
            (
                r#"export SECRET="foo\"bar" OK=1"#,
                "export SECRET=[REDACTED] OK=1",
            ),
            (
                "PASSWORD=hunter2 SECRET=s1 TOKEN=t1 PASSPHRASE=p1 API_KEY=k1",
                "PASSWORD=[REDACTED] SECRET=[REDACTED] TOKEN=[REDACTED] PASSPHRASE=[REDACTED] API_KEY=[REDACTED]",
            ),
            (
                "DB_PASSWORD=a MYSQL_PASSWD=b APP_PASS=c DB_PWD=d PWD=/Users/alice",
                "DB_PASSWORD=[REDACTED] MYSQL_PASSWD=[REDACTED] APP_PASS=[REDACTED] DB_PWD=[REDACTED] PWD=/Users/alice",
            ),
            (
                "DATABASE_URL=postgres://u:p@h/db XSH_HISTORY_PASSPHRASE=myphrase",
                "DATABASE_URL=[REDACTED] XSH_HISTORY_PASSPHRASE=[REDACTED]",
            ),
            (
                "cli --token abc123 --password=hunter2 --api-key mykey",
                "cli --token [REDACTED] --password=[REDACTED] --api-key [REDACTED]",
            ),
            (
                "curl -u alice:s3cr3t https://example.com && sudo -u root ls",
                "curl -u alice:[REDACTED] https://example.com && sudo -u root ls",
            ),
            (
                r#"{"api_key": "secret123", "ok": true}"#,
                r#"{"api_key": [REDACTED], "ok": true}"#,
            ),
            (
                "password: hunter2\nuser: alice",
                "password: [REDACTED]\nuser: alice",
            ),
            (r#"secret = "top\"secret""#, "secret = [REDACTED]"),
        ]);
    }

    #[test]
    fn context_render_truncates_within_budget() {
        let c = Context {
            cwd: "/work".into(),
            os: "macos".into(),
            shell: Some("/bin/zsh".into()),
            listing: (0..200).map(|i| format!("file_{i:03}.rs")).collect(),
            bundles: Vec::new(),
            history: Vec::new(),
        };
        let rendered = c.render(64);
        assert!(rendered.len() <= 64 * 4, "len={}", rendered.len());
        assert!(rendered.ends_with("[context truncated]\n"));
    }
}
