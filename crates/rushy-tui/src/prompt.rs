//! Prompt rendering: theme template plus bundle segments with priorities and
//! truncation.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ratatui::style::Color;
use ratatui::text::{Line, Span};
use rushy_bundles::Segment;

use crate::theme::{Theme, parse_color};

/// Placeholder values per segment name, such as `git` → `{branch: "main"}`.
pub type Values = BTreeMap<String, BTreeMap<String, String>>;

/// Fixed prompt fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptInput<'a> {
    /// User name.
    pub user: &'a str,
    /// Host name.
    pub host: &'a str,
    /// Display path (with `~`).
    pub path: &'a str,
    /// Last exit status; non-zero is shown as `[N] ` and colors the chevron.
    pub status: i32,
}

/// Rendering limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOpts {
    /// Maximum prompt width in columns.
    pub width: u16,
    /// Use `~` instead of `…` when cutting text.
    pub ascii: bool,
}

/// A run of prompt text with one color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// Text.
    pub text: String,
    /// Color.
    pub color: Color,
}

/// Display width of `text` in terminal columns (wide characters count 2).
pub(crate) fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn char_width(c: char) -> usize {
    display_width(c.encode_utf8(&mut [0u8; 4]))
}

/// Cuts `text` to `max` columns, ending with an ellipsis when cut. Wide
/// characters such as CJK count as two columns.
///
/// ```
/// assert_eq!(rushy_tui::truncate("feature/long-branch", 8, true), "feature~");
/// assert_eq!(rushy_tui::truncate("main", 8, true), "main");
/// ```
#[must_use]
pub fn truncate(text: &str, max: usize, ascii: bool) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    let mark = if ascii { '~' } else { '…' };
    let room = max.saturating_sub(1);
    let mut used = 0;
    let mut out: String = text
        .chars()
        .take_while(|&c| {
            used += char_width(c);
            used <= room
        })
        .collect();
    if max > 0 {
        out.push(mark);
    }
    out
}

enum Token {
    Lit(String),
    Field(String),
}

fn tokenize(format: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut lit = String::new();
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        let after = rest.get(open + 1..).unwrap_or_default();
        match after.find('}') {
            Some(close) => {
                lit.push_str(rest.get(..open).unwrap_or_default());
                if !lit.is_empty() {
                    out.push(Token::Lit(std::mem::take(&mut lit)));
                }
                out.push(Token::Field(
                    after.get(..close).unwrap_or_default().to_owned(),
                ));
                rest = after.get(close + 1..).unwrap_or_default();
            }
            None => break,
        }
    }
    lit.push_str(rest);
    if !lit.is_empty() {
        out.push(Token::Lit(lit));
    }
    out
}

fn fill(format: &str, values: &BTreeMap<String, String>) -> String {
    tokenize(format)
        .into_iter()
        .map(|t| match t {
            Token::Lit(s) => s,
            Token::Field(k) => values.get(&k).cloned().unwrap_or_default(),
        })
        .collect()
}

struct Item {
    piece: Piece,
    /// Priority of bundle segments; `None` for fixed text.
    priority: Option<u8>,
    is_path: bool,
    is_literal: bool,
}

/// Collapses consecutive spaces across adjacent piece boundaries so
/// `"{path} {git}{node}"` never renders `"  "` when a segment starts with a
/// leading space.
fn collapse_boundary_spaces(items: &mut Vec<Item>) {
    let mut prev_ended_space = false;
    let mut i = 0;
    while i < items.len() {
        if prev_ended_space && items[i].piece.text.starts_with(' ') {
            let trimmed = items[i].piece.text.trim_start_matches(' ');
            if trimmed.is_empty() {
                items.remove(i);
                continue;
            }
            items[i].piece.text = trimmed.to_owned();
        }
        prev_ended_space = items[i].piece.text.ends_with(' ');
        i += 1;
    }
}

