//! `xsh mcp`: the MCP server that `ai claude` gives to Claude Code.
//!
//! Claude Code runs with all of its own tools turned off, so these tools are
//! the only way it can act. This process does nothing by itself: it speaks MCP
//! (JSON-RPC, one message per line) on standard input and output, and passes
//! each tool call over a private socket to the xsh session that started
//! Claude Code. That session runs the safety guard, asks for approval, and
//! runs the command in the user's shell.
//!
//! The file tools below are plain functions so that the session can call
//! them. They only touch paths inside the working directory of the run.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::UnixStream;

/// The server name, so Claude Code calls the tools `mcp__xsh__<tool>`.
pub const SERVER: &str = "xsh";
/// Environment variable carrying the per-session socket bearer token.
pub const TOKEN_VAR: &str = "XSH_MCP_TOKEN";
/// Maximum bytes accepted for a single newline-delimited JSON line (10 MiB).
pub const MAX_LINE_BYTES: usize = 10 * 1024 * 1024;
/// MCP protocol version used when the client does not name one.
const PROTOCOL: &str = "2025-06-18";
/// Lines `read_file` returns when no `limit` is given.
const READ_LINES: usize = 2_000;
/// Bytes of text a tool returns at most.
const REPLY_LIMIT: usize = 100_000;
/// Files larger than this are not read or searched.
const FILE_LIMIT: u64 = 2 * 1024 * 1024;
/// Hits of `find_files` and `search_text`.
const MAX_HITS: usize = 200;
/// Entries a directory walk visits at most.
const MAX_WALK: usize = 50_000;
/// Directories that a walk skips: build output and version control data.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".build",
    ".venv",
    "__pycache__",
];

/// The tools, as MCP `tools/list` describes them.
pub fn tools() -> Value {
    let path = json!({ "type": "string", "description": "Path relative to the working directory, or absolute inside it." });
    let reason =
        json!({ "type": "string", "description": "One sentence for the user: why this step." });
    json!([
        {
            "name": "run_command",
            "description": "Run a shell command in the user's xsh shell, in the working directory, and get its exit status, standard output, and standard error. The xsh safety guard checks every command and the user may decline it. The shell keeps its state between calls (cd, variables). Use non-interactive commands only: there is no terminal input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command line." },
                    "reason": reason,
                },
                "required": ["command"],
            },
        },
        {
            "name": "read_file",
            "description": "Read a text file inside the working directory. Lines are numbered from 1. Without `limit`, at most 2000 lines are returned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "offset": { "type": "integer", "minimum": 1, "description": "First line (default 1)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Number of lines." },
                },
                "required": ["path"],
            },
        },
        {
            "name": "write_file",
            "description": "Create a file, or replace all of its text, inside the working directory. Parent directories are created. The user may decline it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "content": { "type": "string", "description": "The whole new text." },
                    "reason": reason,
                },
                "required": ["path", "content"],
            },
        },
        {
            "name": "edit_file",
            "description": "Replace exact text in a file inside the working directory. `old_text` must match exactly once unless `replace_all` is true. The user may decline it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "old_text": { "type": "string", "description": "Exact text to replace, with its whitespace." },
                    "new_text": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every match." },
                    "reason": reason,
                },
                "required": ["path", "old_text", "new_text"],
            },
        },
        {
            "name": "list_dir",
            "description": "List a directory inside the working directory. Directories end with `/`.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": path },
            },
        },
        {
            "name": "find_files",
            "description": "Find files whose path matches a glob, such as `**/*.rs` or `src/*.toml`. Skips .git, target, node_modules, and similar directories.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob, relative to `path`." },
                    "path": path,
                },
                "required": ["pattern"],
            },
        },
        {
            "name": "search_text",
            "description": "Search file contents for a plain text string or regular expression (when `regex` is true). Returns `path:line: text` for each match.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Text or regex pattern to look for." },
                    "path": path,
                    "glob": { "type": "string", "description": "Only search files whose path matches this glob, such as `**/*.swift`." },
                    "ignore_case": { "type": "boolean", "description": "Ignore upper and lower case." },
                    "regex": { "type": "boolean", "description": "Interpret `query` as a regular expression." },
                },
                "required": ["query"],
            },
        },
        {
            "name": "shell_info",
            "description": "The state of the user's xsh session: working directory, last exit status, the last failed command with its error text, recent commands, and active bundles.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "check_command",
            "description": "Ask the xsh safety guard whether a command would be allowed, without running it.",
            "inputSchema": {
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"],
            },
        },
    ])
}

/// What the MCP server tells Claude Code about itself.
const INSTRUCTIONS: &str = "These tools act in the user's xsh shell and working directory. \
They are the only tools available. Read before you edit, prefer edit_file over write_file for \
small changes, and explain each command in `reason`. A declined or refused step is final: do \
not try to get around it with another tool.";

fn rpc_result(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A `tools/call` result with one text block.
pub fn tool_text(text: &str, error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": error })
}

/// Answers one MCP message. `None` for a notification, which has no reply.
/// `call` passes a tool call to the session.
pub async fn handle<F, Fut>(msg: &Value, call: F) -> Option<Value>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: Future<Output = Value>,
{
    let id = msg.get("id")?;
    let Some(method) = msg["method"].as_str() else {
        // A reply from the client to a request this server never sends.
        return None;
    };
    Some(match method {
        "initialize" => rpc_result(
            id,
            &json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }),
        ),
        "ping" => rpc_result(id, &json!({})),
        "tools/list" => rpc_result(id, &json!({ "tools": tools() })),
        "tools/call" => {
            let name = msg["params"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let args = msg["params"]["arguments"].clone();
            rpc_result(id, &call(name, args).await)
        }
        other => rpc_error(id, -32601, &format!("unknown method `{other}`")),
    })
}

