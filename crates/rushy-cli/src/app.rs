//! Application state shared by the REPL and the subcommands.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use rushy_ai::{
    AiConfig, AiProvider, ChatMessage, Context, TokenUsage, Transcript, TranscriptStore,
    check_command_with_aliases,
};
use rushy_bundles::{ActiveState, BundleStore, Effects, Installed, RegistryClient};
use rushy_config::{Config, Loader, Overrides, Paths};
use rushy_core::{BUILTINS, Shell};
use rushy_history::crypto::KeySource;
use rushy_history::{Entry, HistoryStore, KEYRING_SERVICE, NewEntry, now_ms};
use rushy_tui::Theme;

/// Commands handled by the `rushy` binary itself, with one-line help.
pub const EXTRA_BUILTINS: &[(&str, &str)] = &[
    (
        "ai",
        "AI agent & helpers: ai <prompt> | chat|explain|fix|suggest|agent [--auto]|claude [--auto]|status",
    ),
    (
        "bundle",
        "manage bundles: bundle install|remove|list|search|update|info",
    ),
    ("theme", "list or switch themes: theme [name]"),
    (
        "config",
        "show or change settings: config list|get|set|unset|edit|path|check",
    ),
    ("z", "jump to a frequent or recent directory from history"),
    ("adb-find", "scan the network for ADB devices on Wi-Fi"),
    ("adb-connect", "connect to a device that adb-find found"),
];

/// Turns on colored output of `ls` and `grep` unless the user already set
/// them: `CLICOLOR` for BSD `ls` and a `--color=auto` alias for `grep`. User
/// aliases and variables win.
fn color_defaults(s: &mut rushy_core::ShellState) {
    for (k, v) in [
        ("CLICOLOR", "1"),
        ("LSCOLORS", "ExGxFxdaCxDaDahbadacec"),
        ("GREP_COLORS", "mt=01;31"),
    ] {
        if s.var(k).is_none() {
            s.set_env(k, v);
        }
    }
    if !s.aliases().contains_key("grep") {
        s.set_alias("grep", "grep --color=auto");
    }
}

/// Data the tab completer reads.
#[derive(Debug, Default, Clone)]
pub struct CompData {
    /// Names valid in command position.
    pub commands: Vec<String>,
    /// O(1) lookup set of `commands` + `path_commands`.
    pub known_commands: HashSet<String>,
    /// First-argument candidates per command (from bundles and built-ins).
    pub subs: BTreeMap<String, Vec<String>>,
    /// Executables found on `PATH`.
    pub path_commands: Vec<String>,
    /// The `PATH` that `path_commands` was built from.
    pub path_key: String,
    /// The shell's working directory.
    pub cwd: PathBuf,
    /// Built-in command names, colored apart from programs.
    pub builtins: BTreeSet<String>,
    /// Shell variable names, for `$NAME` completion.
    pub vars: Vec<String>,
    /// Active aliases (used by the line validator).
    pub aliases: BTreeMap<String, String>,
    /// Available theme names (built-in + user).
    pub themes: Vec<String>,
    /// Installed bundle names.
    pub bundles: Vec<String>,
    /// Syntax colors for the command line.
    pub colors: crate::highlight::Colors,
    /// Host names from `~/.ssh/config` and `~/.ssh/known_hosts`.
    pub hosts: Vec<String>,
    /// Whether SSH hosts were loaded, and mtimes of SSH files.
    pub hosts_stamp: Option<(Option<SystemTime>, Option<SystemTime>)>,
    /// `ai.toml`, read when `ai --model` is completed.
    pub ai_file: PathBuf,
}

/// A configured AI provider.
#[derive(Clone)]
pub struct AiRuntime {
    /// Parsed `ai.toml`.
    pub cfg: AiConfig,
    /// The primary provider.
    pub provider: Arc<dyn AiProvider>,
    /// Optional separate safety-review provider (`default.review_model`).
    pub review_provider: Option<Arc<dyn AiProvider>>,
}

