//! The interactive prompt: line editing, multi-line input, completion,
//! `Ctrl-R` fuzzy history, `Ctrl-K` palette, and the AI key bindings.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use nu_ansi_term::Style;
use ratatui::crossterm::terminal::{disable_raw_mode, size};
use reedline::{
    ColumnarMenu, Completer, CompletionResult, EditCommand, Emacs, FileBackedHistory, Highlighter,
    Hinter, History, HistoryItem, KeyCode, KeyModifiers, MenuBuilder, Osc133Markers, Osc633Markers,
    Prompt, PromptEditMode, PromptHistorySearch, PromptViMode, Reedline, ReedlineEvent,
    ReedlineMenu, SearchQuery, Signal, Span, StyledText, Suggestion, ValidationResult, Validator,
    Vi, default_emacs_keybindings, default_vi_insert_keybindings, default_vi_normal_keybindings,
    default_vi_visual_keybindings,
};
use rushy_core::parser;
use rushy_core::{Flow, JobState};
use rushy_tui::palette::{Item, Kind, PaletteOutcome};
use rushy_tui::{
    ConfigWatcher, Palette, PromptInput, RenderOpts, Values, plain, render_prompt,
    run_palette_action, segment_values_with_path, to_ansi,
};
use tokio::sync::mpsc;

use crate::app::{App, CompData, display_path};
use crate::cmds::{self, Choice};
use crate::exec::execute as run_line;
use crate::highlight;
use crate::look::{self, Look};
use crate::man::ManCache;
use crate::term;

const SEARCH: &str = "xsh:search";
const PALETTE: &str = "xsh:palette";
const AI_SUGGEST: &str = "xsh:ai-suggest";
const AI_AGENT: &str = "xsh:ai-agent";
const AI_AUTOPILOT: &str = "xsh:ai-autopilot";
const AI_FIX: &str = "xsh:ai-fix";
const MENU: &str = "completion_menu";
const MAX_SUGGESTIONS: usize = 200;

/// Short-TTL directory listing cache so keystroke hints and syntax highlighting
/// do not invoke `read_dir` + per-entry `stat()` on every keystroke.
struct CachedDir {
    mtime: Option<SystemTime>,
    cached_at: Instant,
    entries: Arc<Vec<(String, bool)>>,
}

const DIR_CACHE_TTL: Duration = Duration::from_millis(500);
const DIR_CACHE_MAX: usize = 32;

static DIR_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedDir>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_dir_entries(root: &Path) -> Option<Arc<Vec<(String, bool)>>> {
    let mtime = std::fs::metadata(root).ok().and_then(|m| m.modified().ok());
    if let Ok(guard) = DIR_CACHE.lock()
        && let Some(hit) = guard.get(root)
        && hit.cached_at.elapsed() < DIR_CACHE_TTL
        && hit.mtime == mtime
    {
        return Some(Arc::clone(&hit.entries));
    }
    let rd = std::fs::read_dir(root).ok()?;
    let mut all: Vec<(String, bool)> = rd
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e
                .file_type()
                .is_ok_and(|ft| ft.is_dir() || (ft.is_symlink() && e.path().is_dir()));
            (name, is_dir)
        })
        .collect();
    all.sort();
    let entries = Arc::new(all);
    if let Ok(mut guard) = DIR_CACHE.lock() {
        if guard.len() >= DIR_CACHE_MAX {
            guard.clear();
        }
        guard.insert(
            root.to_path_buf(),
            CachedDir {
                mtime,
                cached_at: Instant::now(),
                entries: Arc::clone(&entries),
            },
        );
    }
    Some(entries)
}

/// Complete when the parser needs no more input: an unclosed quote or a
/// trailing `\` makes the editor start a new line instead of submitting.
struct ShellValidator {
    data: Arc<RwLock<CompData>>,
}

impl Validator for ShellValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        let aliases = self
            .data
            .read()
            .map_or_else(|_| BTreeMap::new(), |d| d.aliases.clone());
        match parser::parse_program(line, &aliases) {
            Err(rushy_core::Error::Incomplete) => ValidationResult::Incomplete,
            _ => ValidationResult::Complete,
        }
    }
}

/// Characters that end a word outside quotes.
const BREAK: &[char] = &['|', '&', ';', '<', '>', '(', ')'];

/// Whether `word` is one of `|`, `&&`, `;`, or `>>`.
fn is_operator(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| "|&;<>".contains(c))
}

/// Whether `word` is a redirection operator (its following word is a file/fd
/// target, NOT a command name).
fn is_redirect_op(word: &str) -> bool {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit());
    matches!(
        rest,
        "<" | ">" | ">>" | "<>" | ">|" | "&>" | "&>>" | "<<" | "<<-" | "<<<" | ">&" | "<&"
    ) || rest.starts_with(">&")
        || rest.starts_with("<&")
}

/// Whether `word` sets a variable, as in `FOO=bar cmd`.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The word that ends at `pos`: the text to match against, the span that a
/// suggestion replaces, and whether the word sits inside an unclosed quote.
/// For a quote only its contents are completed, so the quote stays in place.
fn word_at(line: &str, pos: usize) -> (String, Span, bool) {
    let head = line.get(..pos).unwrap_or(line);
    let mut word: Option<usize> = None;
    let mut quote: Option<char> = None;
    for (i, c) in head.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                word.get_or_insert(i);
            }
            None if c.is_whitespace() || BREAK.contains(&c) => word = None,
            None => {
                word.get_or_insert(i);
            }
        }
    }
    let start = word.unwrap_or(head.len());
    let quoted = quote.is_some() && head[start..].starts_with(['\'', '"']);
    let from = if quoted { start + 1 } else { start };
    (
        head[from..].to_owned(),
        Span {
            start: from,
            end: head.len(),
        },
        quote.is_some(),
    )
}

/// The words of `text`; an operator such as `|` is an item of its own and
/// quotes are dropped.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() || BREAK.contains(&c) => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                if !c.is_whitespace() {
                    out.push(c.to_string());
                }
            }
            Some(_) | None => word.push(c),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Escapes the characters the parser would otherwise read as syntax, so a
/// file called `a b` is inserted as `a\ b`.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if " \t'\"\\$&|;<>()*?[]{}!#~`".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The `items` whose key starts with `typed`; with `fuzzy`, the ones that
/// match it fuzzily instead, best first: `dwn` finds `Downloads`, `--nv`
/// finds `--no-verify`.
///
/// The completer asks for fuzzy matches only when no prefix match of any
/// kind exists, so `Tab` still completes a unique prefix at once.
fn pick_words<'a, T>(
    items: &'a [T],
    key: impl Fn(&T) -> &str,
    typed: &str,
    fuzzy: bool,
) -> Vec<&'a T> {
    if !fuzzy {
        return items.iter().filter(|i| key(i).starts_with(typed)).collect();
    }
    if typed.is_empty() {
        return Vec::new();
    }
    let keys: Vec<&str> = items.iter().map(&key).collect();
    rushy_history::fuzzy::rank_literal(typed, &keys)
        .into_iter()
        .filter_map(|i| items.get(i))
        .collect()
}

fn suggestion(value: String, span: Span) -> Suggestion {
    Suggestion {
        value,
        span,
        append_whitespace: true,
        ..Suggestion::default()
    }
}

fn suggestion_raw(value: String, span: Span, append_whitespace: bool) -> Suggestion {
    Suggestion {
        value,
        span,
        append_whitespace,
        ..Suggestion::default()
    }
}

/// Commands: built-ins, aliases, bundle commands, and `PATH` executables.
fn command_matches(data: &CompData, prefix: &str, span: Span, fuzzy: bool) -> Vec<Suggestion> {
    let mut seen = HashSet::new();
    let all: Vec<&String> = data
        .commands
        .iter()
        .chain(&data.path_commands)
        .filter(|c| seen.insert(c.as_str()))
        .collect();
    pick_words(&all, |c| c.as_str(), prefix, fuzzy)
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|c| suggestion((*c).clone(), span))
        .collect()
}

/// First-argument candidates of `cmd` from the active bundles.
fn sub_matches(
    data: &CompData,
    cmd: &str,
    prefix: &str,
    span: Span,
    fuzzy: bool,
) -> Vec<Suggestion> {
    data.subs.get(cmd).map_or_else(Vec::new, |subs| {
        pick_words(subs, String::as_str, prefix, fuzzy)
            .into_iter()
            .take(MAX_SUGGESTIONS)
            .map(|s| suggestion(s.clone(), span))
            .collect()
    })
}

/// A single `read_dir` snapshot used for exact, case-insensitive, and fuzzy
/// file completion without rescanning the directory three times.
struct DirEntries<'a> {
    dir: &'a str,
    base: &'a str,
    all: Vec<(String, bool)>,
}

impl<'a> DirEntries<'a> {
    fn read(data: &CompData, home: Option<&str>, prefix: &'a str) -> Option<Self> {
        let cut = prefix.rfind(['/', '\\']).map_or(0, |i| i + 1);
        let (dir, base) = prefix.split_at(cut);
        let root = match (dir.strip_prefix('~'), home) {
            (Some(rest), Some(h)) => {
                std::path::Path::new(h).join(rest.trim_start_matches(['/', '\\']))
            }
            _ if dir.is_empty() => data.cwd.clone(),
            _ => data.cwd.join(dir),
        };
        let cached = cached_dir_entries(&root)?;
        let show_hidden = base.starts_with('.');
        let all: Vec<(String, bool)> = cached
            .iter()
            .filter(|(name, _)| !name.starts_with('.') || show_hidden)
            .cloned()
            .collect();
        Some(Self { dir, base, all })
    }

    fn format(
        &self,
        names: impl Iterator<Item = (String, bool)>,
        span: Span,
        quoted: bool,
        dirs_only: bool,
    ) -> Vec<Suggestion> {
        names
            .filter(|(_, is_dir)| !dirs_only || *is_dir)
            .take(MAX_SUGGESTIONS)
            .map(|(name, is_dir)| {
                let value = format!("{}{name}{}", self.dir, if is_dir { "/" } else { "" });
                let text = if quoted { value } else { escape(&value) };
                suggestion_raw(text, span, !is_dir && !quoted)
            })
            .collect()
    }

    fn exact(&self, span: Span, quoted: bool, dirs_only: bool) -> Vec<Suggestion> {
        self.format(
            self.all
                .iter()
                .filter(|(name, _)| name.starts_with(self.base))
                .cloned(),
            span,
            quoted,
            dirs_only,
        )
    }

    fn case_insensitive(&self, span: Span, quoted: bool, dirs_only: bool) -> Vec<Suggestion> {
        let lower = self.base.to_lowercase();
        self.format(
            self.all
                .iter()
                .filter(|(name, _)| name.to_lowercase().starts_with(&lower))
                .cloned(),
            span,
            quoted,
            dirs_only,
        )
    }

