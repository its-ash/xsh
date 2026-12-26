//! The `xsh` binary entry point.
#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

#[cfg(not(target_os = "macos"))]
compile_error!("xsh supports macOS only");

mod adb;
mod agent_pane;
mod app;
mod bridge;
mod claude;
mod cli;
mod client;
mod cmds;
mod exec;
mod highlight;
mod hist;
mod hud;
mod keys;
mod look;
mod man;
mod mcp;
mod pretty;
mod rcimport;
mod repl;
mod ssh;
mod subcmds;
mod term;
mod update;

use std::io::IsTerminal as _;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser as _;
use rushy_config::Overrides;
use rushy_core::{Error, Flow};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::app::App;
use crate::cli::{AppCmd, Cli, Sub};

const DEFAULT_SESSION: &str = "main";

/// Runs one subcommand; shared by the process arguments and the prompt.
pub(crate) async fn dispatch(app: &mut App, sub: Sub) -> Result<i32> {
    match sub {
        Sub::Bundle(c) => cmds::bundle(app, c).await,
        Sub::Ai(a) => {
            let saved = app.set_model_override(a.model.clone());
            let res = cmds::ai(app, a.cmd, a.model).await;
            app.set_model_override(saved);
            res
        }
        Sub::History(a) => cmds::history(app, a),
        Sub::Theme { name } => cmds::theme(app, name),
        Sub::Config(c) => cmds::config(app, c),
        Sub::Attach { session } => {
            let name = session.unwrap_or_else(|| DEFAULT_SESSION.to_owned());
            client::attach(app, &name, false).await
        }
        Sub::New { name } => {
            let name = name.unwrap_or_else(|| DEFAULT_SESSION.to_owned());
            client::attach(app, &name, true).await
        }
        Sub::AdbFind => adb::find_in(app).await,
        Sub::AdbConnect { args } => adb::connect_in(app, &args).await,
        Sub::Z { query } => cmds::jump(app, &query).await,
        Sub::Ls => client::list(app).await,
        Sub::KillSession { name } => client::kill(app, &name).await,
        Sub::Server => client::serve(app).await,
        Sub::App(c) => bridge::run(app, c).await,
        Sub::Mcp { socket } => mcp::serve(&socket).await,
    }
}

async fn run_once(app: &mut App, line: &str) -> i32 {
    match exec::execute(app, line).await {
        Ok(Flow::Exit(code)) => code,
        Ok(Flow::Continue) => app.shell.last_status(),
        Err(e) => {
            if e.is_parse() {
                look::print_syntax_error(&app.theme, app.cfg.ui.screen_reader, &e, line, None);
            } else {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
            }
            2
        }
    }
}

/// Runs the lines of `text` as a script; a construct that spans lines
/// (`if` … `fi`, a quote) runs once it is complete.
async fn run_block(app: &mut App, text: &str, name: &str) -> i32 {
    // Fast O(N) streaming path through `rushy-core` when the script does not
    // invoke binary-only commands (`bundle`, `ai`, `theme`, `config`, `z`, etc.).
    let uses_own = text.lines().any(|line| {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return false;
        }
        let first = trimmed.split_whitespace().next().unwrap_or_default();
        matches!(
            first,
            "bundle"
                | "ai"
                | "theme"
                | "config"
                | "history"
                | "help"
                | "adb-find"
                | "adb-connect"
                | "z"
        )
    });
    if !uses_own && app.shell.state().aliases().is_empty() {
        return match app.shell.run_script(text).await {
            Ok(Flow::Exit(code)) => code,
            Ok(Flow::Continue) => app.shell.last_status(),
            Err(e) => {
                if e.is_parse() {
                    look::print_syntax_error(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &e,
                        text,
                        Some(name),
                    );
                } else {
                    look::print_error(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &format!("{name}: {e}"),
                    );
                }
                2
            }
        };
    }
    let mut buf = String::new();
    let mut start_line = 1usize;
    for (i, line) in text.lines().enumerate() {
        if i == 0 && line.starts_with("#!") {
            continue;
        }
        if buf.is_empty() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            start_line = i + 1;
        } else {
            buf.push('\n');
        }
        buf.push_str(line);
        match exec::execute(app, &buf).await {
            Ok(Flow::Exit(code)) => return code,
            Ok(Flow::Continue) => buf.clear(),
            Err(Error::Incomplete) => {}
            Err(e) => {
                let loc = format!("{name}:{start_line}");
                if e.is_parse() {
                    look::print_syntax_error(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &e,
                        &buf,
                        Some(&loc),
                    );
                } else {
                    look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{loc}: {e}"));
                }
                return 2;
            }
        }
    }
    if buf.is_empty() {
        app.shell.last_status()
    } else {
        let loc = format!("{name}:{start_line}");
        look::print_syntax_error(
            &app.theme,
            app.cfg.ui.screen_reader,
            &Error::Incomplete,
            &buf,
            Some(&loc),
        );
        2
    }
}