/// Everything a running `rushy` needs.
pub struct App {
    pub paths: Paths,
    pub cfg: Config,
    overrides: Overrides,
    pub shell: Shell,
    pub theme: Theme,
    pub store: BundleStore,
    pub installed: Vec<Installed>,
    active_bundles: ActiveState,
    pub effects: Effects,
    pub history: Option<HistoryStore>,
    transcripts: Option<TranscriptStore>,
    pub session_id: String,
    pub host: String,
    pub comp: Arc<RwLock<CompData>>,
    /// Options read from man pages, for flag completion.
    pub man: crate::man::ManCache,
    ai: Option<AiRuntime>,
    /// `ai --model`: the model for the command that runs now.
    model_override: Option<String>,
    last_env: Option<(PathBuf, String)>,
    last_project_cfg: bool,
    comp_fingerprint: u64,
    warned_history: bool,
    interactive: bool,
}

/// The machine's host name (cached per process).
pub fn hostname() -> String {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        for var in ["HOSTNAME", "HOST"] {
            if let Ok(h) = std::env::var(var)
                && !h.is_empty()
            {
                return h;
            }
        }
        std::process::Command::new("hostname")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "localhost".to_owned())
    })
    .clone()
}

/// `cwd` with `home` shown as `~`.
pub fn display_path(cwd: &Path, home: Option<&str>) -> String {
    if let Some(rest) = home
        .filter(|h| !h.is_empty())
        .and_then(|h| cwd.strip_prefix(h).ok())
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", rest.display())
        };
    }
    cwd.display().to_string()
}

fn load_theme(paths: &Paths, cfg: &Config) -> Theme {
    if cfg.ui.no_color
        && let Ok(t) = Theme::mono()
    {
        return t;
    }
    match Theme::load(&paths.themes_dir(), &cfg.ui.theme) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("xsh: theme `{}`: {e}; using tokyo-night", cfg.ui.theme);
            Theme::builtin("tokyo-night")
                .or_else(|_| Theme::mono())
                .unwrap_or_else(|_| plain_theme())
        }
    }
}

/// A last-resort theme, so loading a theme can never fail the shell.
fn plain_theme() -> Theme {
    Theme {
        name: "plain".into(),
        background: ratatui::style::Color::Reset,
        foreground: ratatui::style::Color::Reset,
        accent: ratatui::style::Color::Reset,
        error: ratatui::style::Color::Reset,
        success: ratatui::style::Color::Reset,
        prompt_user: ratatui::style::Color::Reset,
        prompt_path: ratatui::style::Color::Reset,
        prompt_format: "{path}> ".into(),
        plain: true,
        cursor: ratatui::style::Color::Reset,
        selection: ratatui::style::Color::Reset,
        ansi: Vec::new(),
    }
}

fn apply_overrides_to_default(overrides: &Overrides) -> Config {
    let mut c = Config::default();
    if let Some(t) = &overrides.theme {
        c.ui.theme.clone_from(t);
    }
    if let Some(sr) = overrides.screen_reader {
        c.ui.screen_reader = sr;
    }
    if let Some(nc) = overrides.no_color {
        c.ui.no_color = nc;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        c.ui.no_color = true;
    }
    c
}

fn load_config(paths: &Paths, overrides: &Overrides, cwd: &Path) -> Config {
    match Loader::new(paths.clone())
        .project(cwd.to_path_buf())
        .overrides(overrides.clone())
        .load()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xsh: {e}");
            // If a project `.xsh.toml` failed, keep the user's valid config.toml
            // instead of wiping everything back to built-in defaults.
            if cwd.join(".xsh.toml").is_file()
                && let Ok(user_cfg) = Loader::new(paths.clone())
                    .overrides(overrides.clone())
                    .load()
            {
                eprintln!("xsh: ignoring broken .xsh.toml");
                return user_cfg;
            }
            eprintln!("xsh: using default settings");
            apply_overrides_to_default(overrides)
        }
    }
}

