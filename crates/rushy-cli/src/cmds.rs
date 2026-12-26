//! Implementations of `bundle`, `history`, `theme`, and `ai`.

use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use rushy_ai::agent::{self, AgentHost, Approval, CommandOutput, StepEvent, Stop};
use rushy_ai::{
    Assistant, ChatMessage, Failure, KeySpec, Settings, TokenUsage, Verdict,
    check_command_with_aliases,
};
use rushy_bundles::{Effects, Installed, Manifest};
use rushy_core::Shell;
use rushy_history::HistoryFilter;
use tokio::sync::mpsc;

use crate::agent_pane;
use crate::app::{AiRuntime, App, display_path, user_themes};
use crate::cli::{AiCmd, BundleCmd, ConfigCmd, HistoryArgs, HistoryCmd};
use crate::hud::{self, AgentChoice, Spinner, StepAction, SudoAuth, SuggestAction};
use crate::look;
use crate::pretty::{Pal, StepLog};
use crate::term;

// ---------------------------------------------------------------- config

/// `config list|get|set|unset|edit|path|check`.
#[expect(clippy::too_many_lines, reason = "dispatches all config subcommands")]
pub fn config(app: &mut App, cmd: ConfigCmd) -> Result<i32> {
    let tty = std::io::stdout().is_terminal();
    let color = tty && !app.cfg.ui.no_color && !app.theme.plain;
    match cmd {
        ConfigCmd::List => {
            let keys = rushy_config::keys()?;
            if tty {
                let mut rows = Vec::with_capacity(keys.len());
                for key in keys {
                    rows.push(vec![key.clone(), rushy_config::get_value(&app.cfg, &key)?]);
                }
                print!(
                    "{}",
                    look::render_table(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &["Key", "Value"],
                        &rows
                    )
                );
            } else {
                for key in keys {
                    println!("{key} = {}", rushy_config::get_value(&app.cfg, &key)?);
                }
            }
        }
        ConfigCmd::Get { key } => println!("{}", rushy_config::get_value(&app.cfg, &key)?),
        ConfigCmd::Set { key, value } => {
            rushy_config::set_value(&app.paths, &key, &value)?;
            app.reload();
            println!("{key} = {}", rushy_config::get_value(&app.cfg, &key)?);
        }
        ConfigCmd::Unset { key } => {
            rushy_config::unset_value(&app.paths, &key)?;
            app.reload();
            println!("{key} = {}", rushy_config::get_value(&app.cfg, &key)?);
        }
        ConfigCmd::Edit => {
            let editor = app
                .shell
                .state()
                .var("VISUAL")
                .or_else(|| app.shell.state().var("EDITOR"))
                .map(str::to_owned)
                .or_else(|| std::env::var("VISUAL").ok())
                .or_else(|| std::env::var("EDITOR").ok())
                .unwrap_or_else(|| "vi".to_owned());
            let file = app.paths.config_file();
            std::fs::create_dir_all(app.paths.config_dir())?;
            // The editor value may hold flags, as in `code -w`.
            let mut parts = editor.split_whitespace();
            let prog = parts.next().context("$EDITOR is empty")?;
            let status = std::process::Command::new(prog)
                .args(parts)
                .arg(&file)
                .status()
                .with_context(|| format!("cannot start `{prog}`"))?;
            app.reload();
            return Ok(status.code().unwrap_or(1));
        }
        ConfigCmd::Path => {
            let link = |p: &Path| {
                let disp = p.display().to_string();
                term::hyperlink(&format!("file://{disp}"), &disp, color)
            };
            println!("config:  {}", link(&app.paths.config_file()));
            println!("ai:      {}", link(&app.paths.ai_file()));
            println!("startup: {}", link(&app.rc_path()));
            println!("data:    {}", link(app.paths.data_dir()));
        }
        ConfigCmd::Check => {
            let cwd = app.shell.state().cwd().to_path_buf();
            let mut ok = true;
            match rushy_config::Loader::new(app.paths.clone())
                .project(cwd)
                .load()
            {
                Ok(_) => {}
                Err(e) => {
                    look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
                    ok = false;
                }
            }
            let ai_path = app.paths.ai_file();
            if ai_path.exists() {
                match rushy_ai::AiConfig::load(&ai_path).and_then(|c| c.validate()) {
                    Ok(()) => {}
                    Err(e) => {
                        look::print_error(
                            &app.theme,
                            app.cfg.ui.screen_reader,
                            &format!("{}: {e}", ai_path.display()),
                        );
                        ok = false;
                    }
                }
            }
            if ok {
                println!("config is valid");
            } else {
                return Ok(1);
            }
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------- z

/// `z [query...]` — frecency directory jump from encrypted history.
pub async fn jump(app: &mut App, query: &[String]) -> Result<i32> {
    let list_only = query.is_empty() || query.first().is_some_and(|q| q == "-l" || q == "--list");
    let filter = if list_only {
        query
            .iter()
            .skip(usize::from(
                query.first().is_some_and(|q| q == "-l" || q == "--list"),
            ))
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        query.join(" ")
    };
    let hits = {
        let h = app.history_store()?;
        h.top_dirs(&filter, 40)?
    };
    let home = app.shell.state().home();
    let existing: Vec<(String, f64)> = hits
        .into_iter()
        .filter(|(dir, _)| Path::new(dir).is_dir())
        .collect();
    if existing.is_empty() {
        look::print_error(
            &app.theme,
            app.cfg.ui.screen_reader,
            &format!("z: no matching directory for `{filter}`"),
        );
        return Ok(1);
    }
    if list_only {
        let rows: Vec<Vec<String>> = existing
            .into_iter()
            .take(15)
            .map(|(dir, score)| {
                vec![
                    format!("{score:.1}"),
                    display_path(Path::new(&dir), home.as_deref()),
                ]
            })
            .collect();
        print!(
            "{}",
            look::render_table(
                &app.theme,
                app.cfg.ui.screen_reader,
                &["Score", "Directory"],
                &rows
            )
        );
        return Ok(0);
    }
    let cur = app.shell.state().cwd().display().to_string();
    let target = existing
        .iter()
        .find(|(d, _)| d != &cur)
        .or_else(|| existing.first())
        .map(|(d, _)| d.clone())
        .unwrap_or(cur);
    let escaped = target.replace('\'', "'\\''");
    let _ = app.shell.run_line(&format!(" cd -- '{escaped}'")).await?;
    println!("{}", display_path(Path::new(&target), home.as_deref()));
    Ok(app.shell.last_status())
}

// ---------------------------------------------------------------- bundles

fn describe(m: &Manifest) {
    let p = &m.package;
    println!("{} {}", p.name, p.version);
    if !p.description.is_empty() {
        println!("  {}", p.description);
    }
    for (label, value) in [("author", &p.author), ("license", &p.license)] {
        if !value.is_empty() {
            println!("  {label}: {value}");
        }
    }
    if let Some(v) = &p.min_rushy_version {
        println!("  needs xsh: {v} or later");
    }
    let r = &m.bundle;
    if !r.detect.is_empty() {
        println!("  active when: {}", r.detect.join(", "));
    }
    if !r.requires_commands.is_empty() {
        println!("  requires commands: {}", r.requires_commands.join(", "));
    }
    println!(
        "  provides: {} aliases, {} variables{}{}",
        m.aliases.len(),
        m.env.len(),
        m.prompt
            .as_ref()
            .map_or_else(String::new, |s| format!(", prompt segment `{}`", s.segment)),
        if m.completion.commands.is_empty() {
            String::new()
        } else {
            format!(", completions for {}", m.completion.commands.join(", "))
        }
    );
    for h in &m.hooks {
        println!("  hook on {:?}: {}", h.on, h.run);
    }
}

fn is_path(name: &str) -> bool {
    name.starts_with('.') || name.contains(std::path::MAIN_SEPARATOR) || name.contains('/')
}

fn list_row(b: &Installed, active: bool) {
    println!(
        "{:<12} {:<8} {:<7} {}",
        b.name(),
        b.manifest.package.version,
        if active { "active" } else { "idle" },
        b.manifest.package.description
    );
}

/// `bundle ...`
#[expect(clippy::too_many_lines, reason = "dispatches all bundle subcommands")]
pub async fn bundle(app: &mut App, cmd: BundleCmd) -> Result<i32> {
    match cmd {
        BundleCmd::Install { name } => {
            let inst = if is_path(&name) {
                app.store.install_dir(Path::new(&name))?
            } else {
                let dl = app.registry()?.fetch(&name).await?;
                app.store.install(&dl)?
            };
            println!(
                "installed {} {}",
                inst.name(),
                inst.manifest.package.version
            );
            if !inst.manifest.hooks.is_empty() {
                println!(
                    "note: it defines {} hook command(s); each one is checked by the safety guard before it runs:",
                    inst.manifest.hooks.len()
                );
                for h in &inst.manifest.hooks {
                    println!("  hook on {:?}: {}", h.on, h.run);
                }
            }
            app.reload_bundles();
            Ok(0)
        }
        BundleCmd::Remove { name } => {
            app.store.remove(&name)?;
            println!("removed {name}");
            app.reload_bundles();
            Ok(0)
        }
        BundleCmd::List => {
            let (list, broken) = app.store.list();
            for e in &broken {
                look::print_warn(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("broken bundle: {e}"),
                );
            }
            if list.is_empty() {
                println!("no bundles installed; try `bundle search` or `bundle install <name>`");
                return Ok(0);
            }
            let path = app.shell.state().var("PATH").unwrap_or_default().to_owned();
            let fx = Effects::compute(
                &list,
                app.shell.state().cwd(),
                std::ffi::OsStr::new(&path),
                &app.cfg.bundles.disabled,
            );
            if std::io::stdout().is_terminal() {
                let rows: Vec<Vec<String>> = list
                    .iter()
                    .map(|b| {
                        vec![
                            b.name().to_owned(),
                            b.manifest.package.version.clone(),
                            if fx.active.contains(b.name()) {
                                "active".to_owned()
                            } else {
                                "idle".to_owned()
                            },
                            b.manifest.package.description.clone(),
                        ]
                    })
                    .collect();
                print!(
                    "{}",
                    look::render_table(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &["Bundle", "Version", "State", "Description"],
                        &rows
                    )
                );
            } else {
                for b in &list {
                    list_row(b, fx.active.contains(b.name()));
                }
            }
            Ok(i32::from(!broken.is_empty()))
        }
        BundleCmd::Search { query } => {
            let (hits, src) = app.registry()?.search(&query).await?;
            if matches!(src, rushy_bundles::IndexSource::Cache) {
                look::print_warn(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    "offline; showing the cached registry",
                );
            }
            if hits.is_empty() {
                println!("no bundles match `{query}`");
                return Ok(1);
            }
            if std::io::stdout().is_terminal() {
                let rows: Vec<Vec<String>> = hits
                    .into_iter()
                    .map(|h| {
                        let mark = if app.store.get(&h.name).is_ok() {
                            "*"
                        } else {
                            ""
                        };
                        vec![format!("{mark}{}", h.name), h.version, h.description]
                    })
                    .collect();
                print!(
                    "{}",
                    look::render_table(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &["Bundle", "Version", "Description"],
                        &rows
                    )
                );
            } else {
                for h in hits {
                    let mark = if app.store.get(&h.name).is_ok() {
                        "*"
                    } else {
                        " "
                    };
                    println!("{mark} {:<12} {:<8} {}", h.name, h.version, h.description);
                }
            }
            Ok(0)
        }
        BundleCmd::Update(args) => update(app, args.name, args.all).await,
        BundleCmd::Info { name } => {
            if let Ok(b) = app.store.get(&name) {
                describe(&b.manifest);
                println!("  installed at {}", b.dir.display());
                return Ok(0);
            }
            let (index, src) = app.registry()?.index().await?;
            if matches!(src, rushy_bundles::IndexSource::Cache) {
                look::print_warn(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    "offline; showing the cached registry",
                );
            }
            let Some(e) = index.bundles.iter().find(|b| b.name == name) else {
                bail!("no bundle named `{name}` is installed or in the registry");
            };
            println!("{} {} (not installed)", e.name, e.version);
            println!("  {}", e.description);
            println!("  source: {}", e.repo);
            println!("  install with: bundle install {name}");
            Ok(0)
        }
    }
}

async fn update(app: &mut App, name: Option<String>, all: bool) -> Result<i32> {
    let term_int = app.cfg.shell.terminal_integration;
    term::progress_indeterminate(term_int);
    let client = app.registry()?;
    let (index, src) = client.index_with_refresh(true).await?;
    if matches!(src, rushy_bundles::IndexSource::Cache) {
        look::print_warn(
            &app.theme,
            app.cfg.ui.screen_reader,
            "offline; comparing against the cached registry",
        );
    }
    let targets: Vec<String> = match name {
        Some(n) if !all => vec![n],
        _ => app
            .store
            .list()
            .0
            .iter()
            .map(|b| b.name().to_owned())
            .collect(),
    };
    let total = targets.len().max(1);
    let mut failed = false;
    for (idx, t) in targets.into_iter().enumerate() {
        let pct = u8::try_from(((idx + 1) * 100 / total).min(100)).unwrap_or(100);
        term::progress_set(term_int, pct);
        let step = async {
            let cur = app.store.get(&t)?;
            let old = semver::Version::parse(&cur.manifest.package.version)?;
            let Some(entry) = index.bundles.iter().find(|b| b.name == t) else {
                println!("{t}: not in the registry (local bundle)");
                return Ok::<(), anyhow::Error>(());
            };
            let new = semver::Version::parse(&entry.version)?;
            if new > old {
                app.store.install(&client.download(entry).await?)?;
                println!("{t}: {old} -> {new}");
            } else {
                println!("{t}: up to date ({old})");
            }
            Ok(())
        };
        if let Err(e) = step.await {
            look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{t}: {e:#}"));
            failed = true;
        }
    }
    if failed {
        term::progress_error(term_int, 100);
    } else {
        term::progress_clear(term_int);
    }
    app.reload_bundles();
    Ok(i32::from(failed))
}

// ---------------------------------------------------------------- history

fn when(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts).map_or_else(String::new, |d| {
        d.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
}

fn fmt_ms(ms: Option<i64>) -> String {
    let Some(ms) = ms.filter(|&m| m >= 0) else {
        return String::new();
    };
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        #[expect(clippy::cast_precision_loss, reason = "duration display precision")]
        let s = ms as f64 / 1000.0;
        format!("{s:.1}s")
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn print_history_entries(app: &App, entries: &[rushy_history::Entry]) {
    if !std::io::stdout().is_terminal() {
        for e in entries {
            println!("{:>6}  {}  {}", e.id, when(e.ts), e.command);
        }
        return;
    }
    if entries.is_empty() {
        return;
    }
    let home = app.shell.state().home();
    let ascii = app.cfg.ui.screen_reader;
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|e| {
            let status = match e.exit_code {
                Some(0) => {
                    if ascii {
                        "ok".to_owned()
                    } else {
                        "✓".to_owned()
                    }
                }
                Some(c) => {
                    let badge = look::format_exit_badge(c);
                    if ascii {
                        format!("x {badge}")
                    } else {
                        format!("✗ {badge}")
                    }
                }
                None => String::new(),
            };
            vec![
                e.id.to_string(),
                when(e.ts),
                status,
                fmt_ms(e.duration_ms),
                display_path(Path::new(&e.cwd), home.as_deref()),
                e.command.clone(),
            ]
        })
        .collect();
    print!(
        "{}",
        look::render_table(
            &app.theme,
            ascii,
            &["ID", "Time", "Exit", "Took", "Dir", "Command"],
            &rows
        )
    );
}

/// `history ...`
pub fn history(app: &mut App, args: HistoryArgs) -> Result<i32> {
    let cmd = match (args.cmd, args.clear) {
        (Some(c), _) => c,
        (None, true) => HistoryCmd::Clear,
        (None, false) => {
            let entries = {
                let h = app.history_store()?;
                match args.count {
                    Some(n) => h.recent(n)?,
                    None => h.all()?,
                }
            };
            print_history_entries(app, &entries);
            return Ok(0);
        }
    };
    let cur_cwd = app.shell.state().cwd().display().to_string();
    match cmd {
        HistoryCmd::Search {
            query,
            limit,
            cwd,
            ok,
        } => {
            let filter = HistoryFilter {
                cwd: cwd.then_some(cur_cwd),
                only_success: ok,
                deduplicate: false,
            };
            let found: Vec<rushy_history::Entry> = {
                let h = app.history_store()?;
                h.search_filtered(&query.join(" "), &filter, limit)?
                    .into_iter()
                    .map(|hit| hit.entry)
                    .collect()
            };
            print_history_entries(app, &found);
            Ok(i32::from(found.is_empty()))
        }
        HistoryCmd::Export { format, output } => {
            let h = app.history_store()?;
            if format != "json" {
                bail!("unsupported format `{format}`; only json is available");
            }
            if let Some(path) = output {
                let file = std::fs::File::create(&path)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                h.export_json(std::io::BufWriter::new(file))?;
            } else {
                h.export_json(std::io::stdout().lock())?;
                println!();
            }
            Ok(0)
        }
        HistoryCmd::Import { file } => {
            let h = app.history_store()?;
            let n = if file == Path::new("-") {
                h.import_json(std::io::stdin().lock())?
            } else {
                let f = std::fs::File::open(&file)
                    .with_context(|| format!("cannot read {}", file.display()))?;
                h.import_json(std::io::BufReader::new(f))?
            };
            println!("imported {n} entries");
            Ok(0)
        }
        HistoryCmd::Pause => {
            app.history_store()?.pause()?;
            println!("history is paused; nothing is recorded until `history resume`");
            Ok(0)
        }
        HistoryCmd::Resume => {
            app.history_store()?.resume()?;
            println!("history is recording");
            Ok(0)
        }
        HistoryCmd::Clear => {
            app.history_store()?.clear()?;
            app.shell.state_mut().clear_history();
            Ok(0)
        }
        HistoryCmd::Status => {
            println!(
                "history is {}",
                if app.history_store()?.is_paused()? {
                    "paused"
                } else {
                    "recording"
                }
            );
            Ok(0)
        }
    }
}

// ------------------------------------------------------------------ theme

/// `theme [name]`
pub fn theme(app: &mut App, name: Option<String>) -> Result<i32> {
    match name {
        None => {
            let mut names: Vec<String> =
                rushy_tui::BUILTIN.iter().map(|s| (*s).to_owned()).collect();
            names.extend(user_themes(&app.paths.themes_dir()));
            names.sort();
            names.dedup();
            let show_swatches =
                std::io::stdout().is_terminal() && !app.cfg.ui.no_color && !app.theme.plain;
            let width = names.iter().map(String::len).max().unwrap_or(12);
            for n in names {
                let mark = if n == app.cfg.ui.theme { "*" } else { " " };
                if show_swatches && let Ok(t) = rushy_tui::Theme::load(&app.paths.themes_dir(), &n)
                {
                    let swatches = if t.plain {
                        "(plain)".to_owned()
                    } else {
                        [t.background, t.foreground, t.accent, t.success, t.error]
                            .into_iter()
                            .map(look::swatch)
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    println!("{mark} {n:<width$}  {swatches}");
                } else {
                    println!("{mark} {n}");
                }
            }
            Ok(0)
        }
        Some(n) => {
            let t = rushy_tui::Theme::load(&app.paths.themes_dir(), &n)?;
            rushy_config::set_theme(&app.paths, &n)?;
            app.theme = t;
            app.cfg.ui.theme.clone_from(&n);
            println!("theme: {n}");
            Ok(0)
        }
    }
}

// --------------------------------------------------------------------- ai

/// What the user chose for a suggested command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Put it in the prompt for editing.
    Insert(String),
    /// Run it now.
    Run(String),
    /// Do nothing.
    Cancel,
}

/// The answer of [`ask`] when the user presses Ctrl-C.
const INTERRUPTED: &str = "\x03";

fn read_cooked() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_lowercase()
}

/// Reads one line in raw mode, so Ctrl-C can end a read that a plain blocking
/// read would keep. That read would also take the keys of the next prompt.
fn read_raw(stop: &AtomicBool) -> String {
    if enable_raw_mode().is_err() {
        return read_cooked();
    }
    let mut s = String::new();
    while !stop.load(Ordering::SeqCst) {
        match event::poll(Duration::from_millis(100)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break,
        }
        let Ok(Event::Key(k)) = event::read() else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                INTERRUPTED.clone_into(&mut s);
                break;
            }
            KeyCode::Enter => break,
            KeyCode::Backspace => {
                if s.pop().is_some() {
                    eprint!("\x08 \x08");
                }
            }
            KeyCode::Char(c) => {
                s.push(c);
                eprint!("{c}");
            }
            _ => {}
        }
        let _ = std::io::stderr().flush();
    }
    let _ = disable_raw_mode();
    eprintln!();
    s.trim().to_lowercase()
}

/// Ends the raw read when the caller stops waiting for it.
struct StopRead(Arc<AtomicBool>);

impl Drop for StopRead {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn ask(prompt: &str) -> String {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopRead(Arc::clone(&stop));
    let tty = std::io::stdin().is_terminal();
    tokio::task::spawn_blocking(move || if tty { read_raw(&stop) } else { read_cooked() })
        .await
        .unwrap_or_default()
}

/// Runs `work`, and gives up on it when the user presses Ctrl-C. Use it only
/// for work that is safe to drop, such as a request to the model.
async fn until_interrupt<T>(work: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        v = work => Ok(v),
        Ok(()) = tokio::signal::ctrl_c() => bail!("stopped"),
    }
}

async fn git_status(cwd: &Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new("git")
            .args(["status", "--short"])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn make_assistant<'a>(
    rt: &'a AiRuntime,
    aliases: &'a std::collections::BTreeMap<String, String>,
) -> Assistant<'a> {
    let mut a = Assistant::new(&*rt.provider, Settings::from(&rt.cfg)).with_aliases(aliases);
    if let Some(rev) = &rt.review_provider {
        a = a.with_review_provider(&**rev);
    }
    a
}

async fn confirm(
    assistant: &Assistant<'_>,
    ctx: &rushy_ai::Context,
    pal: &Pal,
    command: &str,
    allow_insert: bool,
) -> Choice {
    let mut spin = Spinner::start(pal, "Checking safety…");
    let res = until_interrupt(assistant.check(command, ctx)).await;
    spin.stop();
    let Ok(verdict) = res else {
        eprintln!("stopped");
        return Choice::Cancel;
    };
    if let Verdict::Block { .. } = &verdict {
        print!("{}", pal.refused(&format!("refused: {verdict}")));
        return Choice::Cancel;
    }
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        eprint!("{}", pal.confirm_bar(allow_insert));
        let _ = std::io::stderr().flush();
        return match hud::ask_suggest_action(pal, allow_insert).await {
            SuggestAction::Insert => Choice::Insert(command.to_owned()),
            SuggestAction::Run => Choice::Run(command.to_owned()),
            SuggestAction::Cancel | SuggestAction::Interrupted => Choice::Cancel,
        };
    }
    let prompt = if allow_insert {
        "[i]nsert in prompt (default), [r]un now, [c]ancel? "
    } else {
        "[r]un now, [c]ancel (default)? "
    };
    match ask(prompt).await.as_str() {
        "r" | "run" | "y" | "yes" => Choice::Run(command.to_owned()),
        "" | "i" | "insert" if allow_insert => Choice::Insert(command.to_owned()),
        _ => Choice::Cancel,
    }
}