/// Runs the start-up file, if there is one.
async fn run_rc(app: &mut App) {
    rcimport::import(app).await;
    let path = app.rc_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            // Start-up lines are not history.
            let record = std::mem::replace(&mut app.cfg.history.enabled, false);
            let status = app.shell.last_status();
            run_block(app, &text, &path.display().to_string()).await;
            app.shell.state_mut().set_last_status(status);
            app.cfg.history.enabled = record;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => look::print_error(
            &app.theme,
            app.cfg.ui.screen_reader,
            &format!("{}: {e}", path.display()),
        ),
    }
}

/// Reads commands from a pipe or file on standard input.
async fn script(app: &mut App) -> Result<i32> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut buf = String::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if input.read_until(b'\n', &mut raw).await? == 0 {
            break;
        }
        // Bytes that are not UTF-8 (a Latin-1 comment) must not end the script.
        let text = String::from_utf8_lossy(&raw);
        let line = text.strip_suffix('\n').unwrap_or(&text);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
        match exec::execute(app, &buf).await {
            Ok(Flow::Exit(code)) => return Ok(code),
            Ok(Flow::Continue) => buf.clear(),
            Err(Error::Incomplete) => {}
            Err(e) => {
                if e.is_parse() {
                    look::print_syntax_error(&app.theme, app.cfg.ui.screen_reader, &e, &buf, None);
                } else {
                    look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
                }
                return Ok(2);
            }
        }
    }
    if buf.is_empty() {
        Ok(app.shell.last_status())
    } else {
        look::print_syntax_error(
            &app.theme,
            app.cfg.ui.screen_reader,
            &Error::Incomplete,
            &buf,
            None,
        );
        Ok(2)
    }
}

/// Stack size for the thread that runs the shell. Nested functions, command
/// substitutions, and `source` poll nested futures on the stack; the
/// default 8 MiB overflows (and aborts the whole shell) long before the
/// core's nesting limit. Pages are only committed when touched.
const SHELL_STACK: usize = 512 * 1024 * 1024;
/// Stack size for runtime worker threads (background jobs run there).
const WORKER_STACK: usize = 64 * 1024 * 1024;

/// Known subcommands that must fall through to `clap`.
const KNOWN_SUBS: &[&str] = &[
    "bundle",
    "ai",
    "history",
    "theme",
    "attach",
    "new",
    "adb-find",
    "adb-connect",
    "z",
    "ls",
    "kill-session",
    "config",
    "server",
    "app",
    "mcp",
    "help",
];