fn ssh_files_stamp(home: Option<&str>) -> (Option<SystemTime>, Option<SystemTime>) {
    let Some(h) = home.filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let dir = Path::new(h).join(".ssh");
    let mtime = |name: &str| std::fs::metadata(dir.join(name)).ok()?.modified().ok();
    (mtime("config"), mtime("known_hosts"))
}

fn completion_fingerprint(app: &App, path: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    app.shell.state().cwd().hash(&mut h);
    path.hash(&mut h);
    app.theme.name.hash(&mut h);
    app.cfg.ui.no_color.hash(&mut h);
    app.cfg.ui.highlight.hash(&mut h);
    app.installed.len().hash(&mut h);
    app.effects.active.len().hash(&mut h);
    for a in &app.effects.active {
        a.hash(&mut h);
    }
    app.shell.state().aliases().len().hash(&mut h);
    for (k, v) in app.shell.state().aliases() {
        k.hash(&mut h);
        v.hash(&mut h);
    }
    app.shell.state().vars().len().hash(&mut h);
    for k in app.shell.state().vars().keys() {
        k.hash(&mut h);
    }
    app.shell.function_names().hash(&mut h);
    h.finish()
}

impl App {
    /// Loads configuration, bundles, and (when `interactive`) history.
    pub fn load(
        overrides: Overrides,
        interactive: bool,
        need_theme: bool,
        load_bundles: bool,
    ) -> Result<Self> {
        let paths = Paths::discover()?;
        let mut shell = Shell::from_env().context("failed to initialize shell state")?;
        let cfg = load_config(&paths, &overrides, shell.state().cwd());
        shell
            .state_mut()
            .set_capture_stderr(interactive && cfg.shell.capture_stderr);
        shell.state_mut().set_cdpath(cfg.shell.cdpath.clone());
        if interactive && !cfg.ui.no_color {
            color_defaults(shell.state_mut());
        }
        let store = BundleStore::new(paths.bundles_dir());
        let installed = if load_bundles {
            let (installed, broken) = store.list();
            for e in broken {
                eprintln!("xsh: skipping a broken bundle: {e}");
            }
            installed
        } else {
            Vec::new()
        };
        let theme = if need_theme {
            load_theme(&paths, &cfg)
        } else {
            plain_theme()
        };
        let man = if interactive {
            crate::man::ManCache::with_cache_dir(paths.data_dir())
        } else {
            crate::man::ManCache::new()
        };
        let last_project_cfg = shell.state().cwd().join(".xsh.toml").is_file();
        let mut app = Self {
            paths,
            cfg,
            overrides,
            shell,
            theme,
            store,
            installed,
            active_bundles: ActiveState::new(),
            effects: Effects::default(),
            history: None,
            transcripts: None,
            session_id: format!("{}-{}", std::process::id(), now_ms()),
            host: if interactive {
                hostname()
            } else {
                String::new()
            },
            comp: Arc::new(RwLock::new(CompData::default())),
            man,
            ai: None,
            model_override: None,
            last_env: None,
            last_project_cfg,
            comp_fingerprint: 0,
            warned_history: false,
            interactive,
        };
        if interactive
            && app.cfg.history.enabled
            && let Err(e) = app.open_history()
        {
            crate::look::print_warn(
                &app.theme,
                app.cfg.ui.screen_reader,
                &format!("history is off: {e:#}"),
            );
            app.warned_history = true;
        }
        Ok(app)
    }

    /// Reloads config, theme, and bundles (hot reload).
    pub fn reload(&mut self) {
        let cwd = self.shell.state().cwd().to_path_buf();
        self.cfg = load_config(&self.paths, &self.overrides, &cwd);
        self.last_project_cfg = cwd.join(".xsh.toml").is_file();
        self.theme = load_theme(&self.paths, &self.cfg);
        self.reload_bundles();
        self.shell
            .state_mut()
            .set_capture_stderr(self.interactive && self.cfg.shell.capture_stderr);
        self.shell
            .state_mut()
            .set_cdpath(self.cfg.shell.cdpath.clone());
        self.ai = None;
        self.comp_fingerprint = 0;
    }