/// Constant-time string comparison for bearer tokens.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Reads a single `\n`-terminated line up to `limit` bytes (excluding `\n`).
/// Returns `Ok(None)` at EOF, or `InvalidData` if the line exceeds `limit`
/// bytes or is not valid UTF-8.
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let cap = u64::try_from(limit.saturating_add(1)).unwrap_or(u64::MAX);
    let n = reader.take(cap).read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > limit && !buf.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "line exceeds maximum length",
        ));
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// `xsh mcp --socket PATH`: serves MCP on standard input and output.
pub async fn serve(socket: &Path) -> Result<i32> {
    let token = std::env::var(TOKEN_VAR)
        .ok()
        .filter(|t| !t.is_empty())
        .context("missing session authentication token")?;
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("no xsh session at {}", socket.display()))?;
    let (read, mut session) = stream.into_split();
    let auth = json!({ "auth": token });
    session
        .write_all(format!("{auth}\n").as_bytes())
        .await
        .context("cannot authenticate with the xsh session")?;
    session.flush().await?;
    let mut replies = BufReader::new(read);
    let mut input = BufReader::new(tokio::io::stdin());
    let mut out = tokio::io::stdout();
    while let Some(line) = read_line_capped(&mut input, MAX_LINE_BYTES).await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let (session, replies) = (&mut session, &mut replies);
                handle(&msg, |name, args| async move {
                    let req = json!({ "tool": name, "args": args });
                    if session
                        .write_all(format!("{req}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return tool_text("the xsh session has ended", true);
                    }
                    match read_line_capped(replies, MAX_LINE_BYTES).await {
                        Ok(Some(l)) => serde_json::from_str(&l)
                            .unwrap_or_else(|_| tool_text("bad reply from the xsh session", true)),
                        _ => tool_text("the xsh session has ended", true),
                    }
                })
                .await
            }
            Err(e) => Some(rpc_error(
                &Value::Null,
                -32700,
                &format!("parse error: {e}"),
            )),
        };
        if let Some(r) = reply {
            out.write_all(format!("{r}\n").as_bytes()).await?;
            out.flush().await?;
        }
    }
    Ok(0)
}

// ------------------------------------------------------------- file tools

/// `path` as an absolute path inside `root` (which must be canonical).
/// Symbolic links are followed, so a link cannot lead outside. The file
/// itself need not exist.
pub fn resolve(root: &Path, path: &str) -> Result<PathBuf> {
    let p = Path::new(path.trim());
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    // The nearest part that exists is made canonical; the rest is checked.
    let mut existing = joined.as_path();
    let mut rest = Vec::new();
    let base = loop {
        if let Ok(c) = existing.canonicalize() {
            break c;
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            bail!("`{path}` does not exist");
        };
        rest.push(name.to_owned());
        existing = parent;
    };
    let mut full = base;
    for part in rest.iter().rev() {
        if Path::new(part)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            bail!("`{path}`: `..` is not allowed in a new path");
        }
        full.push(part);
    }
    if !full.starts_with(root) {
        bail!(
            "`{path}` is outside the working directory {}; use run_command to work there",
            root.display()
        );
    }
    Ok(full)
}

fn shown(root: &Path, p: &Path) -> String {
    let rel = p.strip_prefix(root).unwrap_or(p);
    if rel.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        rel.display().to_string()
    }
}

fn cap(mut text: String) -> String {
    if text.len() > REPLY_LIMIT {
        let mut end = REPLY_LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… (cut: the reply was too long)");
    }
    text
}

fn read_text(p: &Path) -> Result<String> {
    let meta = std::fs::metadata(p)?;
    if meta.is_dir() {
        bail!("it is a directory; use list_dir");
    }
    if meta.len() > FILE_LIMIT {
        bail!("the file is larger than {} MB", FILE_LIMIT / 1024 / 1024);
    }
    let bytes = std::fs::read(p)?;
    if bytes.contains(&0) {
        bail!("it is a binary file");
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args[key].as_u64().and_then(|n| usize::try_from(n).ok())
}

/// `read_file`.
pub fn read_file(root: &Path, args: &Value) -> Result<String> {
    let path = args["path"].as_str().context("`path` is required")?;
    let text = read_text(&resolve(root, path)?)?;
    let start = arg_usize(args, "offset").unwrap_or(1).max(1);
    let limit = arg_usize(args, "limit").unwrap_or(READ_LINES);
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
        let _ = writeln!(out, "{:>6}\t{line}", i + 1);
    }
    let end = (start - 1 + limit).min(total);
    if end < total {
        let _ = writeln!(
            out,
            "… lines {start}-{end} of {total}; use offset to read on"
        );
    }
    if total == 0 {
        out.push_str("(empty file)");
    }
    Ok(cap(rushy_ai::redact_secrets(&out)))
}

/// The target of a write: its path, and a short text for the approval card.
pub fn describe_write(root: &Path, tool: &str, args: &Value) -> Result<(PathBuf, String)> {
    let path = args["path"].as_str().context("`path` is required")?;
    let full = resolve(root, path)?;
    let what = match tool {
        "write_file" => {
            let content = args["content"].as_str().context("`content` is required")?;
            let verb = if full.exists() { "overwrite" } else { "create" };
            format!(
                "{verb} {} ({} lines)",
                shown(root, &full),
                content.lines().count()
            )
        }
        _ => format!("edit {}", shown(root, &full)),
    };
    Ok((full, what))
}