/// Fast path for `-c` and script-file shell invocations that skips building
/// `clap`'s full subcommand tree; any other flag or subcommand falls back to
/// `Cli::parse()`.
fn try_parse_fast() -> Option<Cli> {
    let mut it = std::env::args_os();
    let _prog = it.next()?;
    let (mut norc, mut xtrace, mut errexit, mut noexec, mut login, mut interactive) =
        (false, false, false, false, false, false);
    while let Some(arg) = it.next() {
        match arg.to_str()? {
            "--norc" => norc = true,
            "--login" => login = true,
            "--interactive" => interactive = true,
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 1 => {
                let mut take_cmd = false;
                for ch in s[1..].chars() {
                    if take_cmd {
                        return None;
                    }
                    match ch {
                        'x' => xtrace = true,
                        'e' => errexit = true,
                        'n' => noexec = true,
                        'l' => login = true,
                        'i' => interactive = true,
                        'c' => take_cmd = true,
                        _ => return None,
                    }
                }
                if take_cmd {
                    let command = Some(it.next()?.into_string().ok()?);
                    let script = it.next().map(std::path::PathBuf::from);
                    let mut args = Vec::new();
                    if script.is_some() {
                        for rest in it {
                            args.push(rest.into_string().ok()?);
                        }
                    }
                    return Some(Cli {
                        command,
                        login,
                        interactive,
                        xtrace,
                        errexit,
                        noexec,
                        norc,
                        script,
                        args,
                        theme: None,
                        screen_reader: false,
                        no_color: false,
                        sub: None,
                    });
                }
            }
            s if s.starts_with('-') || KNOWN_SUBS.contains(&s) => return None,
            script_str => {
                let script = Some(std::path::PathBuf::from(script_str));
                let mut args = Vec::new();
                for rest in it {
                    args.push(rest.into_string().ok()?);
                }
                return Some(Cli {
                    command: None,
                    login,
                    interactive,
                    xtrace,
                    errexit,
                    noexec,
                    norc,
                    script,
                    args,
                    theme: None,
                    screen_reader: false,
                    no_color: false,
                    sub: None,
                });
            }
        }
    }
    None
}

/// Whether `cli` is a fast utility/bridge subcommand that needs neither the
/// 512 MiB shell recursion stack nor a multi-threaded Tokio worker pool.
fn is_lightweight(cli: &Cli) -> bool {
    matches!(
        cli.sub,
        Some(
            Sub::App(
                AppCmd::State
                    | AppCmd::Registry
                    | AppCmd::SetProfiles
                    | AppCmd::AiSet { .. }
                    | AppCmd::AiUnset { .. }
                    | AppCmd::AiKey { .. }
                    | AppCmd::AiModels { .. }
                    | AppCmd::UpdateCheck
            ) | Sub::Config(_)
                | Sub::Theme { .. }
                | Sub::History(_)
                | Sub::Ls
                | Sub::KillSession { .. }
                | Sub::Mcp { .. }
        )
    )
}

fn main() -> Result<ExitCode> {
    let cli = try_parse_fast().unwrap_or_else(Cli::parse);
    if is_lightweight(&cli) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return rt.block_on(run(cli));
    }
    let single_shot = cli.sub.is_none()
        && (cli.command.is_some() || cli.script.is_some() || !std::io::stdin().is_terminal());
    let rt = if single_shot {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(WORKER_STACK)
            .build()?
    };
    std::thread::Builder::new()
        .name("xsh".into())
        .stack_size(SHELL_STACK)
        .spawn(move || rt.block_on(run(cli)))?
        .join()
        .map_err(|_| anyhow::anyhow!("the shell thread panicked"))?
}