    /// Re-reads installed bundles and forces the next effects refresh.
    pub fn reload_bundles(&mut self) {
        let (installed, broken) = self.store.list();
        for e in broken {
            crate::look::print_warn(
                &self.theme,
                self.cfg.ui.screen_reader,
                &format!("skipping a broken bundle: {e}"),
            );
        }
        self.installed = installed;
        self.last_env = None;
        self.comp_fingerprint = 0;
    }

    fn open_history(&mut self) -> Result<()> {
        const MAX_HISTORY_ENTRIES: usize = 50_000;
        let source = KeySource::from_mode(&self.cfg.history.key_source, KEYRING_SERVICE)?;
        let mut store = HistoryStore::open(&self.paths.history_db(), &source)?;
        let _ = store.prune_older_than(MAX_HISTORY_ENTRIES);
        self.history = Some(store);
        Ok(())
    }

    /// The history store, opened on demand.
    pub fn history_store(&mut self) -> Result<&mut HistoryStore> {
        if self.history.is_none() {
            self.open_history()
                .context("cannot open the history store")?;
        }
        self.history
            .as_mut()
            .context("history store is unavailable")
    }

    /// The start-up script: `shell.rc_file` inside the config directory. A
    /// name that leaves the directory falls back to `init.xsh`.
    pub fn rc_path(&self) -> PathBuf {
        let name = Path::new(&self.cfg.shell.rc_file);
        let safe = name
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        self.paths
            .config_dir()
            .join(if safe { name } else { Path::new("init.xsh") })
    }

    /// Records a finished command in the encrypted history.
    pub fn record_history(&mut self, line: &str, status: i32, took: Duration) {
        let ignore_space = self.cfg.history.ignore_space;
        let ignore_dups = self.cfg.history.ignore_dups;
        let enabled = self.cfg.history.enabled;
        if (ignore_space && line.starts_with(' ')) || !enabled || line.trim().is_empty() {
            return;
        }
        if self.history.is_none() {
            return;
        }
        if self.host.is_empty() {
            self.host = hostname();
        }
        let entry = NewEntry {
            command: line.trim().to_owned(),
            cwd: self.shell.state().cwd().display().to_string(),
            exit_code: Some(status),
            duration_ms: i64::try_from(took.as_millis()).ok(),
            host: self.host.clone(),
            session_id: self.session_id.clone(),
            ts: None,
        };
        let Some(h) = self.history.as_mut() else {
            return;
        };
        if let Err(e) = h.record_with_options(&entry, ignore_dups)
            && !self.warned_history
        {
            crate::look::print_warn(
                &self.theme,
                self.cfg.ui.screen_reader,
                &format!("could not save history: {e}"),
            );
            self.warned_history = true;
        }
    }

    /// Recomputes which bundles are active for the current directory and
    /// `PATH`, reloads project `.xsh.toml` when entering or leaving a project,
    /// and returns the `(bundle, command)` hooks to run.
    pub fn refresh_effects(&mut self) -> Vec<(String, String)> {
        let cwd = self.shell.state().cwd().to_path_buf();
        let path = self
            .shell
            .state()
            .var("PATH")
            .unwrap_or_default()
            .to_owned();
        if self.last_env.as_ref() == Some(&(cwd.clone(), path.clone())) {
            self.maybe_update_completion(&path);
            return Vec::new();
        }
        let has_proj = cwd.join(".xsh.toml").is_file();
        if has_proj || self.last_project_cfg {
            self.cfg = load_config(&self.paths, &self.overrides, &cwd);
            self.theme = load_theme(&self.paths, &self.cfg);
            self.shell
                .state_mut()
                .set_capture_stderr(self.interactive && self.cfg.shell.capture_stderr);
            self.shell
                .state_mut()
                .set_cdpath(self.cfg.shell.cdpath.clone());
            self.last_project_cfg = has_proj;
            self.comp_fingerprint = 0;
        }
        let mut hooks = self.active_bundles.transition(
            &self.installed,
            &cwd,
            OsStr::new(&path),
            &self.cfg.bundles.disabled,
            self.shell.state_mut(),
        );
        if !self.cfg.bundles.allow_hooks {
            hooks.clear();
        }
        self.effects = self.active_bundles.effects().clone();
        self.last_env = Some((cwd, path.clone()));
        self.comp_fingerprint = 0;
        self.maybe_update_completion(&path);
        hooks
    }