/// Turns `text` into a command, shows it, runs the safety checks, and asks
/// what to do. Used by `Ctrl-Space` and `ai suggest`.
pub async fn suggest(app: &mut App, text: &str, allow_insert: bool) -> Result<Choice> {
    let rt = app.ai()?;
    let ctx = app.ai_context(&rt.cfg).await;
    let aliases = app.shell.state().aliases().clone();
    let assistant = make_assistant(&rt, &aliases);
    let pal = Pal::for_app(app);
    let mut spin = Spinner::start(&pal, "Thinking…");
    let res = until_interrupt(assistant.suggest_stream(text, &ctx, None)).await;
    spin.stop();
    let (s, usage) = res??;
    let model = rt.cfg.model(&rt.cfg.default.provider);
    app.save_transcript_full(
        "suggest",
        rt.provider.name(),
        Some(model),
        usage,
        vec![
            ChatMessage::user(text),
            ChatMessage::assistant(format!("{} -- {}", s.command, s.explanation), Vec::new()),
        ],
    );
    if s.command.trim().is_empty() {
        print!("{}", pal.answer(&format!("no command: {}", s.explanation)));
        if let Some(u) = &usage {
            eprint!("{}", pal.usage_line(u));
        }
        return Ok(Choice::Cancel);
    }
    print!("{}", pal.suggestion(&s.command, &s.explanation));
    if let Some(u) = &usage {
        eprint!("{}", pal.usage_line(u));
    }
    Ok(confirm(&assistant, &ctx, &pal, &s.command, allow_insert).await)
}