/// Colors the prompt chevron (`❯` or `>`) in the trailing literal piece with
/// `error_color` so failed commands are visible even when `{status}` is not in
/// `prompt.format`.
fn color_error_chevron(items: Vec<Item>, error_color: Color) -> Vec<Piece> {
    let idx = items
        .iter()
        .rposition(|it| it.is_literal && it.piece.text.chars().any(|c| matches!(c, '❯' | '>')));
    let mut pieces: Vec<Piece> = items.into_iter().map(|i| i.piece).collect();
    let Some(idx) = idx else {
        return pieces;
    };
    let text = pieces[idx].text.clone();
    let base_color = pieces[idx].color;
    let Some((byte_idx, ch)) = text
        .char_indices()
        .rev()
        .find(|&(_, c)| matches!(c, '❯' | '>'))
    else {
        return pieces;
    };
    let end = byte_idx + ch.len_utf8();
    let mut replacement = Vec::with_capacity(3);
    if byte_idx > 0 {
        replacement.push(Piece {
            text: text[..byte_idx].to_owned(),
            color: base_color,
        });
    }
    replacement.push(Piece {
        text: text[byte_idx..end].to_owned(),
        color: error_color,
    });
    if end < text.len() {
        replacement.push(Piece {
            text: text[end..].to_owned(),
            color: base_color,
        });
    }
    pieces.splice(idx..=idx, replacement);
    pieces
}

/// Renders the theme's prompt into colored pieces that fit `opts.width`.
///
/// Bundle segments without values are omitted. Consecutive spaces across
/// adjacent segments are collapsed. When `input.status != 0`, the trailing
/// prompt chevron (`❯` or `>`) is colored with `theme.error` even when
/// `{status}` is absent from `theme.prompt_format`. When the prompt is too
/// wide, the lowest-priority segments are dropped first (rightmost on a tie),
/// then the path is shortened from the left.
#[must_use]
pub fn render_prompt(
    theme: &Theme,
    input: &PromptInput<'_>,
    segments: &BTreeMap<String, Segment>,
    values: &Values,
    opts: RenderOpts,
) -> Vec<Piece> {
    let fg = theme.foreground;
    let mut items: Vec<Item> = Vec::new();
    let mut push =
        |text: String, color: Color, priority: Option<u8>, is_path: bool, is_lit: bool| {
            if !text.is_empty() {
                items.push(Item {
                    piece: Piece { text, color },
                    priority,
                    is_path,
                    is_literal: is_lit,
                });
            }
        };
    for token in tokenize(&theme.prompt_format) {
        match token {
            Token::Lit(s) => push(s, fg, None, false, true),
            Token::Field(name) => match name.as_str() {
                "user" => push(input.user.to_owned(), theme.prompt_user, None, false, false),
                "host" => push(input.host.to_owned(), fg, None, false, false),
                "path" => push(input.path.to_owned(), theme.prompt_path, None, true, false),
                "status" if input.status != 0 => {
                    push(
                        format!("[{}] ", input.status),
                        theme.error,
                        None,
                        false,
                        false,
                    );
                }
                other => {
                    if let (Some(seg), Some(vals)) = (segments.get(other), values.get(other)) {
                        let mut text = fill(&seg.format, vals);
                        if let Some(max) = seg.max_width {
                            text = truncate(&text, usize::from(max), opts.ascii);
                        }
                        let color = parse_color(&seg.color).unwrap_or(fg);
                        push(text, color, Some(seg.priority), false, false);
                    }
                }
            },
        }
    }
    collapse_boundary_spaces(&mut items);

    let width = usize::from(opts.width);
    let total = |items: &[Item]| {
        items
            .iter()
            .map(|i| display_width(&i.piece.text))
            .sum::<usize>()
    };
    while total(&items) > width {
        let drop = items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| it.priority.map(|p| (p, std::cmp::Reverse(i))))
            .min()
            .map(|(_, std::cmp::Reverse(i))| i);
        match drop {
            Some(i) => {
                items.remove(i);
                collapse_boundary_spaces(&mut items);
            }
            None => break,
        }
    }
    let over = total(&items).saturating_sub(width);
    if over > 0 {
        if let Some(item) = items.iter_mut().find(|i| i.is_path) {
            // Keep the end of the path in `target` columns, one of them
            // taken by the mark.
            let target = display_width(&item.piece.text).saturating_sub(over).max(1);
            let mark = if opts.ascii { '~' } else { '…' };
            let mut used = 1;
            let mut tail: Vec<char> = item
                .piece
                .text
                .chars()
                .rev()
                .take_while(|&c| {
                    used += char_width(c);
                    used <= target
                })
                .collect();
            tail.push(mark);
            item.piece.text = tail.into_iter().rev().collect();
        }
    }
    if input.status != 0 && !theme.plain {
        color_error_chevron(items, theme.error)
    } else {
        items.into_iter().map(|i| i.piece).collect()
    }
}