    /// Runs bundle hooks after the safety guard checks each one, preserving
    /// `$?` and `last_failure` with a per-hook timeout.
    pub async fn run_hooks(&mut self, hooks: Vec<(String, String)>) {
        for (bundle, command) in hooks {
            let verdict = check_command_with_aliases(&command, self.shell.state().aliases());
            if !verdict.is_allowed() {
                crate::look::print_warn(
                    &self.theme,
                    self.cfg.ui.screen_reader,
                    &format!("bundle `{bundle}`: hook not run: {verdict}"),
                );
                continue;
            }
            let status = self.shell.last_status();
            let prev_failure = self.shell.last_failure();
            let run = tokio::time::timeout(
                Duration::from_secs(5),
                self.shell.run_line(&format!(" {command}")),
            )
            .await;
            match run {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => crate::look::print_warn(
                    &self.theme,
                    self.cfg.ui.screen_reader,
                    &format!("bundle `{bundle}`: hook error: {e}"),
                ),
                Err(_) => crate::look::print_warn(
                    &self.theme,
                    self.cfg.ui.screen_reader,
                    &format!("bundle `{bundle}`: hook timed out after 5s"),
                ),
            }
            self.shell.state_mut().set_last_status(status);
            self.shell.set_last_failure(prev_failure);
        }
    }

    fn maybe_update_completion(&mut self, path: &str) {
        if !self.interactive {
            return;
        }
        let fp = completion_fingerprint(self, path);
        if fp == self.comp_fingerprint && self.comp_fingerprint != 0 {
            return;
        }
        self.comp_fingerprint = fp;
        self.update_completion(path);
    }

    fn update_completion(&self, path: &str) {
        // Only the interactive line editor reads completion data; scanning
        // `PATH` dominates the start-up time of scripts and `-c`.
        if !self.interactive {
            return;
        }
        let Ok(mut c) = self.comp.write() else {
            return;
        };
        let mut names: BTreeSet<String> = BUILTINS
            .iter()
            .chain(EXTRA_BUILTINS)
            .map(|(n, _)| (*n).to_owned())
            .collect();
        names.extend(self.shell.state().aliases().keys().cloned());
        names.extend(self.shell.function_names());
        names.extend(self.effects.completions.keys().cloned());
        c.builtins = BUILTINS
            .iter()
            .chain(EXTRA_BUILTINS)
            .map(|(n, _)| (*n).to_owned())
            .collect();
        c.commands = names.into_iter().collect();
        c.vars = self.shell.state().vars().keys().cloned().collect();
        c.aliases = self.shell.state().aliases().clone();
        c.colors = crate::highlight::Colors::new(
            &self.theme,
            self.cfg.ui.no_color || !self.cfg.ui.highlight,
        );
        let home = self.shell.state().home();
        let stamp = ssh_files_stamp(home.as_deref());
        if c.hosts_stamp != Some(stamp) {
            c.hosts = crate::highlight::ssh_hosts(home.as_deref());
            c.hosts_stamp = Some(stamp);
        }
        let mut themes: Vec<String> = rushy_tui::BUILTIN.iter().map(|s| (*s).to_owned()).collect();
        themes.extend(user_themes(&self.paths.themes_dir()));
        themes.sort();
        themes.dedup();
        c.themes = themes;
        c.bundles = self.installed.iter().map(|b| b.name().to_owned()).collect();
        let mut subs = self.effects.completions.clone();
        for (cmd, list) in crate::subcmds::TABLE {
            let e = subs.entry((*cmd).to_owned()).or_default();
            for s in *list {
                if !e.iter().any(|x| x == s) {
                    e.push((*s).to_owned());
                }
            }
            e.sort();
        }
        for (cmd, list) in [
            (
                "bundle",
                &["install", "remove", "list", "search", "update", "info"][..],
            ),
            (
                "history",
                &[
                    "search", "export", "import", "pause", "resume", "clear", "status",
                ][..],
            ),
            (
                "config",
                &["list", "get", "set", "unset", "edit", "path", "check"][..],
            ),
        ] {
            let e = subs.entry(cmd.to_owned()).or_default();
            for s in list {
                if !e.iter().any(|x| x == s) {
                    e.push((*s).to_owned());
                }
            }
            e.sort();
        }
        c.subs = subs;
        c.cwd = self.shell.state().cwd().to_path_buf();
        c.ai_file = self.paths.ai_file();
        if c.path_key != path {
            c.path_commands = scan_path(path);
            path.clone_into(&mut c.path_key);
        }
        c.known_commands = c.commands.iter().chain(&c.path_commands).cloned().collect();
    }