/// Suggests a fix for the last failed command. With `allow_insert`, the user
/// can insert the fix into the prompt to edit before running.
pub async fn fix(app: &mut App, allow_insert: bool) -> Result<Choice> {
    let Some(last) = app.shell.last_failure() else {
        look::print_error(
            &app.theme,
            app.cfg.ui.screen_reader,
            "no failed command in this session; run `ai fix` at the xsh prompt after a command fails",
        );
        return Ok(Choice::Cancel);
    };
    let rt = app.ai()?;
    let ctx = app.ai_context(&rt.cfg).await;
    let aliases = app.shell.state().aliases().clone();
    let assistant = make_assistant(&rt, &aliases);
    let git = if rt.cfg.context.git_status {
        git_status(&last.cwd).await
    } else {
        None
    };
    if last.stderr.is_empty() && !app.cfg.shell.capture_stderr {
        look::print_warn(
            &app.theme,
            app.cfg.ui.screen_reader,
            "shell.capture_stderr is off, so the error text is not available",
        );
    }
    let failure = Failure {
        command: last.command.clone(),
        stderr: last.stderr.clone(),
        exit_code: last.exit_code,
        cwd: last.cwd.display().to_string(),
        git_status: git,
    };
    let pal = Pal::for_app(app);
    let mut spin = Spinner::start(&pal, "Analyzing failure…");
    let res = until_interrupt(assistant.fix_stream(&failure, &ctx, None)).await;
    spin.stop();
    let (s, usage) = res??;
    let model = rt.cfg.model(&rt.cfg.default.provider);
    app.save_transcript_full(
        "fix",
        rt.provider.name(),
        Some(model),
        usage,
        vec![
            ChatMessage::user(format!(
                "{} (exit {})\n{}",
                failure.command, failure.exit_code, failure.stderr
            )),
            ChatMessage::assistant(format!("{} -- {}", s.command, s.explanation), Vec::new()),
        ],
    );
    if s.command.trim().is_empty() {
        print!("{}", pal.answer(&s.explanation));
        if let Some(u) = &usage {
            eprint!("{}", pal.usage_line(u));
        }
        return Ok(Choice::Cancel);
    }
    print!("{}", pal.suggestion(&s.command, &s.explanation));
    if let Some(u) = &usage {
        eprint!("{}", pal.usage_line(u));
    }
    Ok(confirm(&assistant, &ctx, &pal, &s.command, allow_insert).await)
}