/// Maximum diff preview body lines shown in an approval card.
const MAX_DIFF_LINES: usize = 20;

fn format_line_diff(header: &str, old_lines: &[&str], new_lines: &[&str]) -> String {
    let prefix = old_lines
        .iter()
        .zip(new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = old_lines.len().min(new_lines.len()).saturating_sub(prefix);
    let suffix = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    if removed.is_empty() && added.is_empty() {
        return "(no changes)".to_owned();
    }

    let mut out = String::new();
    let _ = writeln!(out, "{header} (-{}/+{} lines)", removed.len(), added.len());

    let ctx_before = prefix
        .checked_sub(1)
        .and_then(|i| old_lines.get(i).copied());
    let ctx_after = (suffix > 0)
        .then(|| old_lines.get(old_lines.len() - suffix).copied())
        .flatten();
    let context_count = usize::from(ctx_before.is_some()) + usize::from(ctx_after.is_some());
    let total_body = context_count + removed.len() + added.len();

    let mut shown = 0usize;
    let mut omitted = 0usize;
    if let Some(line) = ctx_before
        && shown < MAX_DIFF_LINES
    {
        let _ = writeln!(out, " {line}");
        shown += 1;
    }

    let remaining = MAX_DIFF_LINES.saturating_sub(shown);
    let (rem_cap, add_cap) = if total_body <= MAX_DIFF_LINES {
        (removed.len(), added.len())
    } else if removed.is_empty() || added.is_empty() {
        (remaining.min(removed.len()), remaining.min(added.len()))
    } else {
        let half = remaining / 2;
        let rem_budget = half
            .max(remaining.saturating_sub(added.len()))
            .min(removed.len());
        let add_budget = remaining.saturating_sub(rem_budget).min(added.len());
        (rem_budget, add_budget)
    };

    for line in removed.iter().take(rem_cap) {
        let _ = writeln!(out, "-{line}");
        shown += 1;
    }
    omitted += removed.len().saturating_sub(rem_cap);

    for line in added.iter().take(add_cap) {
        let _ = writeln!(out, "+{line}");
        shown += 1;
    }
    omitted += added.len().saturating_sub(add_cap);

    if let Some(line) = ctx_after {
        if shown < MAX_DIFF_LINES && omitted == 0 {
            let _ = writeln!(out, " {line}");
        } else if omitted == 0 {
            omitted += 1;
        }
    }

    if omitted > 0 {
        let _ = writeln!(
            out,
            "… (+{omitted} more lines; -{}/+{} total)",
            removed.len(),
            added.len()
        );
    }
    out.trim_end_matches('\n').to_owned()
}

/// Builds a concise unified-style diff preview (`-old` / `+new` lines, capped
/// to 20 body lines with line counts) for `write_file` or `edit_file` approval cards.
#[must_use]
pub fn preview_write_diff(root: &Path, args: &Value) -> Option<String> {
    let path = args["path"].as_str()?;
    let full = resolve(root, path).ok()?;
    let rel = shown(root, &full);

    if let (Some(old), Some(new)) = (args["old_text"].as_str(), args["new_text"].as_str()) {
        if old.is_empty() {
            return None;
        }
        if let Ok(text) = read_text(&full)
            && let Some(pos) = text.find(old)
        {
            let count = text.matches(old).count();
            let replace_all = args["replace_all"].as_bool().unwrap_or(false);
            let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
            let after = pos + old.len();
            let line_end = text[after..].find('\n').map_or(text.len(), |i| after + i);
            let line_no = text[..line_start].matches('\n').count() + 1;
            let old_block = &text[line_start..line_end];
            let new_block = format!(
                "{}{}{}",
                &text[line_start..pos],
                new,
                &text[after..line_end]
            );
            let old_lines: Vec<&str> = old_block.lines().collect();
            let new_lines: Vec<&str> = new_block.lines().collect();
            let header = if replace_all && count > 1 {
                format!("@@ {rel}:{line_no} ({count} occurrences)")
            } else {
                format!("@@ {rel}:{line_no}")
            };
            return Some(format_line_diff(&header, &old_lines, &new_lines));
        }
        let old_lines: Vec<&str> = old.lines().collect();
        let new_lines: Vec<&str> = new.lines().collect();
        return Some(format_line_diff(
            &format!("@@ {rel}"),
            &old_lines,
            &new_lines,
        ));
    }

    if let Some(content) = args["content"].as_str() {
        let new_lines: Vec<&str> = content.lines().collect();
        if full.exists()
            && let Ok(existing) = read_text(&full)
        {
            let old_lines: Vec<&str> = existing.lines().collect();
            let prefix = old_lines
                .iter()
                .zip(&new_lines)
                .take_while(|(a, b)| a == b)
                .count();
            let header = format!("@@ {rel}:{}", prefix + 1);
            return Some(format_line_diff(&header, &old_lines, &new_lines));
        }
        let total = new_lines.len();
        let mut out = format!("@@ new {rel} (+{total} lines)\n");
        for line in new_lines.iter().take(MAX_DIFF_LINES) {
            let _ = writeln!(out, "+{line}");
        }
        if total > MAX_DIFF_LINES {
            let _ = writeln!(
                out,
                "… (+{} more lines; {total} total)",
                total - MAX_DIFF_LINES
            );
        }
        return Some(out.trim_end_matches('\n').to_owned());
    }

    None
}

/// Returns `true` for sensitive files (`.env`, `.env.*`, `.npmrc`, `.pypirc`,
/// `.netrc`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.tfstate`, `id_rsa`,
/// `id_ed25519`, `id_ecdsa`, `id_dsa`, `secrets.yml`, `secrets.yaml`,
/// `.xsh.toml`, `.git/config`, and `.git/hooks/...`) that require interactive
/// approval before reading or modifying.
#[must_use]
pub fn is_secret_path(root: &Path, path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let secret_ext = path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("pem")
            || ext.eq_ignore_ascii_case("key")
            || ext.eq_ignore_ascii_case("p12")
            || ext.eq_ignore_ascii_case("pfx")
            || ext.eq_ignore_ascii_case("tfstate")
    });
    if name == ".env"
        || name.starts_with(".env.")
        || matches!(
            name.as_str(),
            ".npmrc"
                | ".pypirc"
                | ".netrc"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "secrets.yml"
                | "secrets.yaml"
                | ".xsh.toml"
        )
        || secret_ext
        || name.contains(".tfstate.")
    {
        return true;
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    parts
        .windows(2)
        .any(|w| w[0] == ".git" && matches!(w[1].as_str(), "config" | "hooks"))
}