    /// Names for the command palette.
    pub fn palette_items(&self) -> Vec<rushy_tui::palette::Item> {
        let builtins: Vec<(&str, &str)> = BUILTINS.iter().chain(EXTRA_BUILTINS).copied().collect();
        let bundles: Vec<String> = self.installed.iter().map(|b| b.name().to_owned()).collect();
        let mut themes: Vec<String> = rushy_tui::BUILTIN.iter().map(|s| (*s).to_owned()).collect();
        themes.extend(user_themes(&self.paths.themes_dir()));
        themes.sort();
        themes.dedup();
        let mut seen = HashSet::new();
        let deduped_hist: Vec<String> = self
            .recent_commands(200)
            .into_iter()
            .rev()
            .filter(|cmd| seen.insert(cmd.clone()))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let mut out = rushy_tui::palette::items(
            &builtins,
            &bundles,
            self.shell.state().aliases(),
            &themes,
            &deduped_hist,
        );
        for name in self.shell.function_names() {
            out.push(rushy_tui::palette::Item {
                kind: rushy_tui::palette::Kind::Builtin,
                label: name.clone(),
                detail: "shell function".to_owned(),
                insert: name,
            });
        }
        for (label, detail, insert) in [
            ("ai: interactive chat", "xsh ai chat", "ai chat"),
            ("ai: Claude Code agent", "xsh ai claude", "ai claude "),
            ("ai: show provider status", "xsh ai status", "ai status"),
            ("ai: fix last failed command", "Alt-X", "ai fix"),
        ] {
            if !out.iter().any(|i| i.insert == insert) {
                out.push(rushy_tui::palette::Item {
                    kind: rushy_tui::palette::Kind::Ai,
                    label: label.to_owned(),
                    detail: detail.to_owned(),
                    insert: insert.to_owned(),
                });
            }
        }
        out
    }

    /// The newest `n` history entries, oldest first, from the encrypted store.
    pub fn recent_entries(&self, n: usize) -> Vec<Entry> {
        self.history
            .as_ref()
            .and_then(|h| h.recent_entries(n).ok())
            .unwrap_or_default()
    }

    /// The newest `n` commands, oldest first, from the store or the session.
    pub fn recent_commands(&self, n: usize) -> Vec<String> {
        if let Some(h) = &self.history {
            h.recent(n)
                .map(|v| v.into_iter().map(|e| e.command).collect())
                .unwrap_or_default()
        } else {
            let all = self.shell.state().history();
            all[all.len().saturating_sub(n)..].to_vec()
        }
    }

    /// A registry client for the configured URL.
    pub fn registry(&self) -> Result<RegistryClient> {
        Ok(RegistryClient::new(
            &self.cfg.bundles.registry_url,
            &self.cfg.bundles.allowed_hosts,
            self.paths.registry_cache(),
        )?)
    }