    fn fuzzy(&self, span: Span, quoted: bool, dirs_only: bool) -> Vec<Suggestion> {
        if self.base.is_empty() {
            return Vec::new();
        }
        let keys: Vec<&str> = self.all.iter().map(|(name, _)| name.as_str()).collect();
        let matched = rushy_history::fuzzy::rank_literal(self.base, &keys)
            .into_iter()
            .filter_map(|i| self.all.get(i).cloned());
        self.format(matched, span, quoted, dirs_only)
    }
}

/// Arguments that depend on the command: SSH hosts, `make` targets,
/// `npm run` scripts, git branches, and `xsh config` keys. Those that start
/// with `prefix`; with `fuzzy`, those that match it fuzzily.
fn context_matches(
    data: &CompData,
    args: &[&String],
    prefix: &str,
    fuzzy: bool,
) -> Option<Vec<String>> {
    // After `--`, the user is completing file paths (e.g. `git checkout -- file`).
    if args.iter().skip(1).any(|a| a.as_str() == "--") {
        return None;
    }
    let cmd = args.first()?.as_str();
    let sub = args.get(1).map(|s| s.as_str());
    let list = match (cmd, sub) {
        ("ssh" | "scp" | "sftp" | "mosh" | "ping" | "telnet" | "rsync", _) => data.hosts.clone(),
        ("make", _) => make_targets(&data.cwd),
        ("npm" | "pnpm" | "yarn" | "bun", Some("run")) if args.len() == 2 => npm_scripts(&data.cwd),
        (
            "git",
            Some(
                "checkout" | "switch" | "merge" | "rebase" | "branch" | "diff" | "log"
                | "cherry-pick",
            ),
        ) => git_branches(&data.cwd),
        ("config", Some("get" | "set" | "unset")) if args.len() == 2 => {
            rushy_config::keys().unwrap_or_default()
        }
        ("theme", _) if args.len() == 1 => data.themes.clone(),
        ("bundle", Some("remove" | "info" | "update")) if args.len() == 2 => data.bundles.clone(),
        ("unset" | "export", _) => data.vars.clone(),
        _ => return None,
    };
    let out: Vec<String> = pick_words(&list, String::as_str, prefix, fuzzy)
        .into_iter()
        .cloned()
        .collect();
    (!out.is_empty()).then_some(out)
}

/// The modes of `ai`, with what each one does.
const AI_MODES: &[(&str, &str)] = &[
    (
        "agent",
        "xsh agent: works towards a goal, one approved command at a time",
    ),
    ("chat", "interactive multi-turn AI chat"),
    (
        "claude",
        "Claude Code as the agent, with only the xsh tools",
    ),
    ("explain", "explain a command in plain English"),
    ("fix", "suggest a fix for the last failed command"),
    ("suggest", "turn a description into a command"),
    ("status", "show the provider and model"),
];

/// Models that `ai claude --model` accepts: Claude Code aliases first.
const CLAUDE_MODELS: &[(&str, &str)] = &[
    ("opus", "Claude Code alias: the latest Opus"),
    ("sonnet", "Claude Code alias: the latest Sonnet"),
    ("haiku", "Claude Code alias: the latest Haiku"),
    ("claude-sonnet-4-20250514", "Claude Sonnet 4"),
    ("claude-opus-4-20250514", "Claude Opus 4"),
    ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
];

/// Models pulled into the local Ollama store, as `name:tag`.
fn ollama_models(home: Option<&str>) -> Vec<String> {
    let Some(home) = home else {
        return Vec::new();
    };
    let lib =
        std::path::Path::new(home).join(".ollama/models/manifests/registry.ollama.ai/library");
    let mut out = Vec::new();
    for model in std::fs::read_dir(lib).into_iter().flatten().flatten() {
        let name = model.file_name().to_string_lossy().into_owned();
        for tag in std::fs::read_dir(model.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            out.push(format!("{name}:{}", tag.file_name().to_string_lossy()));
        }
    }
    out.sort();
    out
}

/// `(model, description)` for `ai --model`: the configured model first, then
/// the known models of the configured provider (and local Ollama models).
fn ai_models(data: &CompData, home: Option<&str>, claude: bool) -> Vec<(String, String)> {
    if claude {
        return CLAUDE_MODELS
            .iter()
            .map(|(m, d)| ((*m).to_owned(), (*d).to_owned()))
            .collect();
    }
    let cfg = rushy_ai::AiConfig::load(&data.ai_file).unwrap_or_default();
    let provider = cfg.default.provider.clone();
    let current = cfg.model(&provider);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |m: String, d: String| {
        if !m.is_empty() && !out.iter().any(|(x, _)| *x == m) {
            out.push((m, d));
        }
    };
    add(current, format!("{provider} (configured)"));
    for m in rushy_ai::known_models(&provider) {
        add((*m).to_owned(), provider.clone());
    }
    if provider == "ollama" {
        for m in ollama_models(home) {
            add(m, "ollama (installed)".to_owned());
        }
    }
    out
}

/// Completions for `ai`: its modes, its flags, and the value of `--model`.
fn ai_matches(
    data: &CompData,
    home: Option<&str>,
    args: &[&String],
    prefix: &str,
    span: Span,
    fuzzy: bool,
) -> Option<Vec<Suggestion>> {
    let with = |(v, d): (String, String)| Suggestion {
        description: Some(d),
        ..suggestion(v, span)
    };
    let rest = args.get(1..).unwrap_or_default();
    // The mode is the first word that is not a flag or the value of `--model`.
    let mut mode = None;
    let mut i = 0;
    while let Some(w) = rest.get(i) {
        if *w == "--model" {
            i += 2;
            continue;
        }
        if !w.starts_with('-') {
            mode = Some(w.as_str());
            break;
        }
        i += 1;
    }
    let claude = mode == Some("claude");
    let list: Vec<(String, String)> = if args.last().is_some_and(|w| *w == "--model") {
        ai_models(data, home, claude)
    } else if prefix.starts_with('-') {
        let mut flags = vec![(
            "--model".to_owned(),
            "model for this command only".to_owned(),
        )];
        if matches!(mode, Some("agent" | "claude")) {
            flags.push((
                "--auto".to_owned(),
                "autopilot: no questions; the safety checks stay on".to_owned(),
            ));
        }
        flags.push(("--help".to_owned(), "show help".to_owned()));
        flags
    } else if mode.is_none() {
        AI_MODES
            .iter()
            .map(|(m, d)| ((*m).to_owned(), (*d).to_owned()))
            .collect()
    } else {
        return None;
    };
    let out: Vec<Suggestion> = pick_words(&list, |(v, _)| v.as_str(), prefix, fuzzy)
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .cloned()
        .map(with)
        .collect();
    (!out.is_empty()).then_some(out)
}