/// How an agent run handles step approvals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    /// Ask before every command (ignores `autopilot` default).
    Ask,
    /// Autopilot: run commands without prompting (safety guard stays on).
    Auto,
    /// Use the user's configured default in `ai.toml`.
    ConfigDefault,
}

/// The terminal side of an agent run: futuristic step cards, inline approvals,
/// live animated thinking indicator, and command execution in this terminal.
/// `ai agent`, `ai <prompt>`, and `ai claude` share it.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent agent UI state flags"
)]
pub(crate) struct CliHost<'a> {
    pub(crate) shell: &'a mut Shell,
    pub(crate) ask_each: bool,
    /// Step cap shown in step headers (`01/10`, `01/50`).
    pub(crate) limit: Option<usize>,
    /// A command runs in this terminal, so Ctrl-C reaches it first.
    pub(crate) busy: Arc<AtomicBool>,
    /// The user pressed Ctrl-C during a command in this terminal.
    pub(crate) interrupted: Arc<AtomicBool>,
    /// Colors, glyphs, and width for the HUD.
    pub(crate) pal: Pal,
    /// Active thinking spinner, cleared before any other output prints.
    pub(crate) spinner: Option<Spinner>,
    /// Elapsed runtime of the last command.
    pub(crate) last_elapsed: Duration,
    /// Whether the last step streamed live output in the terminal.
    pub(crate) last_ran_live: bool,
    /// Whether the current assistant turn already streamed text deltas live.
    pub(crate) streamed_text: bool,
    /// Whether OSC 9;4 terminal progress bars are enabled.
    pub(crate) term_int: bool,
    /// Every step so far, for the report at the end.
    pub(crate) steps: Vec<StepLog>,
}