/// Joins pieces into plain text.
#[must_use]
pub fn plain(pieces: &[Piece]) -> String {
    pieces.iter().map(|p| p.text.as_str()).collect()
}

fn sgr(color: Color) -> Option<String> {
    Some(match color {
        Color::Reset => return None,
        Color::Black => "30".into(),
        Color::Red => "31".into(),
        Color::Green => "32".into(),
        Color::Yellow => "33".into(),
        Color::Blue => "34".into(),
        Color::Magenta => "35".into(),
        Color::Cyan => "36".into(),
        Color::Gray => "37".into(),
        Color::DarkGray => "90".into(),
        Color::LightRed => "91".into(),
        Color::LightGreen => "92".into(),
        Color::LightYellow => "93".into(),
        Color::LightBlue => "94".into(),
        Color::LightMagenta => "95".into(),
        Color::LightCyan => "96".into(),
        Color::White => "97".into(),
        Color::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
        Color::Indexed(i) => format!("38;5;{i}"),
    })
}

/// Joins pieces into text with ANSI foreground colors, for line editors that
/// take a prompt string. Pieces with the terminal's default color get no
/// escape codes.
///
/// ```
/// use ratatui::style::Color;
/// let p = [rushy_tui::Piece { text: "hi".into(), color: Color::Rgb(1, 2, 3) }];
/// assert_eq!(rushy_tui::to_ansi(&p), "\x1b[38;2;1;2;3mhi\x1b[0m");
/// ```
#[must_use]
pub fn to_ansi(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|p| match sgr(p.color) {
            Some(code) => format!("\x1b[{code}m{}\x1b[0m", p.text),
            None => p.text.clone(),
        })
        .collect()
}

/// Converts pieces to a styled line.
#[must_use]
pub fn to_line(theme: &Theme, pieces: &[Piece]) -> Line<'static> {
    Line::from(
        pieces
            .iter()
            .map(|p| Span::styled(p.text.clone(), theme.style(p.color)))
            .collect::<Vec<_>>(),
    )
}

const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(1);
const GIT_DIRTY_CACHE_TTL: Duration = Duration::from_secs(2);
const MAX_GIT_CACHE_ENTRIES: usize = 64;
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
const VERSION_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_VERSION_CACHE_ENTRIES: usize = 64;

#[derive(Debug, Clone)]
struct CachedGitDirty {
    marker: String,
    index_mtime: Option<SystemTime>,
    checked_at: Instant,
}

static GIT_DIRTY_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedGitDirty>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
struct CachedVersion {
    version: String,
    binary_mtime: Option<SystemTime>,
    checked_at: Instant,
}

static VERSION_CACHE: LazyLock<Mutex<HashMap<(String, String), CachedVersion>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn binary_mtime(program: &str, path_env: &str) -> Option<SystemTime> {
    use std::os::unix::fs::PermissionsExt;
    for dir in std::env::split_paths(OsStr::new(path_env)) {
        let candidate = dir.join(program);
        if let Ok(meta) = candidate.metadata()
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return meta.modified().ok();
        }
    }
    None
}

async fn run_with_timeout_async(
    program: &str,
    args: &[&str],
    cwd: &Path,
    path_env: &str,
    limit: Duration,
) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if !path_env.is_empty() {
        cmd.env("PATH", path_env);
    }
    let out = tokio::time::timeout(limit, cmd.output()).await.ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn run_with_timeout(
    program: &str,
    args: &[&str],
    cwd: &Path,
    path_env: &str,
    limit: Duration,
) -> Option<String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(run_with_timeout_async(program, args, cwd, path_env, limit))
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        rt.block_on(run_with_timeout_async(program, args, cwd, path_env, limit))
    }
}