/// Rule names in the `Makefile` of `cwd`.
fn make_targets(cwd: &std::path::Path) -> Vec<String> {
    let Some(text) = ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .find_map(|f| std::fs::read_to_string(cwd.join(f)).ok())
    else {
        return Vec::new();
    };
    let mut out: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with(['\t', ' ', '.', '#']))
        .filter_map(|l| {
            l.split_once(':')
                .filter(|(_, r)| !r.starts_with('='))
                .map(|(t, _)| t)
        })
        .flat_map(str::split_whitespace)
        .filter(|t| !t.contains(['$', '%', '=']))
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Keys of `scripts` in the `package.json` of `cwd`.
fn npm_scripts(cwd: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(cwd.join("package.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    val.get("scripts")
        .and_then(serde_json::Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// Resolves the common `.git` directory for `cwd`, handling both `.git`
/// directories and `.git` files used by worktrees and submodules.
fn resolve_git_dir(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let rel = text.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
            let git_dir = if std::path::Path::new(rel).is_absolute() {
                std::path::PathBuf::from(rel)
            } else {
                dir.join(rel)
            };
            let common = std::fs::read_to_string(git_dir.join("commondir"))
                .ok()
                .map(|s| {
                    let p = std::path::Path::new(s.trim());
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        git_dir.join(p)
                    }
                })
                .filter(|p| p.is_dir())
                .unwrap_or(git_dir);
            return common.is_dir().then_some(common);
        }
    }
    None
}

/// Local branches, remote branches, and tags of the git repository holding `cwd`.
fn git_branches(cwd: &std::path::Path) -> Vec<String> {
    let Some(git) = resolve_git_dir(cwd) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for subdir in ["refs/heads", "refs/remotes", "refs/tags"] {
        let base = git.join(subdir);
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if let Ok(rel) = p.strip_prefix(&base) {
                    let name = rel.to_string_lossy().replace('\\', "/");
                    if !(subdir == "refs/remotes" && name.ends_with("/HEAD")) {
                        out.push(name);
                    }
                }
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(git.join("packed-refs")) {
        for line in text.lines() {
            for prefix in [" refs/heads/", " refs/remotes/", " refs/tags/"] {
                if let Some((_, b)) = line.split_once(prefix)
                    && !(prefix == " refs/remotes/" && b.ends_with("/HEAD"))
                {
                    out.push(b.to_owned());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Gray text after the cursor: the newest history entry that starts with the
/// line, or else the first completion of the word being typed.
struct XshHinter {
    completer: ShellCompleter,
    style: Style,
    hint: String,
}

impl XshHinter {
    fn history_hint(line: &str, history: &dyn History) -> Option<String> {
        history
            .search(SearchQuery::last_with_prefix(
                line.to_owned(),
                history.session(),
            ))
            .ok()?
            .first()
            .and_then(|e| e.command_line.get(line.len()..).map(str::to_owned))
            .filter(|h| !h.is_empty())
    }

    fn completion_hint(&self, line: &str) -> Option<String> {
        let (prefix, span, _) = word_at(line, line.len());
        if prefix.is_empty() {
            return None;
        }
        let typed = line.get(span.start..)?;
        self.completer
            .complete_cached(line, line.len())
            .iter()
            .find_map(|s| s.value.strip_prefix(typed).map(str::to_owned))
            .filter(|h| !h.is_empty())
    }
}

impl Hinter for XshHinter {
    fn handle(
        &mut self,
        line: &str,
        pos: usize,
        history: &dyn History,
        use_ansi_coloring: bool,
        _cwd: &str,
    ) -> String {
        self.hint = if line.trim().is_empty() || pos != line.len() {
            String::new()
        } else {
            Self::history_hint(line, history)
                .or_else(|| self.completion_hint(line))
                .unwrap_or_default()
        };
        if use_ansi_coloring && !self.hint.is_empty() {
            self.style.paint(&self.hint).to_string()
        } else {
            self.hint.clone()
        }
    }

    fn complete_hint(&self) -> String {
        self.hint.clone()
    }

    fn next_hint_token(&self) -> String {
        // Leading spaces plus the next word, as Alt-F accepts it.
        let start = self.hint.len() - self.hint.trim_start().len();
        let end = self.hint[start..]
            .find(char::is_whitespace)
            .map_or(self.hint.len(), |i| start + i);
        self.hint[..end].to_owned()
    }
}

/// Completes commands, bundle subcommands, man-page options, and file names.
#[derive(Clone)]
struct ShellCompleter {
    data: Arc<RwLock<CompData>>,
    man: ManCache,
    /// The user's home directory, for `~` at the start of a path.
    home: Option<String>,
}

impl ShellCompleter {
    /// Options of `cmd` (or of its subcommand page) that start with `prefix`;
    /// with `fuzzy`, those that match it fuzzily.
    fn man_flags(
        &self,
        cmd: &str,
        sub: Option<&str>,
        prefix: &str,
        span: Span,
        fuzzy: bool,
        cached_only: bool,
    ) -> Vec<Suggestion> {
        let options = if cached_only {
            let Some(o) = self.man.get_cached(cmd, sub) else {
                return Vec::new();
            };
            o
        } else {
            self.man.load(cmd, sub)
        };
        let mut seen = HashSet::new();
        let unique: Vec<_> = options
            .iter()
            .filter(|o| seen.insert(o.flag.clone()))
            .collect();
        pick_words(&unique, |o| o.flag.as_str(), prefix, fuzzy)
            .into_iter()
            .take(MAX_SUGGESTIONS)
            .map(|o| Suggestion {
                description: (!o.help.is_empty()).then(|| o.help.clone()),
                ..suggestion(o.flag.clone(), span)
            })
            .collect()
    }

    /// Fast, non-blocking completion for keystroke hints: uses only in-memory
    /// cached data (commands, subcommands, variables, cached man flags) plus a
    /// single-pass exact file prefix lookup. Never spawns `man` or performs
    /// triple/fuzzy disk scans.
    fn complete_cached(&self, line: &str, pos: usize) -> Vec<Suggestion> {
        let (prefix, span, quoted) = word_at(line, pos);
        let Ok(data) = self.data.read() else {
            return Vec::new();
        };
        let typed = words(line.get(..span.start).unwrap_or_default());
        let stage = typed
            .iter()
            .rposition(|w| is_operator(w))
            .map_or(0, |i| i + 1);
        let args: Vec<&String> = typed[stage..]
            .iter()
            .filter(|w| !is_assignment(w))
            .collect();
        let found = if let Some(name) = prefix
            .strip_prefix("${")
            .or_else(|| prefix.strip_prefix('$'))
        {
            let open = prefix.starts_with("${");
            pick_words(&data.vars, String::as_str, name, false)
                .into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|v| {
                    suggestion(
                        if open {
                            format!("${{{v}}}")
                        } else {
                            format!("${v}")
                        },
                        span,
                    )
                })
                .collect()
        } else if prefix.starts_with('-') {
            let sub = args
                .get(1)
                .copied()
                .map(String::as_str)
                .filter(|s| !s.starts_with('-'));
            args.first().map_or_else(Vec::new, |cmd| {
                self.man_flags(cmd, sub, &prefix, span, false, true)
            })
        } else if args.is_empty() {
            command_matches(&data, &prefix, span, false)
        } else if args.len() == 1 {
            sub_matches(&data, args[0], &prefix, span, false)
        } else {
            Vec::new()
        };
        if !found.is_empty() || prefix.starts_with('-') {
            return found;
        }
        let cmd = args.first().map(|s| s.as_str()).unwrap_or_default();
        let dirs_only = matches!(cmd, "cd" | "pushd" | "rmdir");
        DirEntries::read(&data, self.home.as_deref(), &prefix)
            .map_or_else(Vec::new, |e| e.exact(span, quoted, dirs_only))
    }
}

impl Completer for ShellCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let (prefix, span, quoted) = word_at(line, pos);
        let Ok(data) = self.data.read() else {
            return CompletionResult::fresh(Vec::new());
        };
        // Only the words of the current pipeline stage count as arguments.
        let typed = words(line.get(..span.start).unwrap_or_default());
        let stage = typed
            .iter()
            .rposition(|w| is_operator(w))
            .map_or(0, |i| i + 1);
        let args: Vec<&String> = typed[stage..]
            .iter()
            .filter(|w| !is_assignment(w))
            .collect();
        let cmd = args.first().map(|s| s.as_str()).unwrap_or_default();
        // Exact matches first: the command's own words, then file names, then
        // file names in any case. Only when all of those find nothing, the
        // same again matched fuzzily.
        let dirs_only = matches!(cmd, "cd" | "pushd" | "rmdir");
        let home = self.home.as_deref();
        let mut found = self.words_for(&data, &args, &prefix, span, false);
        let dir_entries = if found.is_empty() {
            DirEntries::read(&data, home, &prefix)
        } else {
            None
        };
        if found.is_empty()
            && let Some(entries) = &dir_entries
        {
            found = entries.exact(span, quoted, dirs_only);
        }
        if found.is_empty()
            && let Some(entries) = &dir_entries
        {
            found = entries.case_insensitive(span, quoted, dirs_only);
        }
        if found.is_empty() {
            found = self.words_for(&data, &args, &prefix, span, true);
        }
        if found.is_empty()
            && let Some(entries) = &dir_entries
        {
            found = entries.fuzzy(span, quoted, dirs_only);
        }
        CompletionResult::fresh(found)
    }
}

impl ShellCompleter {
    /// What the command at hand knows for the word being typed: variables,
    /// `ai` modes and models, branches, hosts and other arguments, man-page
    /// options, commands, and bundle subcommands. Prefix matches, or with
    /// `fuzzy` the fuzzy ones.
    fn words_for(
        &self,
        data: &CompData,
        args: &[&String],
        prefix: &str,
        span: Span,
        fuzzy: bool,
    ) -> Vec<Suggestion> {
        let cmd = args.first().map(|s| s.as_str()).unwrap_or_default();
        if let Some(name) = prefix
            .strip_prefix("${")
            .or_else(|| prefix.strip_prefix('$'))
        {
            let open = prefix.starts_with("${");
            pick_words(&data.vars, String::as_str, name, fuzzy)
                .into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|v| {
                    suggestion(
                        if open {
                            format!("${{{v}}}")
                        } else {
                            format!("${v}")
                        },
                        span,
                    )
                })
                .collect()
        } else if cmd == "ai"
            && let Some(list) = ai_matches(data, self.home.as_deref(), args, prefix, span, fuzzy)
        {
            list
        } else if !args.is_empty()
            && !prefix.starts_with('-')
            && let Some(list) = context_matches(data, args, prefix, fuzzy)
        {
            list.into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|v| suggestion(v, span))
                .collect()
        } else if prefix.starts_with('-') {
            let sub = args
                .get(1)
                .copied()
                .map(String::as_str)
                .filter(|s| !s.starts_with('-'));
            args.first().map_or_else(Vec::new, |cmd| {
                self.man_flags(cmd, sub, prefix, span, fuzzy, false)
            })
        } else if args.is_empty() {
            let mut res = command_matches(data, prefix, span, fuzzy);
            // A full command name also lists its subcommands, as `docker build`.
            if !fuzzy && let Some(subs) = data.subs.get(prefix) {
                res.extend(
                    subs.iter()
                        .take(MAX_SUGGESTIONS)
                        .map(|s| suggestion(format!("{prefix} {s}"), span)),
                );
            }
            res
        } else if args.len() == 1 {
            sub_matches(data, args[0], prefix, span, fuzzy)
        } else {
            Vec::new()
        }
    }
}

/// Length of the token at the start of `text`: an operator run, or a word
/// that ends at whitespace or an operator outside quotes.
fn token_len(text: &str) -> usize {
    if text.starts_with(['(', ')']) {
        return 1;
    }
    if text.starts_with(BREAK) {
        return text
            .find(|c: char| !"|&;<>".contains(c))
            .unwrap_or(text.len());
    }
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() || BREAK.contains(&c) => return i,
            Some(_) | None => {}
        }
    }
    text.len()
}

/// Whether `tok` is wholly enclosed in string quotes (`'...'`, `"..."`,
/// `$'...'`, `$"..."`), including an unclosed quote being typed.
fn is_quoted_string_tok(tok: &str) -> bool {
    let mut chars = tok.chars().peekable();
    let mut had_quote = false;
    while let Some(c) = chars.next() {
        let q = match c {
            '\'' | '"' => c,
            '$' if matches!(chars.peek(), Some('\'' | '"')) => {
                let Some(next) = chars.next() else {
                    return false;
                };
                next
            }
            _ => return false,
        };
        had_quote = true;
        while let Some(n) = chars.next() {
            if q == '"' && n == '\\' {
                let _ = chars.next();
            } else if n == q {
                break;
            }
        }
    }
    had_quote
}

/// Whether `tail` (already trimmed of leading whitespace) ends the current
/// pipeline stage or starts a redirection.
fn stage_ends_or_redirs(tail: &str) -> bool {
    if tail.is_empty() || tail.starts_with(['|', '&', ';', '<', '>', ')', '#', '\n']) {
        return true;
    }
    let rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
    rest.len() < tail.len() && rest.starts_with(['<', '>'])
}

/// Whether a token starting with `'` or `"` (or `$'` / `$"`) has an unclosed quote.
fn has_unclosed_quote(tok: &str) -> bool {
    let mut chars = tok.chars().peekable();
    let Some(first) = chars.next() else {
        return false;
    };
    let q = match first {
        '\'' | '"' => first,
        '$' => match chars.peek().copied() {
            Some(c @ ('\'' | '"')) => {
                let _ = chars.next();
                c
            }
            _ => return false,
        },
        _ => return false,
    };
    let mut closed = false;
    while let Some(c) = chars.next() {
        if q == '"' && c == '\\' {
            let _ = chars.next();
            continue;
        }
        if c == q {
            closed = true;
            break;
        }
    }
    !closed
}