/// Re-resolves `full` inside `root` right before I/O and rejects symlinks
/// (including dangling ones) that could escape `root`.
fn verify_write_target(root: &Path, full: &Path) -> Result<PathBuf> {
    let resolved = resolve(root, &full.to_string_lossy())?;
    if let Ok(meta) = std::fs::symlink_metadata(&resolved)
        && meta.file_type().is_symlink()
    {
        let canon = resolved.canonicalize().with_context(|| {
            format!(
                "refusing to write through symlink {}",
                shown(root, &resolved)
            )
        })?;
        if !canon.starts_with(root) {
            bail!(
                "`{}` is outside the working directory {}",
                shown(root, &resolved),
                root.display()
            );
        }
        return Ok(canon);
    }
    Ok(resolved)
}

/// `write_file`, after approval.
pub fn write_file(root: &Path, full: &Path, args: &Value) -> Result<String> {
    let content = args["content"].as_str().context("`content` is required")?;
    let target = verify_write_target(root, full)?;
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
        let canon_dir = dir.canonicalize()?;
        if !canon_dir.starts_with(root) {
            bail!(
                "`{}` is outside the working directory {}",
                shown(root, &target),
                root.display()
            );
        }
    }
    let target = verify_write_target(root, &target)?;
    std::fs::write(&target, content)?;
    Ok(format!(
        "wrote {} ({} bytes)",
        shown(root, &target),
        content.len()
    ))
}

/// `edit_file`, after approval.
pub fn edit_file(root: &Path, full: &Path, args: &Value) -> Result<String> {
    let old = args["old_text"]
        .as_str()
        .context("`old_text` is required")?;
    let new = args["new_text"]
        .as_str()
        .context("`new_text` is required")?;
    if old.is_empty() {
        bail!("`old_text` is empty; use write_file to create a file");
    }
    let target = verify_write_target(root, full)?;
    let text = read_text(&target)?;
    let n = text.matches(old).count();
    let all = args["replace_all"].as_bool().unwrap_or(false);
    match (n, all) {
        (0, _) => bail!("`old_text` was not found; read the file again and copy the text exactly"),
        (1, _) | (_, true) => {}
        (n, false) => {
            bail!("`old_text` matches {n} times; add more lines around it, or set replace_all")
        }
    }
    let target = verify_write_target(root, &target)?;
    std::fs::write(&target, text.replace(old, new))?;
    Ok(format!(
        "edited {} ({n} replacement(s))",
        shown(root, &target)
    ))
}

/// `list_dir`.
pub fn list_dir(root: &Path, args: &Value) -> Result<String> {
    let dir = resolve(root, args["path"].as_str().unwrap_or("."))?;
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .with_context(|| format!("cannot list {}", shown(root, &dir)))?
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() {
                format!("{name}/")
            } else {
                name
            }
        })
        .collect();
    names.sort();
    if names.is_empty() {
        return Ok("(empty directory)".to_owned());
    }
    Ok(cap(names.join("\n")))
}