impl CliHost<'_> {
    /// Stops and erases the live thinking spinner before printing anything else.
    pub(crate) fn clear_thinking(&mut self) {
        if let Some(mut s) = self.spinner.take() {
            s.stop();
        }
    }
}

#[async_trait]
impl AgentHost for CliHost<'_> {
    async fn approve(&mut self, step: usize, command: &str, reason: &str) -> Approval {
        self.clear_thinking();
        eprint!(
            "{}",
            self.pal.step_head(step, self.limit, command, reason, false)
        );
        if !self.ask_each {
            return Approval::Run;
        }
        eprint!("{}", self.pal.step_action_bar());
        let action = hud::ask_step_action(&self.pal).await;
        match action {
            StepAction::Run => Approval::Run,
            StepAction::AutoRest => {
                self.ask_each = false;
                let icon = if self.pal.is_ascii() { "*" } else { "◈" };
                eprintln!(
                    "{}  {}",
                    self.pal.rail(),
                    self.pal.cyber_bold(&format!(
                        "{icon} Switched to Agent auto (safety guard & sudo prompts active)"
                    ))
                );
                Approval::Run
            }
            StepAction::Skip => {
                eprint!("{}", self.pal.step_note(false, "skipped"));
                self.steps.push(StepLog {
                    command: command.to_owned(),
                    result: "skipped".to_owned(),
                    output: String::new(),
                });
                Approval::Skip
            }
            StepAction::Abort => {
                eprint!("{}", self.pal.step_note(true, "aborted"));
                self.steps.push(StepLog {
                    command: command.to_owned(),
                    result: "stopped".to_owned(),
                    output: String::new(),
                });
                Approval::Abort
            }
        }
    }

    async fn run(&mut self, command: &str) -> CommandOutput {
        let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let user = self
            .shell
            .state()
            .var("USER")
            .filter(|u| !u.is_empty())
            .unwrap_or("sudo")
            .to_owned();

        let mut sudo_prompted = false;
        if tty && hud::command_uses_sudo(command) && !hud::sudo_has_ticket().await {
            sudo_prompted = true;
            match hud::ensure_sudo_auth(&self.pal, &user).await {
                SudoAuth::Authenticated => {}
                SudoAuth::Declined => {
                    self.last_elapsed = Duration::ZERO;
                    self.last_ran_live = false;
                    return CommandOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "sudo authentication declined by user\n".to_owned(),
                    };
                }
                SudoAuth::Interrupted => {
                    self.interrupted.store(true, Ordering::SeqCst);
                    self.last_elapsed = Duration::ZERO;
                    self.last_ran_live = false;
                    return CommandOutput {
                        status: 130,
                        stdout: String::new(),
                        stderr: "interrupted\n".to_owned(),
                    };
                }
            }
        }

        // Output streams live right here in the same terminal.
        self.last_ran_live = true;
        eprint!("{}", self.pal.step_output_bar());
        let _ = std::io::stderr().flush();
        let started = Instant::now();
        self.busy.store(true, Ordering::SeqCst);
        let mut out = agent_pane::run_logged(self.shell, command).await;
        self.busy.store(false, Ordering::SeqCst);
        self.last_elapsed = started.elapsed();

        if !sudo_prompted
            && tty
            && out.status != 0
            && !self.interrupted.load(Ordering::SeqCst)
            && hud::stderr_needs_sudo_password(&out.stderr)
        {
            if !out.stderr.ends_with('\n') && !out.stderr.is_empty() {
                eprintln!();
            }
            match hud::ensure_sudo_auth(&self.pal, &user).await {
                SudoAuth::Authenticated => {
                    eprint!("{}", self.pal.step_output_bar());
                    let _ = std::io::stderr().flush();
                    let retry_started = Instant::now();
                    self.busy.store(true, Ordering::SeqCst);
                    out = agent_pane::run_logged(self.shell, command).await;
                    self.busy.store(false, Ordering::SeqCst);
                    self.last_elapsed = retry_started.elapsed();
                }
                SudoAuth::Declined => {
                    self.last_ran_live = false;
                }
                SudoAuth::Interrupted => {
                    self.interrupted.store(true, Ordering::SeqCst);
                    self.last_ran_live = false;
                    out.status = 130;
                }
            }
        }

        out
    }

    #[expect(clippy::too_many_lines, reason = "handles all StepEvent variants")]
    fn event(&mut self, event: StepEvent<'_>) {
        match event {
            StepEvent::TextDelta(delta) => {
                self.clear_thinking();
                if !self.streamed_text {
                    eprint!("\n{}  ", self.pal.rail());
                    self.streamed_text = true;
                }
                let formatted = sanitize_stream_chunk(&delta)
                    .replace('\n', &format!("\n{}  ", self.pal.rail()));
                eprint!("{formatted}");
                let _ = std::io::stderr().flush();
            }
            StepEvent::CheckingSafety(_) => {
                if let Some(spin) = &self.spinner {
                    spin.set_label("Checking safety…");
                } else {
                    self.spinner = Some(Spinner::start(&self.pal, "Checking safety…"));
                }
            }
            StepEvent::Retry { attempt, wait_ms } => {
                let msg = format!("Retrying (attempt {attempt}, {wait_ms}ms)…");
                if let Some(spin) = &self.spinner {
                    spin.set_label(msg);
                } else {
                    self.spinner = Some(Spinner::start(&self.pal, &msg));
                }
            }
            StepEvent::Thinking => {
                if self.streamed_text {
                    eprintln!();
                    self.streamed_text = false;
                }
                self.clear_thinking();
                let label = if self.steps.is_empty() {
                    "Synthesizing plan…"
                } else {
                    "Analyzing output…"
                };
                self.spinner = Some(Spinner::start(&self.pal, label));
            }
            StepEvent::Said { text } => {
                self.clear_thinking();
                if self.streamed_text {
                    eprintln!();
                    self.streamed_text = false;
                } else {
                    eprint!("\n{}", self.pal.said(text));
                }
            }
            StepEvent::Blocked {
                step,
                command,
                reason,
            } => {
                if self.streamed_text {
                    eprintln!();
                    self.streamed_text = false;
                }
                self.clear_thinking();
                eprint!(
                    "{}",
                    self.pal.step_head(step, self.limit, command, "", true)
                );
                eprint!(
                    "{}",
                    self.pal.step_note(true, &format!("refused: {reason}"))
                );
                self.steps.push(StepLog {
                    command: command.to_owned(),
                    result: "refused".to_owned(),
                    output: reason,
                });
            }
            StepEvent::Ran {
                step,
                command,
                output,
            } => {
                if self.streamed_text {
                    eprintln!();
                    self.streamed_text = false;
                }
                self.clear_thinking();
                if let Some(limit) = self.limit
                    && limit > 0
                {
                    let pct = u8::try_from((step * 100 / limit).min(99)).unwrap_or(99);
                    term::progress_set(self.term_int, pct);
                }
                let dur = Pal::fmt_elapsed(self.last_elapsed);
                self.steps.push(StepLog {
                    command: command.to_owned(),
                    result: if output.status == 0 {
                        format!("ok (exit 0 · {dur})")
                    } else {
                        format!("failed (exit {} · {dur})", output.status)
                    },
                    output: StepLog::last_line(&output.stdout, &output.stderr),
                });
                if self.last_ran_live {
                    if output.stdout.trim().is_empty() && output.stderr.trim().is_empty() {
                        eprint!("{}", self.pal.card_no_output());
                    } else {
                        let needs_nl = if output.stdout.is_empty() {
                            !output.stderr.ends_with('\n')
                        } else {
                            !output.stdout.ends_with('\n')
                        };
                        if needs_nl {
                            eprintln!();
                        }
                    }
                }
                eprint!("{}", self.pal.step_done(output.status, self.last_elapsed));
            }
        }
    }

    fn stopped(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    fn extra_tools(&self) -> Vec<rushy_ai::ToolSpec> {
        const ALLOWED: &[&str] = &["read_file", "list_dir", "find_files", "search_text"];
        crate::mcp::tools()
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let name = t["name"].as_str()?;
                if !ALLOWED.contains(&name) {
                    return None;
                }
                Some(rushy_ai::ToolSpec {
                    name: name.to_owned(),
                    description: t["description"].as_str().unwrap_or_default().to_owned(),
                    parameters: t["inputSchema"].clone(),
                })
            })
            .collect()
    }

    async fn run_tool(
        &mut self,
        _step: usize,
        name: &str,
        args: &serde_json::Value,
    ) -> Option<String> {
        if !matches!(
            name,
            "read_file" | "list_dir" | "find_files" | "search_text"
        ) {
            return None;
        }
        let Ok(root) = self.shell.state().cwd().canonicalize() else {
            return Some("error: working directory is not available".to_owned());
        };
        let res = match name {
            "read_file" => crate::mcp::read_file(&root, args),
            "list_dir" => crate::mcp::list_dir(&root, args),
            "find_files" => crate::mcp::find_files(&root, args),
            "search_text" => crate::mcp::search_text(&root, args),
            _ => return None,
        };
        Some(match res {
            Ok(text) => text,
            Err(e) => format!("error: {e}"),
        })
    }

    fn refresh_context(&self) -> Option<String> {
        let cwd = self.shell.state().cwd();
        let mut out = format!(
            "Working directory: {}\nLast exit status: {}",
            cwd.display(),
            self.shell.last_status(),
        );
        if let Some(vals) = rushy_tui::segment_values("git", cwd)
            && let Some(branch) = vals.get("branch")
        {
            out.push_str("\nGit branch: ");
            out.push_str(branch);
        }
        Some(out)
    }
}