/// Pushes a double-quoted token with embedded `$VAR` / `${VAR}` highlighted.
fn push_double_quoted(out: &mut StyledText, tok: &str, str_style: Style, var_style: Style) {
    if var_style == Style::new() || !tok.contains('$') {
        out.push((str_style, tok.to_owned()));
        return;
    }
    let bytes = tok.as_bytes();
    let mut i = 0;
    let mut seg_start = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            let var_end = if next == b'{' {
                tok[i + 2..].find('}').map(|off| i + 2 + off + 1)
            } else if next.is_ascii_alphabetic() || next == b'_' {
                let mut j = i + 2;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                Some(j)
            } else if matches!(next, b'?' | b'$' | b'#' | b'@' | b'*' | b'!' | b'-')
                || next.is_ascii_digit()
            {
                Some(i + 2)
            } else {
                None
            };
            if let Some(end) = var_end {
                if seg_start < i {
                    out.push((str_style, tok[seg_start..i].to_owned()));
                }
                out.push((var_style, tok[i..end].to_owned()));
                i = end;
                seg_start = end;
                continue;
            }
        }
        i += 1;
    }
    if seg_start < tok.len() {
        out.push((str_style, tok[seg_start..].to_owned()));
    }
}

/// Colors the line: commands (known, built-in, or unknown), keywords,
/// subcommands, flags, strings, variables, operators, comments, and existing paths.
struct ShellHighlighter {
    data: Arc<RwLock<CompData>>,
    home: Option<String>,
}

impl ShellHighlighter {
    fn known(data: &CompData, cmd: &str) -> bool {
        if cmd.contains('/') {
            let p = data.cwd.join(cmd);
            return p.is_file() || p.is_dir();
        }
        if !data.known_commands.is_empty() {
            return data.known_commands.contains(cmd);
        }
        data.commands
            .iter()
            .chain(&data.path_commands)
            .any(|c| c == cmd)
    }

    fn path_exists_cached(&self, data: &CompData, word: &str, dirs_only: bool) -> bool {
        if word.is_empty() {
            return false;
        }
        let trimmed = word.trim_end_matches('/');
        if trimmed.is_empty() {
            return word == "/";
        }
        // Simple single-segment entry in `cwd` hits the shared 500ms directory cache.
        if !trimmed.contains('/')
            && !trimmed.starts_with('~')
            && let Some(entries) = cached_dir_entries(&data.cwd)
        {
            return entries
                .binary_search_by(|(n, _)| n.as_str().cmp(trimmed))
                .ok()
                .is_some_and(|idx| !dirs_only || entries[idx].1);
        }
        let p = match (word.strip_prefix('~'), &self.home) {
            (Some(rest), Some(h)) => std::path::Path::new(h).join(rest.trim_start_matches('/')),
            _ => data.cwd.join(word),
        };
        if dirs_only { p.is_dir() } else { p.exists() }
    }

    fn arg_style(&self, data: &CompData, tok: &str) -> Style {
        let c = &data.colors;
        if tok.starts_with('-') {
            c.flag
        } else if tok.starts_with(['\'', '"']) || tok.starts_with("$'") || tok.starts_with("$\"") {
            if has_unclosed_quote(tok) && c.unclosed != Style::new() {
                c.unclosed
            } else {
                c.string
            }
        } else if tok.starts_with('$') {
            c.var
        } else if self.path_exists_cached(data, tok, false) {
            c.path
        } else {
            Style::new()
        }
    }
}

impl Highlighter for ShellHighlighter {
    #[expect(
        clippy::too_many_lines,
        reason = "stateful token-by-token shell highlighter"
    )]
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let mut out = StyledText::new();
        let Ok(data) = self.data.read() else {
            out.push((Style::new(), line.to_owned()));
            return out;
        };
        let c = &data.colors;
        let mut cmd_next = true;
        let mut after_pipe = false;
        let mut name_next = false;
        let mut redir_target = false;
        let mut cur_cmd: Option<&str> = None;
        let mut arg_index = 0usize;
        let mut at_start = true;
        let mut rest = line;
        while !rest.is_empty() {
            if at_start && rest.starts_with('#') {
                let end = rest.find('\n').unwrap_or(rest.len());
                out.push((c.comment, rest[..end].to_owned()));
                rest = &rest[end..];
                continue;
            }
            let ws = rest.len() - rest.trim_start().len();
            let len = if ws > 0 { ws } else { token_len(rest).max(1) };
            let len = (1..=len)
                .rev()
                .find(|&n| rest.is_char_boundary(n))
                .unwrap_or(rest.len());
            let tok = &rest[..len];
            if ws > 0 {
                at_start = true;
                out.push((Style::new(), tok.to_owned()));
                rest = &rest[len..];
                continue;
            }
            at_start = false;
            if is_redirect_op(tok) {
                out.push((c.operator, tok.to_owned()));
                redir_target = true;
                after_pipe = false;
                rest = &rest[len..];
                continue;
            }
            if is_operator(tok) || tok == "(" || tok == ")" {
                out.push((c.operator, tok.to_owned()));
                after_pipe = matches!(tok, "|" | "|&");
                cmd_next = tok != ")";
                redir_target = false;
                cur_cmd = None;
                arg_index = 0;
                rest = &rest[len..];
                continue;
            }
            if redir_target {
                redir_target = false;
                let style = self.arg_style(&data, tok);
                out.push((style, tok.to_owned()));
                rest = &rest[len..];
                continue;
            }
            let style = if name_next {
                // The loop variable of `for NAME` or the word of `case WORD`.
                name_next = false;
                cmd_next = false;
                after_pipe = false;
                c.var
            } else if !cmd_next && matches!(tok, "in" | "do" | "]]") {
                cmd_next = tok == "do";
                after_pipe = false;
                c.keyword
            } else if cmd_next {
                let tail = rest[len..].trim_start();
                if after_pipe && is_quoted_string_tok(tok) && stage_ends_or_redirs(tail) {
                    cmd_next = false;
                    after_pipe = false;
                    if has_unclosed_quote(tok) && c.unclosed != Style::new() {
                        c.unclosed
                    } else {
                        c.string
                    }
                } else if highlight::is_keyword(tok) {
                    after_pipe = false;
                    name_next = matches!(tok, "for" | "case" | "select");
                    c.keyword
                } else if is_assignment(tok) {
                    after_pipe = false;
                    c.var
                } else {
                    cmd_next = false;
                    after_pipe = false;
                    cur_cmd = Some(tok);
                    arg_index = 0;
                    if data.builtins.contains(tok) {
                        c.builtin
                    } else if Self::known(&data, tok) {
                        c.command
                    } else if self.path_exists_cached(&data, tok, true) {
                        c.path
                    } else {
                        c.unknown
                    }
                }
            } else {
                arg_index += 1;
                if arg_index == 1
                    && c.subcommand != Style::new()
                    && cur_cmd
                        .and_then(|cmd| data.subs.get(cmd))
                        .is_some_and(|subs| subs.iter().any(|s| s == tok))
                {
                    c.subcommand
                } else if tok.starts_with('"') && !has_unclosed_quote(tok) {
                    push_double_quoted(&mut out, tok, c.string, c.var_in_string);
                    rest = &rest[len..];
                    continue;
                } else {
                    self.arg_style(&data, tok)
                }
            };
            out.push((style, tok.to_owned()));
            rest = &rest[len..];
        }
        out
    }
}

struct XshPrompt {
    left: Arc<RwLock<String>>,
    right: String,
}

impl Prompt for XshPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        let s = self
            .left
            .read()
            .map_or_else(|_| "> ".to_owned(), |g| g.clone());
        Cow::Owned(s)
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.right)
    }
    fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(match mode {
            PromptEditMode::Vi(PromptViMode::Normal) => "[N] ",
            _ => "",
        })
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("> ")
    }
    fn render_prompt_history_search_indicator(&self, h: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", h.term))
    }
    // The prompt string carries its own colors.
    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_prompt_multiline_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_prompt_right_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

/// Compact transient prompt shown for previous commands when
/// `ui.transient_prompt = true`.
struct TransientPrompt {
    glyph: String,
}

impl Prompt for TransientPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.glyph)
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_history_search_indicator(&self, _h: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_prompt_multiline_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
    fn get_prompt_right_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

/// Key bindings shared by the Emacs and Vi insert modes.
fn custom_bindings() -> Vec<(KeyModifiers, KeyCode, ReedlineEvent)> {
    let host = |s: &str| ReedlineEvent::ExecuteHostCommand(s.into());
    let mut out = vec![
        (
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(MENU.into()),
                ReedlineEvent::MenuNext,
            ]),
        ),
        (
            KeyModifiers::SHIFT,
            KeyCode::BackTab,
            ReedlineEvent::MenuPrevious,
        ),
        (
            KeyModifiers::NONE,
            KeyCode::BackTab,
            ReedlineEvent::MenuPrevious,
        ),
        (KeyModifiers::CONTROL, KeyCode::Char('r'), host(SEARCH)),
        (KeyModifiers::CONTROL, KeyCode::Char('k'), host(PALETTE)),
        // Ctrl-Shift-Space needs the kitty keyboard protocol; Alt-G works everywhere.
        (
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyCode::Char(' '),
            host(AI_AGENT),
        ),
        (KeyModifiers::ALT, KeyCode::Char('g'), host(AI_AGENT)),
        (KeyModifiers::ALT, KeyCode::Char('a'), host(AI_AUTOPILOT)),
        (KeyModifiers::ALT, KeyCode::Char('x'), host(AI_FIX)),
        // Right and End accept the gray suggestion, also in Vi insert mode.
        (
            KeyModifiers::NONE,
            KeyCode::Right,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Edit(vec![EditCommand::MoveRight { select: false }]),
            ]),
        ),
        (
            KeyModifiers::NONE,
            KeyCode::End,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Edit(vec![EditCommand::MoveToLineEnd { select: false }]),
            ]),
        ),
        // Accept one word of the gray suggestion.
        (
            KeyModifiers::ALT,
            KeyCode::Right,
            ReedlineEvent::HistoryHintWordComplete,
        ),
        (
            KeyModifiers::ALT,
            KeyCode::Char('f'),
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintWordComplete,
                ReedlineEvent::Edit(vec![EditCommand::MoveWordRight { select: false }]),
            ]),
        ),
    ];
    // A terminal sends Ctrl-Space as NUL, which crossterm reports as either of these.
    for code in [KeyCode::Char(' '), KeyCode::Char('@')] {
        out.push((KeyModifiers::CONTROL, code, host(AI_SUGGEST)));
    }
    out
}