/// Files under `dir`, with their paths relative to `dir`, sorted.
fn walk(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_WALK {
                return out;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()) {
                    stack.push(p);
                }
            } else if ft.is_file() {
                let rel = p
                    .strip_prefix(dir)
                    .map_or_else(|_| p.display().to_string(), |r| r.display().to_string());
                out.push((p, rel));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn glob(pattern: &str) -> Result<globset::GlobMatcher> {
    Ok(globset::GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .with_context(|| format!("bad glob `{pattern}`"))?
        .compile_matcher())
}

/// `find_files`.
pub fn find_files(root: &Path, args: &Value) -> Result<String> {
    let pattern = args["pattern"].as_str().context("`pattern` is required")?;
    let dir = resolve(root, args["path"].as_str().unwrap_or("."))?;
    let m = glob(pattern)?;
    let hits: Vec<String> = walk(&dir)
        .into_iter()
        .filter(|(p, rel)| !is_secret_path(root, p) && m.is_match(rel))
        .map(|(p, _)| shown(root, &p))
        .take(MAX_HITS + 1)
        .collect();
    if hits.is_empty() {
        return Ok(format!("no files match `{pattern}`"));
    }
    let more = hits.len() > MAX_HITS;
    let mut text = hits[..hits.len().min(MAX_HITS)].join("\n");
    if more {
        let _ = write!(text, "\n… more than {MAX_HITS} files; narrow the pattern");
    }
    Ok(text)
}

// --------------------------------------------------------- basic regex engine

const MAX_REGEX_DEPTH: usize = 64;
const MAX_REGEX_INSTS: usize = 4_096;
const MAX_REGEX_REPEAT: usize = 256;

#[derive(Debug, Clone)]
enum ClassItem {
    Ch(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
enum Inst {
    Char(char),
    Any,
    Class { neg: bool, items: Vec<ClassItem> },
    Start,
    End,
    WordBoundary(bool),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Char(char),
    Any,
    Class {
        neg: bool,
        items: Vec<ClassItem>,
    },
    Start,
    End,
    WordBoundary(bool),
    Seq(Vec<Self>),
    Alt(Vec<Self>),
    Repeat {
        node: Box<Self>,
        min: usize,
        max: Option<usize>,
    },
}

struct RegexParser {
    s: Vec<char>,
    pos: usize,
    depth: usize,
}

impl RegexParser {
    fn peek(&self) -> Option<char> {
        self.s.get(self.pos).copied()
    }

    fn alt(&mut self) -> Result<Ast> {
        self.depth += 1;
        if self.depth > MAX_REGEX_DEPTH {
            bail!("bad regex: nesting is too deep");
        }
        let res = (|| {
            let mut alts = vec![self.seq()?];
            while self.peek() == Some('|') {
                self.pos += 1;
                alts.push(self.seq()?);
            }
            Ok(if alts.len() == 1 {
                alts.pop().unwrap_or(Ast::Empty)
            } else {
                Ast::Alt(alts)
            })
        })();
        self.depth -= 1;
        res
    }

    fn seq(&mut self) -> Result<Ast> {
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            self.pos += 1;
            let atom = match c {
                '.' => Ast::Any,
                '^' => Ast::Start,
                '$' => Ast::End,
                '(' => {
                    if self.s.get(self.pos) == Some(&'?') && self.s.get(self.pos + 1) == Some(&':')
                    {
                        self.pos += 2;
                    }
                    let inner = self.alt()?;
                    if self.peek() != Some(')') {
                        bail!("bad regex: missing `)`");
                    }
                    self.pos += 1;
                    inner
                }
                '[' => self.class()?,
                '\\' => {
                    let e = self.peek().context("bad regex: trailing `\\`")?;
                    self.pos += 1;
                    match e {
                        'b' => Ast::WordBoundary(true),
                        'B' => Ast::WordBoundary(false),
                        't' => Ast::Char('\t'),
                        'n' => Ast::Char('\n'),
                        'r' => Ast::Char('\r'),
                        _ => match escape_class(e) {
                            Some(item) => Ast::Class {
                                neg: false,
                                items: vec![item],
                            },
                            None => Ast::Char(e),
                        },
                    }
                }
                '*' | '+' | '?' => bail!("bad regex: nothing to repeat before `{c}`"),
                _ => Ast::Char(c),
            };
            out.push(self.quantify(atom)?);
        }
        Ok(match out.len() {
            0 => Ast::Empty,
            1 => out.pop().unwrap_or(Ast::Empty),
            _ => Ast::Seq(out),
        })
    }

    fn quantify(&mut self, mut node: Ast) -> Result<Ast> {
        loop {
            let (min, max) = match self.peek() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                Some('{') => match self.braces()? {
                    Some(r) => r,
                    None => return Ok(node),
                },
                _ => return Ok(node),
            };
            self.pos += 1;
            if self.peek() == Some('?') {
                self.pos += 1;
            }
            if matches!(node, Ast::Start | Ast::End | Ast::WordBoundary(_)) {
                bail!("bad regex: cannot repeat an anchor");
            }
            node = Ast::Repeat {
                node: Box::new(node),
                min,
                max,
            };
        }
    }

    fn braces(&mut self) -> Result<Option<(usize, Option<usize>)>> {
        let Some(tail) = self.s.get(self.pos + 1..) else {
            return Ok(None);
        };
        let rest: String = tail.iter().collect();
        let Some(end) = rest.find('}') else {
            return Ok(None);
        };
        let body = &rest[..end];
        let parsed = match body.split_once(',') {
            None => body.parse::<usize>().ok().map(|n| (n, Some(n))),
            Some((a, "")) => a.parse::<usize>().ok().map(|n| (n, None)),
            Some((a, b)) => match (a.parse::<usize>().ok(), b.parse::<usize>().ok()) {
                (Some(min), Some(max)) => Some((min, Some(max))),
                _ => None,
            },
        };
        let Some((min, max)) = parsed else {
            return Ok(None);
        };
        if max.is_some_and(|mx| min > mx) {
            bail!("bad regex: invalid repetition bounds");
        }
        if min > MAX_REGEX_REPEAT || max.is_some_and(|mx| mx > MAX_REGEX_REPEAT) {
            bail!("bad regex: repetition count exceeds {MAX_REGEX_REPEAT}");
        }
        self.pos += 1 + body.chars().count();
        Ok(Some((min, max)))
    }

    fn class(&mut self) -> Result<Ast> {
        let neg = self.peek() == Some('^');
        if neg {
            self.pos += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = self.peek().context("bad regex: missing `]`")?;
            self.pos += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            let c = if c == '\\' {
                let e = self.peek().context("bad regex: missing `]`")?;
                self.pos += 1;
                if let Some(item) = escape_class(e) {
                    items.push(item);
                    continue;
                }
                match e {
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    _ => e,
                }
            } else {
                c
            };
            if self.peek() == Some('-') && self.s.get(self.pos + 1).is_some_and(|e| *e != ']') {
                let end = self.s.get(self.pos + 1).copied().unwrap_or(c);
                self.pos += 2;
                items.push(ClassItem::Range(c, end));
            } else {
                items.push(ClassItem::Ch(c));
            }
        }
        Ok(Ast::Class { neg, items })
    }
}

fn escape_class(e: char) -> Option<ClassItem> {
    Some(match e {
        'd' => ClassItem::Digit(true),
        'D' => ClassItem::Digit(false),
        'w' => ClassItem::Word(true),
        'W' => ClassItem::Word(false),
        's' => ClassItem::Space(true),
        'S' => ClassItem::Space(false),
        _ => return None,
    })
}

fn emit_ast(ast: &Ast, out: &mut Vec<Inst>) -> Result<()> {
    if out.len() >= MAX_REGEX_INSTS {
        bail!("bad regex: pattern is too complex");
    }
    match ast {
        Ast::Empty => {}
        Ast::Char(c) => out.push(Inst::Char(*c)),
        Ast::Any => out.push(Inst::Any),
        Ast::Class { neg, items } => out.push(Inst::Class {
            neg: *neg,
            items: items.clone(),
        }),
        Ast::Start => out.push(Inst::Start),
        Ast::End => out.push(Inst::End),
        Ast::WordBoundary(w) => out.push(Inst::WordBoundary(*w)),
        Ast::Seq(nodes) => {
            for n in nodes {
                emit_ast(n, out)?;
            }
        }
        Ast::Alt(alts) => {
            let mut jump_patches = Vec::with_capacity(alts.len().saturating_sub(1));
            for (idx, alt) in alts.iter().enumerate() {
                let is_last = idx + 1 == alts.len();
                if is_last {
                    emit_ast(alt, out)?;
                } else {
                    let split_pos = out.len();
                    out.push(Inst::Split(split_pos + 1, 0));
                    emit_ast(alt, out)?;
                    let jmp_pos = out.len();
                    out.push(Inst::Jump(0));
                    jump_patches.push(jmp_pos);
                    let next_branch = out.len();
                    out[split_pos] = Inst::Split(split_pos + 1, next_branch);
                }
            }
            let end = out.len();
            for jp in jump_patches {
                out[jp] = Inst::Jump(end);
            }
        }
        Ast::Repeat { node, min, max } => {
            for _ in 0..*min {
                emit_ast(node, out)?;
            }
            if let Some(mx) = max {
                for _ in *min..*mx {
                    let split_pos = out.len();
                    out.push(Inst::Split(split_pos + 1, 0));
                    emit_ast(node, out)?;
                    let after = out.len();
                    out[split_pos] = Inst::Split(split_pos + 1, after);
                }
            } else {
                let loop_start = out.len();
                out.push(Inst::Split(loop_start + 1, 0));
                emit_ast(node, out)?;
                out.push(Inst::Jump(loop_start));
                let after = out.len();
                out[loop_start] = Inst::Split(loop_start + 1, after);
            }
        }
    }
    Ok(())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn at_word_boundary(chars: &[char], pos: usize) -> bool {
    let left = pos
        .checked_sub(1)
        .and_then(|i| chars.get(i))
        .is_some_and(|&c| is_word_char(c));
    let right = chars.get(pos).is_some_and(|&c| is_word_char(c));
    left != right
}

fn char_eq(a: char, b: char, nocase: bool) -> bool {
    a == b || (nocase && a.to_lowercase().eq(b.to_lowercase()))
}

fn class_item_matches(item: &ClassItem, c: char, nocase: bool) -> bool {
    match item {
        ClassItem::Ch(x) => char_eq(*x, c, nocase),
        ClassItem::Range(a, b) => {
            (*a..=*b).contains(&c)
                || (nocase
                    && ((*a..=*b).contains(&c.to_ascii_lowercase())
                        || (*a..=*b).contains(&c.to_ascii_uppercase())))
        }
        ClassItem::Digit(on) => c.is_ascii_digit() == *on,
        ClassItem::Word(on) => is_word_char(c) == *on,
        ClassItem::Space(on) => c.is_whitespace() == *on,
    }
}

fn inst_matches(inst: &Inst, c: char, nocase: bool) -> bool {
    match inst {
        Inst::Char(x) => char_eq(*x, c, nocase),
        Inst::Any => c != '\n',
        Inst::Class { neg, items } => {
            items.iter().any(|it| class_item_matches(it, c, nocase)) != *neg
        }
        _ => false,
    }
}

struct NfaRunner<'a> {
    insts: &'a [Inst],
    chars: &'a [char],
    seen: Vec<usize>,
    gen_id: usize,
}

impl NfaRunner<'_> {
    fn add_state(&mut self, start_pc: usize, pos: usize, list: &mut Vec<usize>) {
        let mut stack = vec![start_pc];
        while let Some(pc) = stack.pop() {
            if pc >= self.insts.len() || self.seen[pc] == self.gen_id {
                continue;
            }
            self.seen[pc] = self.gen_id;
            match self.insts[pc] {
                Inst::Jump(target) => stack.push(target),
                Inst::Split(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Inst::Start => {
                    if pos == 0 {
                        stack.push(pc + 1);
                    }
                }
                Inst::End => {
                    if pos == self.chars.len() {
                        stack.push(pc + 1);
                    }
                }
                Inst::WordBoundary(want) => {
                    if at_word_boundary(self.chars, pos) == want {
                        stack.push(pc + 1);
                    }
                }
                Inst::Char(_) | Inst::Any | Inst::Class { .. } | Inst::Match => list.push(pc),
            }
        }
    }
}

/// Linear-time Thompson NFA regular expression matcher for `search_text`.
struct SimpleRegex {
    insts: Vec<Inst>,
    nocase: bool,
}

impl SimpleRegex {
    fn compile(pattern: &str, nocase: bool) -> Result<Self> {
        let mut parser = RegexParser {
            s: pattern.chars().collect(),
            pos: 0,
            depth: 0,
        };
        let ast = parser.alt()?;
        if parser.pos < parser.s.len() {
            bail!("bad regex: unmatched `)`");
        }
        let mut insts = Vec::new();
        emit_ast(&ast, &mut insts)?;
        insts.push(Inst::Match);
        Ok(Self { insts, nocase })
    }

    fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut curr = Vec::new();
        let mut next = Vec::new();
        let mut runner = NfaRunner {
            insts: &self.insts,
            chars: &chars,
            seen: vec![0usize; self.insts.len()],
            gen_id: 1,
        };
        runner.add_state(0, 0, &mut curr);
        for pos in 0..=chars.len() {
            if curr.iter().any(|&pc| matches!(self.insts[pc], Inst::Match)) {
                return true;
            }
            if pos == chars.len() {
                break;
            }
            let c = chars[pos];
            next.clear();
            runner.gen_id += 1;
            for &pc in &curr {
                if inst_matches(&self.insts[pc], c, self.nocase) {
                    runner.add_state(pc + 1, pos + 1, &mut next);
                }
            }
            runner.add_state(0, pos + 1, &mut next);
            std::mem::swap(&mut curr, &mut next);
        }
        false
    }
}