fn format_key_spec(spec: &KeySpec) -> String {
    match spec {
        KeySpec::Keyring { keyring } => format!("keychain ({keyring})"),
        KeySpec::Env { env } => format!("env ${env}"),
    }
}

fn ai_status(app: &App) -> Result<i32> {
    let cfg = rushy_ai::AiConfig::load(&app.paths.ai_file())?;
    let name = cfg.default.provider.clone();
    println!("provider: {name}");
    println!("model: {}", cfg.model(&name));
    if let Some(rev) = &cfg.default.review_model {
        println!("review model: {rev}");
    }
    println!("timeout: {}s", cfg.default.timeout_secs);
    let p = cfg.provider(&name);
    let base = p.chat_base();
    match (&name[..], p.api_key) {
        ("custom", key) => {
            println!("endpoint: {}", base.as_deref().unwrap_or("not set"));
            match key {
                Some(k) => println!("api key: {}", format_key_spec(&k)),
                None => println!("api key: none"),
            }
        }
        ("ollama", _) => println!(
            "endpoint: {}",
            p.base_url.as_deref().unwrap_or("http://localhost:11434")
        ),
        (_, Some(k)) => println!("api key: {}", format_key_spec(&k)),
        (_, None) => println!("api key: env ${}_API_KEY", name.to_uppercase()),
    }
    println!("config: {}", app.paths.ai_file().display());
    Ok(0)
}