fn editor(app: &App) -> Result<Reedline> {
    let mut kb = default_emacs_keybindings();
    for (m, k, e) in custom_bindings() {
        kb.add_binding(m, k, e);
    }
    let cap = app.cfg.history.editor_entries.max(100);
    let mut history = FileBackedHistory::new(cap).context("cannot create the line history")?;
    for cmd in app.recent_commands(cap) {
        let _ = history.save(HistoryItem::from_command_line(cmd));
    }
    let color = !app.cfg.ui.no_color && !app.theme.plain;
    let look = Look::from_theme_with_color(&app.theme, app.cfg.ui.screen_reader, color);
    let menu_style = look.menu_text_style();
    // The default marker draws `| ` before the line while the menu is open.
    let menu = ColumnarMenu::default()
        .with_name(MENU)
        .with_marker("")
        .with_text_style(menu_style.text_style)
        .with_selected_text_style(menu_style.selected_text_style)
        .with_description_text_style(menu_style.description_style)
        .with_match_text_style(menu_style.match_style)
        .with_selected_match_text_style(menu_style.selected_match_style);
    let home = app.shell.state().home();
    let completer = ShellCompleter {
        data: Arc::clone(&app.comp),
        man: app.man.clone(),
        home: home.clone(),
    };
    let mut ed = Reedline::create()
        .use_kitty_keyboard_enhancement(true)
        .use_bracketed_paste(true)
        .with_ansi_colors(color)
        .with_history(Box::new(history))
        .with_history_exclusion_prefix(app.cfg.history.ignore_space.then(|| " ".to_owned()))
        .with_semantic_markers(app.cfg.shell.terminal_integration.then(|| {
            if term::is_vscode() {
                Osc633Markers::boxed()
            } else {
                Osc133Markers::boxed()
            }
        }))
        .with_validator(Box::new(ShellValidator {
            data: Arc::clone(&app.comp),
        }))
        .with_highlighter(Box::new(ShellHighlighter {
            data: Arc::clone(&app.comp),
            home: home.clone(),
        }))
        .with_completer(Box::new(completer.clone()))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
        .with_quick_completions(true)
        .with_partial_completions(true);
    if app.cfg.ui.transient_prompt {
        let raw = if app.cfg.ui.screen_reader {
            "> "
        } else {
            "❯ "
        };
        let glyph = if color {
            Style::new()
                .fg(look::muted_color(&app.theme))
                .paint(raw)
                .to_string()
        } else {
            raw.to_owned()
        };
        ed = ed.with_transient_prompt(Box::new(TransientPrompt { glyph }));
    }
    if app.cfg.shell.autosuggest {
        ed = ed.with_hinter(Box::new(XshHinter {
            completer,
            style: look.hint_style(),
            hint: String::new(),
        }));
    }
    Ok(if app.cfg.shell.edit_mode.eq_ignore_ascii_case("vi") {
        let mut ins = default_vi_insert_keybindings();
        for (m, k, e) in custom_bindings() {
            ins.add_binding(m, k, e);
        }
        ed.with_edit_mode(Box::new(Vi::new(
            ins,
            default_vi_normal_keybindings(),
            default_vi_visual_keybindings(),
        )))
    } else {
        ed.with_edit_mode(Box::new(Emacs::new(kb)))
    })
}

fn render_prompt_text(app: &App, cwd: &Path, values: &Values) -> String {
    let s = app.shell.state();
    let user = s.var("USER").unwrap_or("user");
    let path = display_path(cwd, s.home().as_deref());
    let input = PromptInput {
        user,
        host: &app.host,
        path: &path,
        status: s.last_status(),
    };
    let cols = size().map_or(80, |(c, _)| c);
    let opts = RenderOpts {
        width: (cols / 2).max(24),
        ascii: app.cfg.ui.screen_reader,
    };
    let pieces = render_prompt(&app.theme, &input, &app.effects.segments, values, opts);
    let mut text = if app.theme.plain || app.cfg.ui.no_color {
        plain(&pieces)
    } else {
        to_ansi(&pieces)
    };
    if app.cfg.ui.screen_reader {
        text = text.replace('❯', ">");
    }
    text
}

/// Renders the prompt immediately (using cached segment values when available)
/// and spawns parallel background segment refresh that triggers a live Reedline
/// repaint if any segment value changes.
fn spawn_async_prompt(
    app: &App,
    seg_cache: &Arc<Mutex<(PathBuf, Values)>>,
    on_repaint: impl Fn() + Send + 'static,
) -> (Arc<RwLock<String>>, tokio::task::JoinHandle<()>) {
    let cwd = app.shell.state().cwd().to_path_buf();
    let initial_values = seg_cache
        .lock()
        .ok()
        .filter(|g| g.0 == cwd)
        .map_or_else(Values::new, |g| g.1.clone());
    let initial_text = render_prompt_text(app, &cwd, &initial_values);
    let left = Arc::new(RwLock::new(initial_text.clone()));

    let seg_names: Vec<String> = app.effects.segments.keys().cloned().collect();
    if seg_names.is_empty() {
        let handle = tokio::spawn(async {});
        return (left, handle);
    }

    let path_env = app.shell.state().var("PATH").unwrap_or_default().to_owned();
    let theme = app.theme.clone();
    let segments = app.effects.segments.clone();
    let user = app.shell.state().var("USER").unwrap_or("user").to_owned();
    let host = app.host.clone();
    let path_disp = display_path(&cwd, app.shell.state().home().as_deref());
    let status = app.shell.last_status();
    let no_color = app.cfg.ui.no_color;
    let screen_reader = app.cfg.ui.screen_reader;
    let left_bg = Arc::clone(&left);
    let cache_bg = Arc::clone(seg_cache);

    let handle = tokio::spawn(async move {
        let mut set = tokio::task::JoinSet::new();
        for name in seg_names {
            let cwd_c = cwd.clone();
            let path_c = path_env.clone();
            set.spawn_blocking(move || {
                let v = segment_values_with_path(&name, &cwd_c, &path_c);
                (name, v)
            });
        }
        let mut values = Values::new();
        while let Some(res) = set.join_next().await {
            if let Ok((name, Some(v))) = res {
                values.insert(name, v);
            }
        }
        if let Ok(mut guard) = cache_bg.lock() {
            *guard = (cwd, values.clone());
        }
        let cols = size().map_or(80, |(c, _)| c);
        let input = PromptInput {
            user: &user,
            host: &host,
            path: &path_disp,
            status,
        };
        let opts = RenderOpts {
            width: (cols / 2).max(24),
            ascii: screen_reader,
        };
        let pieces = render_prompt(&theme, &input, &segments, &values, opts);
        let mut updated = if theme.plain || no_color {
            plain(&pieces)
        } else {
            to_ansi(&pieces)
        };
        if screen_reader {
            updated = updated.replace('❯', ">");
        }
        if updated != initial_text {
            if let Ok(mut w) = left_bg.write() {
                *w = updated;
            }
            on_repaint();
        }
    });
    (left, handle)
}

/// Exit status and run time of the last command, for the right side.
fn build_right(app: &App, took: Option<std::time::Duration>) -> String {
    if !app.cfg.ui.right_prompt {
        return String::new();
    }
    let color = !app.cfg.ui.no_color && !app.theme.plain;
    let ascii = app.cfg.ui.screen_reader;
    let err_style = look::to_nu_color(app.theme.error)
        .map_or_else(|| Style::new().bold(), |c| Style::new().fg(c).bold());
    let muted_style = Style::new().fg(look::muted_color(&app.theme));

    let mut parts = Vec::new();
    let code = app.shell.last_status();
    if code != 0 {
        let icon = if ascii { "x" } else { "✘" };
        let badge = look::format_exit_badge(code);
        let raw = format!("{icon} {badge}");
        parts.push(if color {
            err_style.paint(raw).to_string()
        } else {
            raw
        });
    }
    if let Some(d) = took.filter(|d| d.as_secs() >= 1) {
        let raw = fmt_duration(d);
        parts.push(if color {
            muted_style.paint(raw).to_string()
        } else {
            raw
        });
    }
    let jobs = app.shell.job_count();
    if jobs > 0 {
        let raw = if ascii {
            format!("jobs {jobs}")
        } else {
            format!("⚙ {jobs}")
        };
        parts.push(if color {
            muted_style.paint(raw).to_string()
        } else {
            raw
        });
    }
    parts.join(" ")
}

/// Programs that wait for the user, so a long run time is no news.
fn is_interactive_cmd(line: &str) -> bool {
    const LIST: &[&str] = &[
        "vi", "vim", "nvim", "nano", "emacs", "hx", "micro", "less", "more", "man", "ssh", "mosh",
        "top", "htop", "btop", "tmux", "screen", "xsh", "bash", "zsh", "fish", "sh", "python",
        "python3", "node", "irb", "psql", "mysql", "sqlite3", "fzf", "watch",
    ];
    const INTERACTIVE_GIT: &[&str] = &[
        "commit",
        "rebase",
        "add",
        "log",
        "diff",
        "show",
        "mergetool",
        "difftool",
        "bisect",
    ];
    let ws = words(line);
    let mut it = ws
        .iter()
        .filter(|w| !is_assignment(w) && w.as_str() != "sudo");
    let Some(first) = it.next() else {
        return false;
    };
    let base = first.rsplit('/').next().unwrap_or(first);
    if LIST.contains(&base) {
        return true;
    }
    if base == "git" {
        // Long-running non-interactive git operations (clone, fetch, push, pull, gc)
        // SHOULD notify; only interactive git subcommands are skipped.
        return it
            .find(|a| !a.starts_with('-'))
            .is_some_and(|sub| INTERACTIVE_GIT.contains(&sub.as_str()));
    }
    false
}

/// `1m 05s`, `3.2s`, or `1h 02m`.
fn fmt_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{:.1}s", d.as_secs_f64()),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

fn fmt_hist_detail(entry: &rushy_history::Entry, home: Option<&str>, ascii: bool) -> String {
    let mut parts = Vec::new();
    if let Some(code) = entry.exit_code {
        if code == 0 {
            parts.push(if ascii { "ok".into() } else { "✓".into() });
        } else {
            let badge = look::format_exit_badge(code);
            parts.push(if ascii {
                format!("x {badge}")
            } else {
                format!("✗ {badge}")
            });
        }
    }
    if let Some(ms) = entry.duration_ms.filter(|&m| m >= 100) {
        if ms < 1000 {
            parts.push(format!("{ms}ms"));
        } else {
            #[expect(clippy::cast_precision_loss, reason = "duration display precision")]
            let s = ms as f64 / 1000.0;
            parts.push(format!("{s:.1}s"));
        }
    }
    if !entry.cwd.is_empty() {
        parts.push(display_path(Path::new(&entry.cwd), home));
    }
    if let Some(dt) = chrono::DateTime::from_timestamp_millis(entry.ts) {
        parts.push(dt.with_timezone(&chrono::Local).format("%H:%M").to_string());
    }
    parts.join(" · ")
}