enum SearchMatcher {
    Literal(String),
    LiteralNoCase(String),
    Regex(SimpleRegex),
}

impl SearchMatcher {
    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Literal(needle) => line.contains(needle),
            Self::LiteralNoCase(needle) => line.to_lowercase().contains(needle),
            Self::Regex(re) => re.is_match(line),
        }
    }
}

/// `search_text`.
pub fn search_text(root: &Path, args: &Value) -> Result<String> {
    let query = args["query"].as_str().context("`query` is required")?;
    if query.is_empty() {
        bail!("`query` is empty");
    }
    let dir = resolve(root, args["path"].as_str().unwrap_or("."))?;
    let only = args["glob"].as_str().map(glob).transpose()?;
    let nocase = args["ignore_case"].as_bool().unwrap_or(false);
    let use_regex = args["regex"].as_bool().unwrap_or(false);
    let matcher = if use_regex {
        SearchMatcher::Regex(SimpleRegex::compile(query, nocase)?)
    } else if nocase {
        SearchMatcher::LiteralNoCase(query.to_lowercase())
    } else {
        SearchMatcher::Literal(query.to_owned())
    };
    // A file path searches that one file.
    let files = if dir.is_file() {
        vec![(dir.clone(), shown(root, &dir))]
    } else {
        walk(&dir)
            .into_iter()
            .filter(|(p, _)| !is_secret_path(root, p))
            .collect()
    };
    let mut out = String::new();
    let mut hits = 0;
    'files: for (p, rel) in files {
        if only.as_ref().is_some_and(|g| !g.is_match(&rel)) {
            continue;
        }
        let Ok(text) = read_text(&p) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if matcher.is_match(line) {
                hits += 1;
                if hits > MAX_HITS {
                    let _ = write!(out, "… more than {MAX_HITS} matches; narrow the search");
                    break 'files;
                }
                let line: String = line.chars().take(300).collect();
                let _ = writeln!(out, "{}:{}: {}", shown(root, &p), i + 1, line.trim_end());
            }
        }
    }
    if hits == 0 {
        return Ok(format!("no matches for `{query}`"));
    }
    Ok(cap(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn root() -> std::result::Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/main.rs"), "fn main() {\n    hello();\n}\n")?;
        std::fs::write(root.join("README.md"), "Hello world\n")?;
        Ok((dir, root))
    }

    #[test]
    fn paths_stay_inside_the_root() -> TestResult {
        let (_d, root) = root()?;
        assert!(resolve(&root, "src/main.rs").is_ok());
        assert!(resolve(&root, "new/dir/file.txt").is_ok());
        assert!(resolve(&root, "../x").is_err());
        assert!(resolve(&root, "src/../../x").is_err());
        assert!(resolve(&root, "/etc/hosts").is_err());
        let link = root.join("out");
        std::os::unix::fs::symlink("/tmp", &link)?;
        assert!(resolve(&root, "out/x").is_err());
        Ok(())
    }

    #[test]
    fn file_tools_read_find_search_and_edit() -> TestResult {
        let (_d, root) = root()?;
        let text = read_file(
            &root,
            &json!({ "path": "src/main.rs", "offset": 2, "limit": 1 }),
        )?;
        assert!(text.contains("     2\t    hello();"), "{text}");
        assert!(text.contains("lines 2-2 of 3"), "{text}");
        assert_eq!(
            find_files(&root, &json!({ "pattern": "**/*.rs" }))?,
            "src/main.rs"
        );
        let hits = search_text(&root, &json!({ "query": "hello", "ignore_case": true }))?;
        assert!(hits.contains("README.md:1: Hello world"), "{hits}");
        assert!(hits.contains("src/main.rs:2:"), "{hits}");
        let listing = list_dir(&root, &json!({}))?;
        assert_eq!(listing, "README.md\nsrc/");

        let args = json!({ "path": "src/main.rs", "old_text": "hello", "new_text": "bye" });
        let (full, what) = describe_write(&root, "edit_file", &args)?;
        assert_eq!(what, "edit src/main.rs");
        edit_file(&root, &full, &args)?;
        assert!(std::fs::read_to_string(&full)?.contains("bye();"));
        assert!(edit_file(&root, &full, &args).is_err());

        let args = json!({ "path": "docs/new.md", "content": "a\nb\n" });
        let (full, what) = describe_write(&root, "write_file", &args)?;
        assert_eq!(what, "create docs/new.md (2 lines)");
        write_file(&root, &full, &args)?;
        assert_eq!(std::fs::read_to_string(root.join("docs/new.md"))?, "a\nb\n");
        Ok(())
    }

    #[tokio::test]
    async fn speaks_mcp() -> TestResult {
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" } });
        let r = handle(&init, |_, _| async { Value::Null }).await;
        let r = r.ok_or("no reply")?;
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER);

        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(&note, |_, _| async { Value::Null }).await.is_none());

        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let r = handle(&list, |_, _| async { Value::Null })
            .await
            .ok_or("no reply")?;
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .ok_or("no tools")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"run_command") && names.contains(&"edit_file"));

        let call = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "list_dir", "arguments": { "path": "." } } });
        let r = handle(&call, |name, args| async move {
            tool_text(&format!("{name} {}", args["path"]), false)
        })
        .await
        .ok_or("no reply")?;
        assert_eq!(r["result"]["content"][0]["text"], "list_dir \".\"");

        let bad = json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" });
        let r = handle(&bad, |_, _| async { Value::Null })
            .await
            .ok_or("no reply")?;
        assert_eq!(r["error"]["code"], -32601);
        Ok(())
    }

    #[test]
    fn detects_secret_paths() {
        let root = Path::new("/proj");
        for secret in [
            "/proj/.env",
            "/proj/.env.production",
            "/proj/.npmrc",
            "/proj/.pypirc",
            "/proj/.netrc",
            "/proj/certs/server.pem",
            "/proj/private.key",
            "/proj/keystore.p12",
            "/proj/cert.PFX",
            "/proj/terraform.tfstate",
            "/proj/terraform.tfstate.backup",
            "/proj/id_rsa",
            "/proj/id_ed25519",
            "/proj/id_ecdsa",
            "/proj/secrets.yml",
            "/proj/deploy/secrets.yaml",
            "/proj/.xsh.toml",
            "/proj/.git/config",
            "/proj/.git/hooks",
            "/proj/.git/hooks/pre-commit",
            "/proj/.git/hooks/nested/run.sh",
        ] {
            assert!(is_secret_path(root, Path::new(secret)), "{secret}");
        }
        for ok in ["/proj/src/main.rs", "/proj/README.md", "/proj/config.toml"] {
            assert!(!is_secret_path(root, Path::new(ok)), "{ok}");
        }
    }

    #[test]
    fn find_files_skips_secret_paths_and_search_supports_regex() -> TestResult {
        let (_d, root) = root()?;
        std::fs::write(root.join(".env"), "SECRET=1\n")?;
        std::fs::write(root.join(".npmrc"), "//registry/:_authToken=abc\n")?;
        std::fs::write(root.join("secrets.yaml"), "token: xyz\n")?;
        std::fs::write(root.join(".xsh.toml"), "[ui]\ntheme = \"mono\"\n")?;

        let all = find_files(&root, &json!({ "pattern": "**/*" }))?;
        assert!(all.contains("src/main.rs"), "{all}");
        assert!(!all.contains(".env"), "{all}");
        assert!(!all.contains(".npmrc"), "{all}");
        assert!(!all.contains("secrets.yaml"), "{all}");
        assert!(!all.contains(".xsh.toml"), "{all}");

        let hits = search_text(&root, &json!({ "query": r"fn\s+main\(\)", "regex": true }))?;
        assert!(hits.contains("src/main.rs:1: fn main() {"), "{hits}");

        let ci_hits = search_text(
            &root,
            &json!({ "query": "^hello\\s+world$", "regex": true, "ignore_case": true }),
        )?;
        assert!(ci_hits.contains("README.md:1: Hello world"), "{ci_hits}");

        assert!(search_text(&root, &json!({ "query": "(unclosed", "regex": true })).is_err());

        let re = SimpleRegex::compile(r"\b(foo|bar){2,3}\b", false)?;
        assert!(re.is_match("xx foobar yy"));
        assert!(!re.is_match("xx foo yy"));
        let redos = SimpleRegex::compile("(a+)+b", false)?;
        assert!(!redos.is_match(&"a".repeat(60)));
        Ok(())
    }

    #[test]
    fn preview_write_diff_formats_edit_overwrite_and_new_file() -> TestResult {
        let (_d, root) = root()?;
        let edit_diff = preview_write_diff(
            &root,
            &json!({ "path": "src/main.rs", "old_text": "hello", "new_text": "bye" }),
        )
        .ok_or("no edit diff")?;
        assert!(edit_diff.contains("src/main.rs:2"), "{edit_diff}");
        assert!(edit_diff.contains("-    hello();"), "{edit_diff}");
        assert!(edit_diff.contains("+    bye();"), "{edit_diff}");

        let new_content = (1..=25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new_diff = preview_write_diff(
            &root,
            &json!({ "path": "docs/big.txt", "content": new_content }),
        )
        .ok_or("no new diff")?;
        assert!(new_diff.contains("+line 1"), "{new_diff}");
        assert!(new_diff.contains("more lines"), "{new_diff}");
        Ok(())
    }

    #[tokio::test]
    async fn read_line_capped_enforces_limit() -> TestResult {
        let mut ok_reader = BufReader::new(&b"hello\nworld\n"[..]);
        assert_eq!(
            read_line_capped(&mut ok_reader, 16).await?.as_deref(),
            Some("hello")
        );
        assert_eq!(
            read_line_capped(&mut ok_reader, 16).await?.as_deref(),
            Some("world")
        );
        assert_eq!(read_line_capped(&mut ok_reader, 16).await?, None);

        let mut big_reader = BufReader::new(&b"0123456789abcdef\n"[..]);
        assert!(read_line_capped(&mut big_reader, 8).await.is_err());
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        Ok(())
    }
}