pub(crate) fn sanitize_stream_chunk(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    for c in chunk.chars() {
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

async fn ai_explain(app: &mut App, command: &str) -> Result<i32> {
    let rt = app.ai()?;
    let ctx = app.ai_context(&rt.cfg).await;
    let aliases = app.shell.state().aliases().clone();
    let assistant = make_assistant(&rt, &aliases);
    let pal = Pal::for_app(app);
    let stream_tty = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
    let mut spin = Spinner::start(&pal, "Thinking…");
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let fut = assistant.explain_stream(command, &ctx, stream_tty.then_some(tx));
    tokio::pin!(fut);
    let mut streamed = false;
    let res = loop {
        tokio::select! {
            r = &mut fut => break Ok(r),
            Some(delta) = rx.recv(), if stream_tty => {
                if !streamed {
                    spin.stop();
                    eprintln!();
                    streamed = true;
                }
                eprint!("{}", sanitize_stream_chunk(&delta));
                let _ = std::io::stderr().flush();
            }
            Ok(()) = tokio::signal::ctrl_c() => break Err(anyhow::anyhow!("stopped")),
        }
    };
    spin.stop();
    if streamed {
        // Clear the raw streamed preview line break before rendering the formatted bubble.
        eprintln!();
    }
    let (text, usage) = res??;
    let report = format!("### Question\n{}\n\n### Answer\n{text}", command.trim());
    print!("\n{}", pal.bubble(&report, "xsh"));
    if let Some(u) = &usage {
        eprint!("{}", pal.usage_line(u));
    }
    // A question is not a command: only warn about text that parses.
    let verdict = check_command_with_aliases(command, &aliases);
    if !verdict.is_allowed() && verdict.rule() != Some("unparseable") {
        print!("\n{}", pal.warning_banner(&verdict.to_string()));
    }
    let model = rt.cfg.model(&rt.cfg.default.provider);
    app.save_transcript_full(
        "explain",
        rt.provider.name(),
        Some(model),
        usage,
        vec![
            ChatMessage::user(command),
            ChatMessage::assistant(text, Vec::new()),
        ],
    );
    Ok(0)
}

#[expect(clippy::too_many_lines, reason = "interactive multi-turn chat loop")]
async fn ai_chat(app: &mut App, initial: Vec<String>) -> Result<i32> {
    let rt = app.ai()?;
    let aliases = app.shell.state().aliases().clone();
    let assistant = make_assistant(&rt, &aliases);
    let pal = Pal::for_app(app);
    let model = rt.cfg.model(&rt.cfg.default.provider);
    let stream_tty = std::io::stdout().is_terminal();
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut total_usage = TokenUsage::default();
    let mut pending = (!initial.is_empty()).then(|| initial.join(" "));

    eprintln!(
        "{}",
        pal.dim(&format!(
            "xsh ai chat ({}/{model}) · type /clear to reset, /exit or Ctrl-D to quit",
            rt.provider.name()
        ))
    );

    loop {
        let user_msg = if let Some(first) = pending.take() {
            first
        } else {
            eprint!("\n{} ", pal.cyber_bold("you ❯"));
            let _ = std::io::stderr().flush();
            let line = tokio::task::spawn_blocking(|| {
                let mut s = String::new();
                match std::io::stdin().read_line(&mut s) {
                    Ok(0) | Err(_) => None,
                    Ok(_) => Some(s),
                }
            })
            .await
            .unwrap_or(None);
            let Some(raw) = line else {
                eprintln!();
                break;
            };
            raw.trim().to_owned()
        };
        if user_msg.is_empty() {
            continue;
        }
        if matches!(user_msg.as_str(), "/exit" | "/quit" | "exit" | "quit") {
            break;
        }
        if user_msg == "/clear" {
            history.clear();
            look::print_ok(&app.theme, app.cfg.ui.screen_reader, "conversation cleared");
            continue;
        }

        let ctx = app.ai_context(&rt.cfg).await;
        let mut spin = Spinner::start(&pal, "Thinking…");
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let mut streamed = false;
        let res = {
            let fut = assistant.chat_stream(&ctx, &history, &user_msg, stream_tty.then_some(tx));
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    r = &mut fut => break Ok(r),
                    Some(delta) = rx.recv(), if stream_tty => {
                        if !streamed {
                            spin.stop();
                            println!();
                            streamed = true;
                        }
                        print!("{}", sanitize_stream_chunk(&delta));
                        let _ = std::io::stdout().flush();
                    }
                    Ok(()) = tokio::signal::ctrl_c() => break Err(anyhow::anyhow!("stopped")),
                }
            }
        };
        spin.stop();
        match res {
            Ok(Ok((reply, usage))) => {
                if streamed {
                    while let Ok(delta) = rx.try_recv() {
                        print!("{}", sanitize_stream_chunk(&delta));
                    }
                    println!();
                } else {
                    print!("\n{}", pal.bubble(&reply, "xsh"));
                }
                if let Some(u) = usage {
                    eprint!("{}", pal.usage_line(&u));
                    total_usage += u;
                }
                history.push(ChatMessage::user(rushy_ai::redact_secrets(&user_msg)));
                history.push(ChatMessage::assistant(
                    rushy_ai::redact_secrets(&reply),
                    Vec::new(),
                ));
            }
            Ok(Err(e)) => {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
            }
            Err(_) => {
                eprintln!();
                look::print_warn(&app.theme, app.cfg.ui.screen_reader, "stopped");
            }
        }
    }

    if !history.is_empty() {
        app.save_transcript_full(
            "chat",
            rt.provider.name(),
            Some(model),
            (!total_usage.is_empty()).then_some(total_usage),
            history,
        );
    }
    Ok(0)
}

/// `ai ...`. `model` is `ai --model`; the other modes read it through
/// [`App::ai`], and `ai claude` passes it to Claude Code.
pub async fn ai(app: &mut App, cmd: AiCmd, model: Option<String>) -> Result<i32> {
    match cmd {
        AiCmd::Claude {
            auto,
            continue_session,
            resume,
            goal,
        } => {
            crate::claude::run_with_options(
                app,
                &goal.join(" "),
                auto,
                model.as_deref(),
                continue_session,
                resume.as_deref(),
            )
            .await
        }
        AiCmd::Chat { prompt } => ai_chat(app, prompt).await,
        AiCmd::Status => ai_status(app),
        // `ai <prompt>`: ask whether to run Ask agent or Agent auto, then run it.
        AiCmd::Ask(prompt) => {
            let goal = prompt.join(" ");
            let pal = Pal::for_app(app);
            match hud::pick_agent_mode(&pal, &goal).await {
                AgentChoice::Ask => agent_goal_mode(app, &goal, AgentMode::Ask).await,
                AgentChoice::Auto => agent_goal_mode(app, &goal, AgentMode::Auto).await,
                AgentChoice::Cancel => Ok(0),
                AgentChoice::Interrupted => Ok(130),
            }
        }
        AiCmd::Explain { command } => ai_explain(app, &command.join(" ")).await,
        AiCmd::Fix => {
            if app.shell.last_failure().is_none() {
                look::print_error(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    "no failed command in this session; run `ai fix` at the xsh prompt after a command fails",
                );
                return Ok(1);
            }
            let choice = fix(app, false).await?;
            run_choice(app, choice).await
        }
        AiCmd::Suggest { description } => {
            let choice = suggest(app, &description.join(" "), false).await?;
            run_choice(app, choice).await
        }
        AiCmd::Agent { auto, goal } => agent_goal(app, &goal.join(" "), auto).await,
    }
}