fn cached_tool_version(
    program: &str,
    cwd: &Path,
    path_env: &str,
    parse: fn(&str) -> Option<String>,
) -> Option<String> {
    let mtime = binary_mtime(program, path_env);
    let key = (program.to_owned(), path_env.to_owned());
    if let Ok(guard) = VERSION_CACHE.lock()
        && let Some(entry) = guard.get(&key)
        && entry.checked_at.elapsed() < VERSION_CACHE_TTL
        && entry.binary_mtime == mtime
    {
        return Some(entry.version.clone());
    }
    let out = run_with_timeout(program, &["--version"], cwd, path_env, VERSION_TIMEOUT)?;
    let version = parse(&out)?;
    if let Ok(mut guard) = VERSION_CACHE.lock() {
        if guard.len() >= MAX_VERSION_CACHE_ENTRIES && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(
            key,
            CachedVersion {
                version: version.clone(),
                binary_mtime: mtime,
                checked_at: Instant::now(),
            },
        );
    }
    Some(version)
}

fn git_dir_and_branch(cwd: &Path) -> Option<(PathBuf, String)> {
    let dot_git = cwd
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|p| p.exists())?;
    let git_dir = if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let rel = text.trim().strip_prefix("gitdir:")?.trim();
        dot_git.parent()?.join(rel)
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let branch = match head.strip_prefix("ref: refs/heads/") {
        Some(branch) => branch.to_owned(),
        None => head.chars().take(7).collect(),
    };
    Some((git_dir, branch))
}

fn cached_git_dirty(git_dir: &Path, cwd: &Path, path_env: &str) -> String {
    let index_mtime = std::fs::metadata(git_dir.join("index"))
        .ok()
        .and_then(|m| m.modified().ok());
    if let Ok(guard) = GIT_DIRTY_CACHE.lock()
        && let Some(entry) = guard.get(git_dir)
        && entry.checked_at.elapsed() < GIT_DIRTY_CACHE_TTL
        && entry.index_mtime == index_mtime
    {
        return entry.marker.clone();
    }
    let marker = match run_with_timeout(
        "git",
        &["--no-optional-locks", "status", "--porcelain"],
        cwd,
        path_env,
        GIT_STATUS_TIMEOUT,
    ) {
        Some(out) if !out.is_empty() => "*".to_owned(),
        Some(_) => String::new(),
        None => "?".to_owned(),
    };
    if let Ok(mut guard) = GIT_DIRTY_CACHE.lock() {
        if guard.len() >= MAX_GIT_CACHE_ENTRIES && !guard.contains_key(git_dir) {
            guard.clear();
        }
        guard.insert(
            git_dir.to_path_buf(),
            CachedGitDirty {
                marker: marker.clone(),
                index_mtime,
                checked_at: Instant::now(),
            },
        );
    }
    marker
}

/// Placeholder values for the built-in segments `git`, `node`, and `python`,
/// resolving tools using `path_env` (the shell's `PATH`) and caching `node`
/// and `python3` versions by `(tool, PATH)` and binary mtime.
///
/// This reads files and may run short commands, so call it from
/// `spawn_blocking`. Returns `None` for other segments or when the tool is
/// missing.
#[must_use]
pub fn segment_values_with_path(
    name: &str,
    cwd: &Path,
    path_env: &str,
) -> Option<BTreeMap<String, String>> {
    let mut v = BTreeMap::new();
    match name {
        "git" => {
            let (git_dir, branch) = git_dir_and_branch(cwd)?;
            v.insert("branch".to_owned(), branch);
            v.insert(
                "dirty".to_owned(),
                cached_git_dirty(&git_dir, cwd, path_env),
            );
        }
        "node" => {
            let version = cached_tool_version("node", cwd, path_env, |out| {
                Some(out.trim_start_matches('v').to_owned())
            })?;
            v.insert("version".to_owned(), version);
        }
        "python" => {
            let version = cached_tool_version("python3", cwd, path_env, |out| {
                out.split_whitespace().last().map(str::to_owned)
            })?;
            v.insert("version".to_owned(), version);
        }
        _ => return None,
    }
    Some(v)
}

/// Placeholder values for the built-in segments `git`, `node`, and `python`,
/// using the current process `PATH`.
///
/// Prefer [`segment_values_with_path`] when the shell's `PATH` may differ from
/// the process environment.
#[must_use]
pub fn segment_values(name: &str, cwd: &Path) -> Option<BTreeMap<String, String>> {
    let path_env = std::env::var("PATH").unwrap_or_default();
    segment_values_with_path(name, cwd, &path_env)
}