#[expect(clippy::too_many_lines, reason = "top-level CLI mode dispatch")]
async fn run(cli: Cli) -> Result<ExitCode> {
    // The MCP server speaks JSON on standard output: no config, no shell.
    if let Some(Sub::Mcp { socket }) = &cli.sub {
        let code = match mcp::serve(socket).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("xsh mcp: {e:#}");
                1
            }
        };
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }
    let overrides = Overrides {
        theme: cli.theme.clone(),
        screen_reader: cli.screen_reader.then_some(true),
        no_color: cli.no_color.then_some(true),
    };
    // The agent pane runs commands as an interactive shell would (job control).
    let shell_sub = matches!(cli.sub, None | Some(Sub::App(AppCmd::AgentRunner { .. })));
    let login = cli.login
        || std::env::args_os()
            .next()
            .and_then(|a| a.to_str().map(|s| s.starts_with('-')))
            .unwrap_or(false);
    let interactive = cli.interactive
        || (cli.command.is_none()
            && shell_sub
            && cli.script.is_none()
            && std::io::stdin().is_terminal());
    let need_theme = interactive
        || matches!(
            cli.sub,
            Some(
                Sub::Theme { .. }
                    | Sub::Ai(_)
                    | Sub::Attach { .. }
                    | Sub::New { .. }
                    | Sub::Config(_)
                    | Sub::Bundle(_)
                    | Sub::History(_)
                    | Sub::App(AppCmd::State | AppCmd::AgentRunner { .. })
            )
        );
    let load_bundles = match &cli.sub {
        None => !cli.norc,
        Some(
            Sub::Bundle(_)
            | Sub::Ai(_)
            | Sub::App(AppCmd::State | AppCmd::AgentRunner { .. })
            | Sub::Attach { .. }
            | Sub::New { .. },
        ) => true,
        Some(_) => false,
    };
    let mut app = App::load(overrides, interactive, need_theme, load_bundles)?;
    app.shell.state_mut().set_interactive(interactive);
    if interactive && app.shell.state().var("COLORTERM").is_none() {
        let state = app.shell.state_mut();
        state.set_var("COLORTERM", "truecolor");
        state.set_exported("COLORTERM", true);
    }
    for (on, name) in [
        (cli.xtrace, "xtrace"),
        (cli.errexit, "errexit"),
        (cli.noexec, "noexec"),
    ] {
        if on && !app.shell.state_mut().set_option(name, true) {
            look::print_warn(
                &app.theme,
                app.cfg.ui.screen_reader,
                &format!("option `{name}` is not supported"),
            );
        }
    }
    if (interactive || login) && !cli.norc {
        run_rc(&mut app).await;
        if interactive {
            let startup_hooks = app.refresh_effects();
            app.run_hooks(startup_hooks).await;
        }
    }
    let status = if let Some(line) = cli.command {
        if !cli.norc {
            let _ = app.refresh_effects();
        }
        // `xsh -c CMD NAME ARGS...` sets `$0` and `$1`…, as `sh -c` does.
        if let Some(name) = &cli.script {
            app.shell
                .state_mut()
                .set_positional(name.display().to_string(), cli.args);
        }
        run_once(&mut app, &line).await
    } else if let Some(path) = cli.script {
        if !cli.norc {
            let _ = app.refresh_effects();
        }
        let name = path.display().to_string();
        match std::fs::read(&path) {
            Ok(bytes) => {
                app.shell.state_mut().set_positional(name.clone(), cli.args);
                run_block(&mut app, &String::from_utf8_lossy(&bytes), &name).await
            }
            Err(e) => {
                look::print_error(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("{name}: {e}"),
                );
                127
            }
        }
    } else if let Some(sub) = cli.sub {
        match dispatch(&mut app, sub).await {
            Ok(code) => code,
            Err(e) => {
                look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
                1
            }
        }
    } else if interactive {
        repl::run(&mut app).await?
    } else {
        if !cli.norc {
            let _ = app.refresh_effects();
        }
        script(&mut app).await?
    };
    if interactive {
        app.shell.hangup_jobs();
    }
    // `exit` already ran (and cleared) the EXIT trap; this covers the end of
    // `-c`, a script, standard input, and Ctrl-D at the prompt.
    if shell_sub {
        app.shell.state_mut().set_last_status(status);
        if let Err(e) = app.shell.run_exit_trap().await {
            look::print_error(&app.theme, app.cfg.ui.screen_reader, &e.to_string());
        }
    }
    Ok(ExitCode::from(
        u8::try_from(status.rem_euclid(256)).unwrap_or(u8::MAX),
    ))
}