    /// Uses `model` instead of the configured one until it is set back to
    /// `None` (`ai --model`). Returns the previous value.
    pub fn set_model_override(&mut self, model: Option<String>) -> Option<String> {
        std::mem::replace(&mut self.model_override, model)
    }

    fn build_ai_runtime(&self, cfg: AiConfig) -> Result<AiRuntime> {
        cfg.validate()?;
        let lookup = |name: &str| {
            self.shell
                .state()
                .var(name)
                .map(str::to_owned)
                .or_else(|| std::env::var(name).ok())
        };
        let provider: Arc<dyn AiProvider> =
            Arc::from(rushy_ai::from_config_with_env(&cfg, None, &lookup)?);
        let review_provider =
            rushy_ai::review_provider_from_config_with_env(&cfg, &lookup)?.map(Arc::from);
        Ok(AiRuntime {
            cfg,
            provider,
            review_provider,
        })
    }

    /// The configured AI provider, created on first use.
    pub fn ai(&mut self) -> Result<AiRuntime> {
        if let Some(model) = self.model_override.clone() {
            // Not cached: the next command uses the configured model again.
            let mut cfg = AiConfig::load(&self.paths.ai_file())?;
            let name = cfg.default.provider.clone();
            cfg.providers.entry(name).or_default().model = Some(model.clone());
            cfg.default.model = Some(model);
            return self.build_ai_runtime(cfg);
        }
        if let Some(a) = &self.ai {
            return Ok(a.clone());
        }
        let cfg = AiConfig::load(&self.paths.ai_file())?;
        let rt = self.build_ai_runtime(cfg)?;
        self.ai = Some(rt.clone());
        Ok(rt)
    }

    /// The context sent with AI requests.
    pub async fn ai_context(&self, cfg: &AiConfig) -> Context {
        let shell = self.shell.state().var("SHELL").map(str::to_owned);
        let bundles: Vec<String> = self.effects.active.iter().cloned().collect();
        let history = self.recent_commands(cfg.context.history);
        Context::gather(
            &cfg.context,
            self.shell.state().cwd(),
            shell.as_deref(),
            &bundles,
            &history,
        )
        .await
    }

    /// Saves an encrypted transcript with optional model name and token usage.
    pub fn save_transcript_full(
        &mut self,
        kind: &str,
        provider: &str,
        model: Option<String>,
        usage: Option<TokenUsage>,
        messages: Vec<ChatMessage>,
    ) {
        if self.transcripts.is_none() {
            let source =
                match KeySource::from_mode(&self.cfg.history.key_source, rushy_ai::KEYRING_SERVICE)
                {
                    Ok(s) => s,
                    Err(e) => {
                        crate::look::print_warn(
                            &self.theme,
                            self.cfg.ui.screen_reader,
                            &format!("transcript not saved: {e}"),
                        );
                        return;
                    }
                };
            match TranscriptStore::open(self.paths.ai_dir(), &source) {
                Ok(store) => self.transcripts = Some(store),
                Err(e) => {
                    crate::look::print_warn(
                        &self.theme,
                        self.cfg.ui.screen_reader,
                        &format!("transcript not saved: {e}"),
                    );
                    return;
                }
            }
        }
        let mut t = Transcript::new(kind, now_ms(), provider, messages);
        if let Some(m) = model {
            t = t.with_model(m);
        }
        if let Some(u) = usage
            && !u.is_empty()
        {
            t = t.with_usage(Some(u));
        }
        if let Some(store) = &self.transcripts
            && let Err(e) = store.save(&t)
        {
            crate::look::print_warn(
                &self.theme,
                self.cfg.ui.screen_reader,
                &format!("transcript not saved: {e}"),
            );
        }
    }
}

/// Names of `*.toml` files in the themes directory.
pub fn user_themes(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let p = e.path();
                    (p.extension().is_some_and(|x| x == "toml"))
                        .then(|| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                        .flatten()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn scan_path(path: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for dir in std::env::split_paths(path) {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if is_exec(&e.path()) {
                out.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.into_iter().collect()
}