fn history_items(app: &App) -> Vec<Item> {
    let mut seen = HashSet::new();
    let entries = app.recent_entries(app.cfg.history.editor_entries);
    if !entries.is_empty() {
        let home = app.shell.state().home();
        let ascii = app.cfg.ui.screen_reader;
        return entries
            .into_iter()
            .rev()
            .filter(|e| seen.insert(e.command.clone()))
            .map(|e| Item {
                kind: Kind::History,
                detail: fmt_hist_detail(&e, home.as_deref(), ascii),
                label: e.command.clone(),
                insert: e.command,
            })
            .collect();
    }
    app.recent_commands(app.cfg.history.editor_entries)
        .into_iter()
        .rev()
        .filter(|c| seen.insert(c.clone()))
        .map(|c| Item {
            kind: Kind::History,
            label: c.clone(),
            detail: String::new(),
            insert: c,
        })
        .collect()
}

fn set_buffer(ed: &mut Reedline, text: &str) {
    ed.run_edit_commands(&[
        EditCommand::Clear,
        EditCommand::InsertString(text.to_owned()),
    ]);
}

#[expect(clippy::too_many_lines, reason = "handles all REPL host keybindings")]
async fn host_command(app: &mut App, ed: &mut Reedline, cmd: &str) -> Option<i32> {
    match cmd {
        SEARCH => {
            let seed = ed.current_buffer_contents().trim().to_owned();
            let pal = Palette::new(history_items(app))
                .with_title("History search (Ctrl-R)")
                .with_initial_query(&seed)
                .with_kind_col(false)
                .with_history_mode(true)
                .with_enter_edits(true);
            match run_palette_action(pal, &app.theme, true) {
                Ok(PaletteOutcome::Edit(text)) => set_buffer(ed, &text),
                Ok(PaletteOutcome::Run(text)) => {
                    set_buffer(ed, "");
                    println!();
                    return run_text(app, &text).await;
                }
                Ok(PaletteOutcome::Cancelled) => {}
                Err(e) => look::print_error(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("search: {e}"),
                ),
            }
        }
        PALETTE => {
            let seed = ed.current_buffer_contents().trim().to_owned();
            let pal = Palette::new(app.palette_items())
                .with_initial_query(&seed)
                .with_enter_edits(false);
            match run_palette_action(pal, &app.theme, false) {
                Ok(PaletteOutcome::Edit(text)) => set_buffer(ed, &text),
                Ok(PaletteOutcome::Run(text)) => {
                    if text.ends_with(' ') {
                        set_buffer(ed, &text);
                    } else {
                        set_buffer(ed, "");
                        return run_text(app, &text).await;
                    }
                }
                Ok(PaletteOutcome::Cancelled) => {}
                Err(e) => look::print_error(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("palette: {e}"),
                ),
            }
        }
        AI_FIX => {
            println!();
            match cmds::fix(app, true).await {
                Ok(Choice::Insert(c)) => set_buffer(ed, &c),
                Ok(Choice::Run(c)) => {
                    set_buffer(ed, "");
                    return run_text(app, &c).await;
                }
                Ok(Choice::Cancel) => {}
                Err(e) => {
                    look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
                }
            }
        }
        AI_SUGGEST | AI_AGENT | AI_AUTOPILOT => {
            let text = ed.current_buffer_contents().trim().to_owned();
            println!();
            if text.is_empty() {
                // One-keystroke error fix: pressing Ctrl-Space on an empty line
                // after a command failure invokes `ai fix` with edit-before-run.
                if cmd == AI_SUGGEST && app.shell.last_failure().is_some() {
                    match cmds::fix(app, true).await {
                        Ok(Choice::Insert(c)) => set_buffer(ed, &c),
                        Ok(Choice::Run(c)) => {
                            set_buffer(ed, "");
                            return run_text(app, &c).await;
                        }
                        Ok(Choice::Cancel) => {}
                        Err(e) => look::print_error(
                            &app.theme,
                            app.cfg.ui.screen_reader,
                            &format!("{e:#}"),
                        ),
                    }
                    return None;
                }
                look::print_hint(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    "type a description first, then press the AI key again (or Alt-X after a failure to fix it)",
                );
                return None;
            }
            if cmd == AI_SUGGEST {
                match cmds::suggest(app, &text, true).await {
                    Ok(Choice::Insert(c)) => set_buffer(ed, &c),
                    Ok(Choice::Run(c)) => {
                        set_buffer(ed, "");
                        return run_text(app, &c).await;
                    }
                    Ok(Choice::Cancel) => {}
                    Err(e) => {
                        look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
                    }
                }
            } else {
                set_buffer(ed, "");
                if let Err(e) = cmds::agent_goal(app, &text, cmd == AI_AUTOPILOT).await {
                    look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
                }
            }
        }
        _ => {}
    }
    None
}

/// `cd DIR` when `auto_cd` is on and the line is one word naming a
/// directory that is not also a command.
fn auto_cd_target(app: &App, line: &str) -> Option<String> {
    if !app.cfg.shell.auto_cd {
        return None;
    }
    let w = line.trim();
    if w.is_empty()
        || w.contains(char::is_whitespace)
        || w.contains(['|', ';', '&', '<', '>', '$', '`'])
    {
        return None;
    }
    let data = app.comp.read().ok()?;
    let known = if data.known_commands.is_empty() {
        data.commands
            .iter()
            .chain(&data.path_commands)
            .any(|c| c == w)
    } else {
        data.known_commands.contains(w)
    };
    if known {
        return None;
    }
    let s = app.shell.state();
    let path = match (w.strip_prefix('~'), s.home()) {
        (Some(rest), Some(h)) => std::path::Path::new(&h).join(rest.trim_start_matches('/')),
        _ => s.cwd().join(w),
    };
    let arg = w
        .strip_prefix('~')
        .map_or_else(|| escape(w), |rest| format!("~{}", escape(rest)));
    path.is_dir().then(|| format!("cd {arg}"))
}

/// Prints close command names after `command not found`.
fn suggest_typo(app: &App, line: &str) {
    let cmd = app
        .shell
        .last_not_found()
        .map(str::to_owned)
        .or_else(|| words(line).into_iter().find(|w| !is_assignment(w)));
    let Some(cmd) = cmd else {
        return;
    };
    let Ok(data) = app.comp.read() else {
        return;
    };
    let hits = crate::hist::similar(&cmd, data.commands.iter().chain(&data.path_commands));
    if !hits.is_empty() {
        look::print_hint(
            &app.theme,
            app.cfg.ui.screen_reader,
            &format!("did you mean: {}?", hits.join(", ")),
        );
    }
}

/// Runs a submitted line; `Some(code)` means the shell should exit.
async fn run_text(app: &mut App, line: &str) -> Option<i32> {
    // Only fetch/decrypt history when the line actually contains `!` or starts with `^`.
    let expanded = if line.starts_with('^') || line.contains('!') {
        match crate::hist::expand(line, &app.recent_commands(app.cfg.history.editor_entries)) {
            Ok(Some(new)) => {
                println!("{new}");
                Some(new)
            }
            Ok(None) => None,
            Err(e) => {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &e);
                app.shell.state_mut().set_last_status(1);
                return None;
            }
        }
    } else {
        None
    };
    let line = expanded.as_deref().unwrap_or(line);
    let auto_cd = auto_cd_target(app, line);
    let line = auto_cd.as_deref().unwrap_or(line);
    // Read the man pages of what was typed while it runs, so that the next
    // `-<Tab>` can suggest its options.
    app.man.prefetch(line);
    app.shell.state_mut().clear_last_not_found();
    let _ = app.shell.run_preexec(line).await;
    let res = run_line(app, line).await;
    if app.cfg.shell.suggest_typos && app.shell.last_status() == 127 {
        suggest_typo(app, line);
    }
    match res {
        Ok(Flow::Exit(code)) => Some(code),
        Ok(Flow::Continue) => None,
        Err(e) => {
            if e.is_parse() {
                look::print_syntax_error(&app.theme, app.cfg.ui.screen_reader, &e, line, None);
            } else {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
            }
            None
        }
    }
}

pub(crate) fn forward_signals(fg: &rushy_core::ForegroundHandle) {
    let _ = forward_signals_with_traps(fg, None);
}

fn forward_signals_with_traps(
    fg: &rushy_core::ForegroundHandle,
    trap_tx: Option<&mpsc::UnboundedSender<&'static str>>,
) -> bool {
    use tokio::signal::unix::{SignalKind, signal};
    const TSTP: i32 = 18;
    let tty = io::stdin().is_terminal();
    // Ctrl-Z stops the foreground command; with a handler set, the shell
    // itself keeps running and keeps the command as a stopped job.
    if let Ok(mut stream) = signal(SignalKind::from_raw(TSTP)) {
        let fg = fg.clone();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                fg.request_stop();
            }
        });
    }
    for (kind, name, code) in [
        (SignalKind::terminate(), "TERM", 143),
        (SignalKind::hangup(), "HUP", 129),
        (SignalKind::interrupt(), "INT", 130),
    ] {
        let Ok(mut stream) = signal(kind) else {
            continue;
        };
        let fg = fg.clone();
        let tx = trap_tx.cloned();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if let Some(t) = &tx {
                    let _ = t.send(name);
                }
                // On a terminal, Ctrl-C already reached the whole foreground
                // process group, so the child got its own SIGINT.
                if name == "INT" && tty {
                    continue;
                }
                if fg.signal(name) == 0 && name != "INT" {
                    let _ = disable_raw_mode();
                    std::process::exit(code);
                }
            }
        });
    }
    tty
}

fn watch_config(app: &App) -> (Arc<AtomicBool>, Option<mpsc::UnboundedSender<PathBuf>>) {
    let dirty = Arc::new(AtomicBool::new(false));
    if !app.cfg.ui.hot_reload {
        return (dirty, None);
    }
    match ConfigWatcher::new(app.paths.config_dir()) {
        Ok(mut w) => {
            let _ = w.watch_project_for_cwd(app.shell.state().cwd());
            let flag = Arc::clone(&dirty);
            let (cwd_tx, mut cwd_rx) = mpsc::unbounded_channel::<PathBuf>();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = w.changed() => {
                            if !changed {
                                break;
                            }
                            flag.store(true, Ordering::SeqCst);
                        }
                        Some(dir) = cwd_rx.recv() => {
                            let _ = w.watch_project_for_cwd(&dir);
                        }
                    }
                }
            });
            (dirty, Some(cwd_tx))
        }
        Err(e) => {
            look::print_warn(
                &app.theme,
                app.cfg.ui.screen_reader,
                &format!("hot reload is off: {e}"),
            );
            (dirty, None)
        }
    }
}

/// Snapshot of settings that require rebuilding the live `Reedline` editor.
#[derive(PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent Reedline config flags"
)]
struct EditorKey {
    theme: String,
    edit_mode: String,
    autosuggest: bool,
    no_color: bool,
    screen_reader: bool,
    transient_prompt: bool,
    terminal_integration: bool,
    ignore_space: bool,
}