async fn run_choice(app: &mut App, choice: Choice) -> Result<i32> {
    match choice {
        Choice::Run(cmd) | Choice::Insert(cmd) => {
            match Box::pin(crate::exec::execute(app, &cmd)).await {
                Ok(rushy_core::Flow::Exit(code)) => Ok(code),
                Ok(rushy_core::Flow::Continue) => Ok(app.shell.last_status()),
                Err(e) => bail!("{e}"),
            }
        }
        Choice::Cancel => Ok(0),
    }
}

/// Runs agent mode for `goal`. With `auto`, or the `autopilot` setting, no step
/// asks a question. The safety checks still apply to each command.
pub async fn agent_goal(app: &mut App, goal: &str, auto: bool) -> Result<i32> {
    let mode = if auto {
        AgentMode::Auto
    } else {
        AgentMode::ConfigDefault
    };
    agent_goal_mode(app, goal, mode).await
}

/// Runs agent mode for `goal` with an explicit approval mode, entirely inside
/// the current terminal.
#[expect(
    clippy::too_many_lines,
    reason = "coordinates agent run, Ctrl-C, and report"
)]
pub async fn agent_goal_mode(app: &mut App, goal: &str, mode: AgentMode) -> Result<i32> {
    let started = Instant::now();
    let rt = app.ai()?;
    let ctx = app.ai_context(&rt.cfg).await;
    let aliases = app.shell.state().aliases().clone();
    let assistant = make_assistant(&rt, &aliases);
    let (auto, ask_each) = match mode {
        AgentMode::Ask => (false, true),
        AgentMode::Auto => (true, false),
        AgentMode::ConfigDefault => {
            let a = rt.cfg.default.autopilot;
            (a, !a && rt.cfg.default.approve_each_step)
        }
    };
    let limit = if auto {
        agent::AUTOPILOT_MAX_STEPS
    } else {
        agent::MAX_STEPS
    };
    let tty = std::io::stdin().is_terminal();
    let pal = Pal::for_app(app);
    let cwd = display_path(app.shell.state().cwd(), app.shell.state().home().as_deref());
    let provider = rt.provider.name();
    let model = rt.cfg.model(&rt.cfg.default.provider);
    let guard = if rt.cfg.default.safety_review {
        "rules + AI"
    } else {
        "rules"
    };
    let term_int = app.cfg.shell.terminal_integration;
    let env_line = format!("{cwd} · {provider}/{model} · guard: {guard}");
    eprint!("{}", pal.agent_banner(goal, auto, limit, &env_line));
    term::progress_indeterminate(term_int);
    if !tty && ask_each {
        eprintln!(
            "{}  {}",
            pal.rail(),
            pal.dim("agent steps need approval; every step without a reply is skipped")
        );
    }
    let fg = app.shell.state().foreground();
    let busy = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::new(AtomicBool::new(false));
    let mut host = CliHost {
        shell: &mut app.shell,
        ask_each,
        limit: Some(limit),
        busy: Arc::clone(&busy),
        interrupted: Arc::clone(&interrupted),
        pal: pal.clone(),
        spinner: None,
        last_elapsed: Duration::ZERO,
        last_ran_live: false,
        streamed_text: false,
        term_int,
        steps: Vec::new(),
    };
    let finished = {
        let work = agent::run_limited_with_partial(&assistant, goal, &ctx, &mut host, limit);
        tokio::pin!(work);
        loop {
            tokio::select! {
                res = &mut work => break Some(res),
                Ok(()) = tokio::signal::ctrl_c() => {
                    // A command in this terminal must end first: the shell still
                    // waits for it. The agent then stops before the next step.
                    if !busy.load(Ordering::SeqCst) {
                        break None;
                    }
                    interrupted.store(true, Ordering::SeqCst);
                    if !tty {
                        let _ = fg.signal("INT");
                    }
                }
            }
        }
    };
    host.clear_thinking();
    if host.streamed_text {
        eprintln!();
    }
    term::progress_clear(term_int);
    let steps = std::mem::take(&mut host.steps);
    drop(host);
    let elapsed = started.elapsed();
    let Some(out) = finished else {
        let answer = format!("*Stopped with Ctrl-C after {} step(s).*", steps.len());
        print!(
            "\n{}",
            pal.agent_report(goal, &answer, &steps, Some(elapsed), false)
        );
        return Ok(130);
    };
    let out = match out {
        Ok(o) => o,
        Err(err) => {
            if !err.messages.is_empty() {
                app.save_transcript_full(
                    "agent",
                    rt.provider.name(),
                    Some(model.clone()),
                    (!err.usage.is_empty()).then_some(err.usage),
                    err.messages,
                );
            }
            if !steps.is_empty() {
                let answer = format!(
                    "*Stopped on error after {} step(s): {}*",
                    err.steps, err.source
                );
                print!(
                    "\n{}",
                    pal.agent_report_with_usage(
                        goal,
                        &answer,
                        &steps,
                        Some(elapsed),
                        false,
                        (!err.usage.is_empty()).then_some(&err.usage),
                    )
                );
            }
            return Err(err.source.into());
        }
    };
    app.save_transcript_full(
        "agent",
        rt.provider.name(),
        Some(model),
        (!out.usage.is_empty()).then_some(out.usage),
        out.messages.clone(),
    );
    let completed = out.stop == Stop::Done;
    let answer = match out.stop {
        Stop::Done if out.summary.trim().is_empty() => "*The agent gave no summary.*".to_owned(),
        Stop::Done => out.summary,
        Stop::StepLimit => format!("*Stopped after {limit} steps (the limit).*"),
        Stop::Aborted => format!("*Stopped by you after {} step(s).*", out.steps),
    };
    print!(
        "\n{}",
        pal.agent_report_with_usage(
            goal,
            &answer,
            &steps,
            Some(elapsed),
            completed,
            (!out.usage.is_empty()).then_some(&out.usage),
        )
    );
    Ok(0)
}