impl EditorKey {
    fn from(app: &App) -> Self {
        Self {
            theme: app.theme.name.clone(),
            edit_mode: app.cfg.shell.edit_mode.clone(),
            autosuggest: app.cfg.shell.autosuggest,
            no_color: app.cfg.ui.no_color,
            screen_reader: app.cfg.ui.screen_reader,
            transient_prompt: app.cfg.ui.transient_prompt,
            terminal_integration: app.cfg.shell.terminal_integration,
            ignore_space: app.cfg.history.ignore_space,
        }
    }
}

/// The interactive loop. Returns the shell's exit status.
#[expect(clippy::too_many_lines, reason = "main interactive REPL event loop")]
pub async fn run(app: &mut App) -> Result<i32> {
    let (trap_tx, mut trap_rx) = mpsc::unbounded_channel::<&'static str>();
    let job_ctl = forward_signals_with_traps(&app.shell.state().foreground(), Some(&trap_tx));
    app.shell.state_mut().set_job_control(job_ctl);
    let (reload, cwd_watch_tx) = watch_config(app);
    let mut ed = editor(app)?;
    let mut ed_key = EditorKey::from(app);
    let seg_cache: Arc<Mutex<(PathBuf, Values)>> =
        Arc::new(Mutex::new((PathBuf::new(), Values::new())));
    let mut last_watched_cwd = app.shell.state().cwd().to_path_buf();
    let mut took = None;
    let mut warned_jobs = false;
    loop {
        while let Ok(sig_name) = trap_rx.try_recv() {
            if let Err(e) = app.shell.run_signal_trap(sig_name).await {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
            }
        }
        if reload.swap(false, Ordering::SeqCst) {
            // App-only settings (font, window) change often and do not touch
            // the shell, so they stay silent.
            let before = (app.cfg.clone(), app.theme.clone(), app.installed.len());
            app.reload();
            let (c, o) = (&app.cfg, &before.0);
            if (&c.shell, &c.ui, &c.mux, &c.bundles, &c.history)
                != (&o.shell, &o.ui, &o.mux, &o.bundles, &o.history)
                || app.theme != before.1
                || app.installed.len() != before.2
            {
                look::print_ok(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    "configuration reloaded",
                );
            }
        }
        let hooks = app.refresh_effects();
        app.run_hooks(hooks).await;
        let cur_cwd = app.shell.state().cwd().to_path_buf();
        if cur_cwd != last_watched_cwd {
            if let Some(tx) = &cwd_watch_tx {
                let _ = tx.send(cur_cwd.clone());
            }
            last_watched_cwd = cur_cwd;
        }
        // Rebuild the live Reedline editor if theme/key-mode/autosuggest changed.
        let new_key = EditorKey::from(app);
        if new_key != ed_key
            && let Ok(rebuilt) = editor(app)
        {
            ed = rebuilt;
            ed_key = new_key;
        }
        for job in app.shell.reap_jobs() {
            if let JobState::Done(code) = job.state {
                eprintln!("[{}] Done ({code})  {}", job.id, job.command);
            }
        }
        let _ = app.shell.run_precmd().await;
        let term = app.cfg.shell.terminal_integration;
        if term {
            term::prompt_start(app.shell.state().cwd(), &app.host);
        }
        let repaint = ed.repaint_signal();
        let (prompt_left, seg_task) =
            spawn_async_prompt(app, &seg_cache, move || repaint.request_repaint());
        let prompt = XshPrompt {
            left: prompt_left,
            right: build_right(app, took),
        };
        let sig = tokio::task::block_in_place(|| ed.read_line(&prompt))
            .context("failed to read input")?;
        seg_task.abort();
        let exit = match sig {
            Signal::Success(line) if line.trim().is_empty() => {
                took = None;
                None
            }
            Signal::Success(line) => {
                if term {
                    term::command_start(&line);
                }
                let start = std::time::Instant::now();
                let res = run_text(app, &line).await;
                let d = start.elapsed();
                took = Some(d);
                if term {
                    term::command_end(app.shell.last_status());
                }
                let limit = app.cfg.shell.notify_after_secs;
                if limit > 0 && d.as_secs() >= limit && !is_interactive_cmd(&line) {
                    term::notify_with_opts(
                        &line,
                        app.shell.last_status(),
                        &fmt_duration(d),
                        app.cfg.terminal.notify_silent,
                    );
                }
                res
            }
            Signal::HostCommand(cmd) => host_command(app, &mut ed, &cmd).await,
            Signal::CtrlD => {
                println!();
                Some(app.shell.last_status())
            }
            Signal::CtrlC => {
                took = None;
                None
            }
            _ => None,
        };
        if let Some(code) = exit {
            let jobs = app.shell.job_count();
            if app.cfg.shell.confirm_exit_with_jobs && jobs > 0 && !warned_jobs {
                look::print_warn(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("{jobs} job(s) still run; exit again to quit"),
                );
                warned_jobs = true;
                continue;
            }
            app.man.flush_cache();
            let _ = io::stdout().flush();
            return Ok(code);
        }
        warned_jobs = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn comp(commands: &[&str], cwd: &std::path::Path) -> CompData {
        CompData {
            commands: commands.iter().map(|c| (*c).to_owned()).collect(),
            cwd: cwd.to_path_buf(),
            ..CompData::default()
        }
    }

    fn completer(data: CompData) -> ShellCompleter {
        ShellCompleter {
            data: Arc::new(RwLock::new(data)),
            man: ManCache::default(),
            home: None,
        }
    }

    fn values(result: &CompletionResult) -> Vec<String> {
        result
            .suggestions()
            .iter()
            .map(|s| s.value.clone())
            .collect()
    }

    #[test]
    fn highlights_each_kind_of_token() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("src"))?;
        let mut data = comp(&["ls", "cd"], dir.path());
        data.builtins.insert("cd".into());
        let s = |n: u8| Style::new().fg(nu_ansi_term::Color::Fixed(n));
        data.colors = highlight::Colors {
            command: s(1),
            builtin: s(2),
            unknown: s(3),
            flag: s(4),
            string: s(5),
            var: s(6),
            operator: s(7),
            keyword: s(8),
            comment: s(9),
            path: s(10),
            ..highlight::Colors::default()
        };
        let h = ShellHighlighter {
            data: Arc::new(RwLock::new(data)),
            home: None,
        };
        let out = h.highlight(
            "ls -l src 'a' $X | nope && cd; for i in 1; do x=1 ls; done # c",
            0,
        );
        let got: Vec<(String, Style)> = out
            .buffer
            .into_iter()
            .filter(|(_, t)| !t.trim().is_empty())
            .map(|(st, t)| (t, st))
            .collect();
        let want = [
            ("ls", 1),
            ("-l", 4),
            ("src", 10),
            ("'a'", 5),
            ("$X", 6),
            ("|", 7),
            ("nope", 3),
            ("&&", 7),
            ("cd", 2),
            (";", 7),
            ("for", 8),
            ("i", 6),
            ("in", 8),
            ("1", 0),
            (";", 7),
            ("do", 8),
            ("x=1", 6),
            ("ls", 1),
            (";", 7),
            ("done", 8),
            ("# c", 9),
        ];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for ((text, style), (wt, wn)) in got.iter().zip(want) {
            assert_eq!(text, wt);
            let expect = if wn == 0 { Style::new() } else { s(wn) };
            assert_eq!(*style, expect, "{text}");
        }
        Ok(())
    }

    #[test]
    fn highlights_pipe_filter_shorthand_as_string() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut data = comp(&["ps", "wc", "grep"], dir.path());
        let s = |n: u8| Style::new().fg(nu_ansi_term::Color::Fixed(n));
        data.colors = highlight::Colors {
            command: s(1),
            builtin: s(2),
            unknown: s(3),
            flag: s(4),
            string: s(5),
            var: s(6),
            operator: s(7),
            keyword: s(8),
            comment: s(9),
            path: s(10),
            ..highlight::Colors::default()
        };
        let h = ShellHighlighter {
            data: Arc::new(RwLock::new(data)),
            home: None,
        };
        let tokens = |line: &str| -> Vec<(String, Style)> {
            h.highlight(line, 0)
                .buffer
                .into_iter()
                .filter(|(_, t)| !t.trim().is_empty())
                .map(|(st, t)| (t, st))
                .collect()
        };
        assert_eq!(
            tokens(r#"ps aux | "node" | '8080' > out"#),
            vec![
                ("ps".into(), s(1)),
                ("aux".into(), Style::new()),
                ("|".into(), s(7)),
                ("\"node\"".into(), s(5)),
                ("|".into(), s(7)),
                ("'8080'".into(), s(5)),
                (">".into(), s(7)),
                ("out".into(), Style::new()),
            ]
        );
        // Quoted command with arguments stays in command position, not a filter.
        assert_eq!(
            tokens(r#"ps aux | "grep" -i x"#)[3],
            ("\"grep\"".into(), s(3))
        );
        // Quoted first stage is not a pipe filter.
        assert_eq!(tokens(r#""node""#)[0], ("\"node\"".into(), s(3)));
        Ok(())
    }

    #[test]
    fn hints_come_from_history_then_completion() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("notes.txt"), "")?;
        let mut hist = FileBackedHistory::new(10)?;
        hist.save(HistoryItem::from_command_line("git status --short"))?;
        let mut h = XshHinter {
            completer: completer(comp(&["cargo"], dir.path())),
            style: Style::new(),
            hint: String::new(),
        };
        assert_eq!(h.handle("git st", 6, &hist, false, ""), "atus --short");
        assert_eq!(h.next_hint_token(), "atus");
        assert_eq!(h.handle("car", 3, &hist, false, ""), "go");
        assert_eq!(h.handle("cat no", 6, &hist, false, ""), "tes.txt");
        assert_eq!(h.handle("cat no", 3, &hist, false, ""), "");
        assert_eq!(h.handle("zzz", 3, &hist, false, ""), "");
        Ok(())
    }

    #[test]
    fn completes_variables_and_make_targets() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("Makefile"),
            "run:\n\tx\nbuild deploy: run\nV := 1\n",
        )?;
        let mut data = comp(&["make"], dir.path());
        data.vars = vec!["HOME".into(), "HOST".into(), "PATH".into()];
        let mut c = completer(data);
        assert_eq!(values(&c.complete("echo $HO", 8)), ["$HOME", "$HOST"]);
        assert_eq!(values(&c.complete("echo ${PA", 10)), ["${PATH}"]);
        assert_eq!(values(&c.complete("make ", 5)), ["build", "deploy", "run"]);
        Ok(())
    }

    #[test]
    fn the_word_at_the_cursor_stops_at_spaces_operators_and_quotes() {
        let (prefix, span, quoted) = word_at("git co", 6);
        assert_eq!(
            (prefix.as_str(), span.start, span.end, quoted),
            ("co", 4, 6, false)
        );

        let (prefix, span, _) = word_at("git log --oneline|x", 19);
        assert_eq!((prefix.as_str(), span.start), ("x", 18));

        // Inside an unclosed quote only the contents are replaced.
        let (prefix, span, quoted) = word_at("cat 'a b", 8);
        assert_eq!(
            (prefix.as_str(), span.start, span.end, quoted),
            ("a b", 5, 8, true)
        );

        // A closed quote starts a new word again.
        let (prefix, _, quoted) = word_at("cat 'a b' x", 11);
        assert_eq!((prefix.as_str(), quoted), ("x", false));
    }

    /// Multibyte text, unclosed quotes, and here-documents at every cursor
    /// position (also inside a character) never panic, and the highlighted
    /// pieces always add up to the line.
    #[test]
    fn odd_input_never_panics_and_highlighting_keeps_the_text() -> TestResult {
        let dir = tempfile::tempdir()?;
        let data = comp(&["ls", "écho"], dir.path());
        let h = ShellHighlighter {
            data: Arc::new(RwLock::new(data.clone())),
            home: None,
        };
        let mut c = completer(data.clone());
        let mut hinter = XshHinter {
            completer: completer(data),
            style: Style::new(),
            hint: String::new(),
        };
        let hist = FileBackedHistory::new(10)?;
        for line in [
            "echo 'éü",
            "écho \"日本語",
            "cat <<EOF\né\n",
            "#ü comment",
            "ls|ü&&ß;é>ê<ô(ÿ)",
            "\u{a0}é\u{2003}x",
            "😀😀 -😀 $😀 ${😀",
            "\\",
            "'",
            "",
        ] {
            let styled = h.highlight(line, 0);
            let joined: String = styled.buffer.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(joined, line);
            for pos in 0..=line.len() + 1 {
                let _ = word_at(line, pos);
                let _ = c.complete(line, pos);
                let _ = hinter.handle(line, pos, &hist, true, "");
            }
        }
        Ok(())
    }

    #[test]
    fn words_keep_operators_and_drop_quotes() {
        assert_eq!(words("a 'b c' | d"), ["a", "b c", "|", "d"]);
        assert_eq!(words("echo hi && echo"), ["echo", "hi", "&", "&", "echo"]);
        assert!(words("").is_empty());
    }

    #[test]
    fn escapes_only_what_the_parser_would_read_as_syntax() {
        assert_eq!(escape("a b"), "a\\ b");
        assert_eq!(escape("plain-file.txt"), "plain-file.txt");
        assert_eq!(escape("$x&y"), "\\$x\\&y");
    }

    #[test]
    fn completes_commands_then_subcommands_then_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("a b.txt"), "")?;
        std::fs::write(dir.path().join(".hidden"), "")?;
        std::fs::create_dir(dir.path().join("src"))?;
        let mut data = comp(&["git", "grep", "gzip"], dir.path());
        data.subs.insert(
            "git".to_owned(),
            vec![
                "commit".to_owned(),
                "checkout".to_owned(),
                "status".to_owned(),
            ],
        );
        let mut c = completer(data);

        let r = c.complete("git", 3);
        assert_eq!(
            values(&r),
            ["git", "git commit", "git checkout", "git status"]
        );
        assert_eq!(r.suggestions()[0].span, Span { start: 0, end: 3 });
        assert_eq!(values(&c.complete("gr", 2)), ["grep"]);

        // `git c` lists the subcommands, not the command names.
        assert_eq!(values(&c.complete("git c", 5)), ["commit", "checkout"]);

        // Another argument falls back to file names, with spaces escaped and
        // directories marked. Hidden files stay out.
        assert_eq!(values(&c.complete("cat a", 5)), ["a\\ b.txt"]);
        assert_eq!(values(&c.complete("cat ", 4)), ["a\\ b.txt", "src/"]);
        assert_eq!(values(&c.complete("cat src/", 8)), Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn completes_man_page_options_with_their_descriptions() {
        let mut c = completer(comp(&[], std::path::Path::new(".")));
        c.man.insert(
            "tar",
            vec![
                crate::man::Opt {
                    flag: "--create".to_owned(),
                    help: "create a new archive".to_owned(),
                },
                crate::man::Opt {
                    flag: "--extract".to_owned(),
                    help: "extract files".to_owned(),
                },
                crate::man::Opt {
                    flag: "-x".to_owned(),
                    help: "extract files".to_owned(),
                },
            ],
        );

        let r = c.complete("tar --e", 7);
        assert_eq!(values(&r), ["--extract"]);
        assert_eq!(
            r.suggestions()[0].description.as_deref(),
            Some("extract files")
        );
        assert_eq!(
            values(&c.complete("tar -", 5)),
            ["--create", "--extract", "-x"]
        );
        // A command with no options falls back to file names instead of hanging.
        assert!(values(&c.complete("xsh-nothing --z", 15)).is_empty());
    }

    #[test]
    fn fuzzy_matches_come_only_when_nothing_starts_with_the_word() -> TestResult {
        let dir = tempfile::tempdir()?;
        for d in ["Desktop", "Documents", "Downloads"] {
            std::fs::create_dir(dir.path().join(d))?;
        }
        std::fs::write(dir.path().join("notes-draft.md"), "")?;
        std::fs::write(dir.path().join(".dwn-hidden"), "")?;
        let mut data = comp(&["git", "docker"], dir.path());
        data.subs.insert(
            "docker".to_owned(),
            vec!["build".to_owned(), "compose".to_owned()],
        );
        data.vars = vec!["HOME".into(), "LANG".into(), "XSH_DATA_DIR".into()];
        let mut c = completer(data);
        c.man.insert(
            "git",
            vec![
                crate::man::Opt {
                    flag: "--no-verify".to_owned(),
                    help: String::new(),
                },
                crate::man::Opt {
                    flag: "--verbose".to_owned(),
                    help: String::new(),
                },
            ],
        );

        // Folders and files: a prefix wins, then any case, then fuzzy.
        assert_eq!(
            values(&c.complete("cd Do", 5)),
            ["Documents/", "Downloads/"]
        );
        assert_eq!(
            values(&c.complete("cd do", 5)),
            ["Documents/", "Downloads/"]
        );
        assert_eq!(values(&c.complete("cd dwn", 6)), ["Downloads/"]);
        assert_eq!(values(&c.complete("cat ntdr", 8)), ["notes-draft.md"]);
        // `cd` keeps to folders when it matches fuzzily too.
        assert!(values(&c.complete("cd ntdr", 7)).is_empty());
        // A word without a match at all stays without suggestions.
        assert!(values(&c.complete("cat qqq", 7)).is_empty());

        // Flags, subcommands and variables match fuzzily as well.
        assert_eq!(values(&c.complete("git --nv", 8)), ["--no-verify"]);
        assert_eq!(values(&c.complete("git --ver", 9)), ["--verbose"]);
        assert_eq!(values(&c.complete("docker cmps", 11)), ["compose"]);
        assert_eq!(values(&c.complete("echo $xdd", 9)), ["$XSH_DATA_DIR"]);

        // A command name: the folder that starts with the word comes before
        // commands that only match it fuzzily (`auto_cd` runs folders).
        assert_eq!(values(&c.complete("Do", 2)), ["Documents/", "Downloads/"]);
        assert_eq!(values(&c.complete("dkr", 3)), ["docker"]);
        Ok(())
    }

    #[test]
    fn fuzzy_branches_come_after_file_names() -> TestResult {
        let dir = tempfile::tempdir()?;
        let heads = dir.path().join(".git/refs/heads/feature");
        std::fs::create_dir_all(&heads)?;
        std::fs::write(heads.join("login-page"), "")?;
        std::fs::write(dir.path().join(".git/refs/heads/main"), "")?;
        std::fs::write(dir.path().join("main.rs"), "")?;
        let mut c = completer(comp(&["git"], dir.path()));
        assert_eq!(values(&c.complete("git checkout ma", 15)), ["main"]);
        assert_eq!(
            values(&c.complete("git checkout flgn", 17)),
            ["feature/login-page"]
        );
        Ok(())
    }

    #[test]
    fn completes_ai_modes_flags_and_models() -> TestResult {
        let dir = tempfile::tempdir()?;
        let ai = dir.path().join("ai.toml");
        std::fs::write(
            &ai,
            "[default]\nprovider = \"anthropic\"\nmodel = \"my-claude\"\n",
        )?;
        let mut data = comp(&["ai"], dir.path());
        data.ai_file = ai;
        let mut c = completer(data);

        let modes = c.complete("ai ", 3);
        assert_eq!(
            values(&modes),
            [
                "agent", "chat", "claude", "explain", "fix", "suggest", "status"
            ]
        );
        assert!(modes.suggestions()[0].description.is_some());
        assert_eq!(values(&c.complete("ai ex", 5)), ["explain"]);

        // The configured model comes first, then the provider's known models.
        let listed = values(&c.complete("ai --model ", 11));
        assert_eq!(listed.first().map(String::as_str), Some("my-claude"));
        assert!(listed.iter().any(|m| m == "claude-opus-4-20250514"));
        assert!(!listed.iter().any(|m| m == "gpt-4o"));
        assert_eq!(
            values(&c.complete("ai explain --model claude-son", 29)),
            ["claude-sonnet-4-5-20250929", "claude-sonnet-4-20250514"]
        );
        // After the model, the modes again; `ai claude` takes Claude Code names.
        assert_eq!(values(&c.complete("ai --model x a", 14)), ["agent"]);
        assert_eq!(values(&c.complete("ai claude --model so", 20)), ["sonnet"]);
        assert_eq!(
            values(&c.complete("ai agent --", 11)),
            ["--model", "--auto", "--help"]
        );
        assert_eq!(values(&c.complete("ai --", 5)), ["--model", "--help"]);
        Ok(())
    }

    #[test]
    fn npm_scripts_and_git_worktree_file() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"app","scripts":{"build":"echo \"}\" && tsc","test":"vitest"}}"#,
        )?;
        let mut scripts = npm_scripts(dir.path());
        scripts.sort();
        assert_eq!(scripts, ["build", "test"]);

        let common = dir.path().join("common.git");
        let wt_git = common.join("worktrees/wt1");
        std::fs::create_dir_all(common.join("refs/heads"))?;
        std::fs::create_dir_all(&wt_git)?;
        std::fs::write(common.join("refs/heads/main"), "")?;
        std::fs::write(wt_git.join("commondir"), "../..\n")?;
        let wt = dir.path().join("wt1");
        std::fs::create_dir_all(&wt)?;
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display()))?;
        assert_eq!(git_branches(&wt), ["main"]);
        Ok(())
    }
}
