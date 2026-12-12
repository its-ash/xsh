//! `ai claude <goal>`: Claude Code as the agent, with xsh in charge of every
//! action.
//!
//! Claude Code starts with all of its built-in tools turned off (`--tools ""`,
//! `--restricted`), no MCP servers but ours (`--strict-mcp-config`), and the
//! `dontAsk` permission mode, which refuses any tool that is not allowed in
//! advance. The only allowed tools are those of `xsh mcp` (see [`crate::mcp`]).
//! That server passes each call over a private socket back to this session,
//! where it runs here: commands pass the rule-based safety guard (with shell
//! alias expansion), then the same approval prompt as `ai agent`, then run in
//! the user's shell. Files can only be read or changed inside the working
//! directory, and each change shows a diff preview and requires approval.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use rand::RngCore as _;
use rushy_ai::agent::{AgentHost as _, Approval, CommandOutput, StepEvent};
use rushy_ai::{AiConfig, ChatMessage, TokenUsage, Transcript, TranscriptStore, Verdict};
use rushy_history::crypto::KeySource;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};

use crate::app::{App, display_path};
use crate::cmds::CliHost;
use crate::hud::{self, StepAction};
use crate::mcp;
use crate::pretty::{Pal, StepLog};

/// Built-in Claude Code tools, refused by name as well, in case a version
/// does not know `--tools ""`.
const BUILTIN_TOOLS: &str = "Bash,BashOutput,KillShell,Read,Write,Edit,MultiEdit,NotebookEdit,\
Glob,Grep,LS,WebFetch,WebSearch,Task,Agent,TodoWrite,SlashCommand,Skill";

/// Added to Claude Code's system prompt.
const PROMPT: &str = "You run inside xsh, the user's shell. Your built-in tools are \
turned off; the tools of the `xsh` MCP server are the only way to act. run_command runs a \
command in the user's shell after the xsh safety guard and the user approve it. Keep \
commands short and non-interactive. If a step is declined or refused, do not retry it in \
another form: explain what you needed and stop, or choose a different safe approach. \
End with a short summary of what you did and what is left.";

/// Bytes of command output sent back to Claude Code.
const OUTPUT_LIMIT: usize = 30_000;
/// Maximum tool actions allowed in `--auto` / autopilot mode.
const AUTOPILOT_MAX_STEPS: usize = 50;
/// Timeout for the initial bearer-token handshake on the MCP socket.
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum length of the auth handshake line.
const AUTH_LINE_LIMIT: usize = 4096;
/// Maximum bytes of Claude Code stderr retained in memory.
const STDERR_CAP: usize = 32 * 1024;

type Call = (Value, oneshot::Sender<Value>);

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Deletes the private socket directory at the end.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_dir() -> Result<TempDir> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("xsh-claude-{}-{stamp}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(TempDir(dir))
}

/// The `claude` program: `$XSH_CLAUDE`, then `PATH`, then the places the
/// installers use.
fn find_claude(app: &App) -> Result<PathBuf> {
    let state = app.shell.state();
    if let Some(p) = state.var("XSH_CLAUDE").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let path = state.var("PATH").unwrap_or_default();
    let home = state.home().unwrap_or_default();
    std::env::split_paths(path)
        .map(|d| d.join("claude"))
        .chain(
            [".local/bin/claude", ".claude/local/claude"]
                .iter()
                .map(|p| Path::new(&home).join(p)),
        )
        .chain(["/opt/homebrew/bin/claude", "/usr/local/bin/claude"].map(PathBuf::from))
        .find(|p| p.is_file())
        .context(
            "Claude Code is not installed: get it from https://claude.com/claude-code, \
             or set XSH_CLAUDE to the `claude` program",
        )
}

/// The `--mcp-config` value: one stdio server, this binary in `mcp` mode.
fn mcp_config(exe: &Path, socket: &Path) -> Value {
    json!({
        "mcpServers": {
            mcp::SERVER: {
                "type": "stdio",
                "command": exe,
                "args": ["mcp", "--socket", socket],
            }
        }
    })
}

/// Arguments for `claude`. The goal goes on standard input: the list flags
/// take several values and would swallow a goal after them.
fn claude_args(
    config: &Value,
    model: Option<&str>,
    continue_session: bool,
    resume: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--print",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--restricted",
        "--tools",
        "",
        "--disallowedTools",
        BUILTIN_TOOLS,
        "--strict-mcp-config",
        "--mcp-config",
        &config.to_string(),
        "--allowedTools",
        &format!("mcp__{}", mcp::SERVER),
        "--permission-mode",
        "dontAsk",
        "--disable-slash-commands",
        "--append-system-prompt",
        PROMPT,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        args.extend(["--model".to_owned(), m.to_owned()]);
    }
    if let Some(id) = resume.filter(|s| !s.is_empty()) {
        args.extend(["--resume".to_owned(), id.to_owned()]);
    } else if continue_session {
        args.push("--continue".to_owned());
    }
    args
}

/// Accepts a single authenticated connection from `xsh mcp` and passes its
/// calls to `tx`.
async fn accept(listener: UnixListener, tx: mpsc::Sender<Call>, token: String) {
    let (mut reader, mut write) = loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (read, write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let Ok(Ok(Some(auth_line))) = tokio::time::timeout(
            AUTH_TIMEOUT,
            mcp::read_line_capped(&mut reader, AUTH_LINE_LIMIT),
        )
        .await
        else {
            continue;
        };
        let ok = serde_json::from_str::<Value>(&auth_line)
            .ok()
            .and_then(|v| v["auth"].as_str().map(str::to_owned))
            .is_some_and(|got| mcp::constant_time_eq(&got, &token));
        if ok {
            break (reader, write);
        }
    };
    // Cap to 1 authenticated connection: stop accepting any further peers.
    drop(listener);
    while let Ok(Some(line)) = mcp::read_line_capped(&mut reader, mcp::MAX_LINE_BYTES).await {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            break;
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx.send((req, reply_tx)).await.is_err() {
            break;
        }
        let Ok(reply) = reply_rx.await else {
            break;
        };
        if write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .is_err()
        {
            break;
        }
    }
}

fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn render(out: &CommandOutput) -> String {
    let stdout = rushy_ai::redact_secrets(&out.stdout);
    let stderr = rushy_ai::redact_secrets(&out.stderr);
    format!(
        "exit status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        tail(&stdout, OUTPUT_LIMIT),
        tail(&stderr, OUTPUT_LIMIT / 3)
    )
}

async fn blocking_mcp<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .context("file tool task failed")?
}

/// Strips ANSI escapes and non-printable control characters from untrusted
/// text before rendering inside terminal HUD cards.
fn sanitize_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn sanitize_stream_chunk(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    for c in chunk.chars() {
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Live streaming and usage/cost state accumulated from Claude Code's
/// `stream-json` events.
#[derive(Default)]
struct StreamState {
    answer: String,
    streaming: bool,
    streamed_turn: bool,
    turn_buf: String,
    last_char: Option<char>,
    model: Option<String>,
    session_id: Option<String>,
    usage: TokenUsage,
    total_cost_usd: Option<f64>,
    has_result_usage: bool,
}

impl StreamState {
    fn finish_stream(&mut self) {
        if self.streaming {
            if self.last_char != Some('\n') {
                eprintln!();
            }
            let _ = std::io::stderr().flush();
            self.streaming = false;
        }
    }

    fn write_delta(&mut self, pal: &Pal, chunk: &str) {
        let clean = sanitize_stream_chunk(chunk);
        if clean.is_empty() {
            return;
        }
        let rail = pal.rail();
        let mut err = std::io::stderr();
        if !self.streaming {
            let icon = if pal.is_ascii() { "*" } else { "◈" };
            let _ = write!(err, "\n{rail}  {} ", pal.accent_bold(icon));
            self.streaming = true;
            self.streamed_turn = true;
            self.turn_buf.clear();
        }
        let aligned = clean.replace('\n', &format!("\n{rail}    "));
        let _ = err.write_all(aligned.as_bytes());
        let _ = err.flush();
        self.turn_buf.push_str(chunk);
        self.last_char = clean.chars().last();
    }

    fn effective_usage(&self) -> Option<TokenUsage> {
        (!self.usage.is_empty()).then_some(self.usage)
    }
}

fn parse_claude_usage(u: &Value) -> Option<TokenUsage> {
    if !u.is_object() {
        return None;
    }
    let has_in = u.get("input_tokens").is_some()
        || u.get("cache_creation_input_tokens").is_some()
        || u.get("cache_read_input_tokens").is_some();
    let has_out = u.get("output_tokens").is_some();
    if !has_in && !has_out {
        return None;
    }
    let input = u
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_add(
            u.get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .saturating_add(
            u.get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
    let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    Some(TokenUsage {
        input_tokens: input,
        output_tokens: output,
    })
}

/// What `shell_info` reports besides the live shell state.
struct Session {
    history: Vec<String>,
    bundles: Vec<String>,
}

/// One `ai claude` run: the host that prints and runs, and the rules.
struct Run<'h> {
    host: CliHost<'h>,
    root: PathBuf,
    step: usize,
    max_steps: Option<usize>,
    session: Session,
    /// The user stopped the run at an approval.
    aborted: bool,
    /// Autopilot hit `max_steps`.
    limit_reached: bool,
}

impl Run<'_> {
    /// Shows Claude Code's events and answers its tool calls until it ends or
    /// the user stops it. Returns the accumulated stream state and whether the
    /// user stopped the run.
    async fn drive(
        &mut self,
        events: &mut mpsc::Receiver<String>,
        rx: &mut mpsc::Receiver<Call>,
        fg: &rushy_core::ForegroundHandle,
    ) -> (StreamState, bool) {
        let tty = std::io::stdin().is_terminal();
        let busy = Arc::clone(&self.host.busy);
        let interrupted = Arc::clone(&self.host.interrupted);
        let mut state = StreamState::default();
        self.host.event(StepEvent::Thinking);
        loop {
            tokio::select! {
                line = events.recv() => if let Some(l) = line {
                    if let Ok(ev) = serde_json::from_str::<Value>(&l) {
                        show_event(&mut self.host, &ev, &mut state);
                    }
                } else {
                    state.finish_stream();
                    if state.answer.is_empty() && !state.turn_buf.trim().is_empty() {
                        state.answer = std::mem::take(&mut state.turn_buf);
                    }
                    return (state, false);
                },
                Some((req, reply)) = rx.recv() => {
                    state.finish_stream();
                    let tool = req["tool"].as_str().unwrap_or_default().to_owned();
                    let res = {
                        let work = self.call(&tool, &req["args"]);
                        tokio::pin!(work);
                        loop {
                            tokio::select! {
                                res = &mut work => break res,
                                Ok(()) = tokio::signal::ctrl_c() => {
                                    // A command in this pane ends first; the run stops after it.
                                    if busy.load(Ordering::SeqCst) {
                                        interrupted.store(true, Ordering::SeqCst);
                                        if !tty {
                                            let _ = fg.signal("INT");
                                        }
                                    } else {
                                        let _ = reply.send(mcp::tool_text(
                                            "the user stopped the run",
                                            true,
                                        ));
                                        return (state, true);
                                    }
                                }
                            }
                        }
                    };
                    let _ = reply.send(res);
                    if self.aborted {
                        return (state, !self.limit_reached);
                    }
                    self.host.event(StepEvent::Thinking);
                }
                Ok(()) = tokio::signal::ctrl_c() => {
                    state.finish_stream();
                    return (state, true);
                }
            }
        }
    }

    fn verdict(&self, command: &str) -> Verdict {
        let aliases = self.host.shell.state().aliases();
        rushy_ai::check_command_with_aliases(command, aliases)
    }

    fn check_step_limit(&mut self) -> Option<String> {
        let max = self.max_steps?;
        if self.step >= max {
            self.limit_reached = true;
            self.aborted = true;
            return Some(format!("not run: autopilot step limit ({max}) reached"));
        }
        None
    }

    async fn approve_with_preview(
        &mut self,
        step: usize,
        what: &str,
        reason: &str,
        preview: Option<&str>,
    ) -> Approval {
        let Some(diff) = preview.filter(|d| !d.trim().is_empty()) else {
            return self.host.approve(step, what, reason).await;
        };
        self.host.clear_thinking();
        eprint!(
            "{}",
            self.host
                .pal
                .step_head(step, self.host.limit, what, reason, false)
        );
        let max_cols = self.host.pal.width.saturating_sub(4).max(20);
        let rail = self.host.pal.rail();
        for raw_line in diff.lines() {
            let line = truncate_chars(&sanitize_line(raw_line), max_cols);
            let styled = if line.starts_with("@@") {
                self.host.pal.cyber(&line)
            } else if line.starts_with('+') {
                self.host.pal.ok_bold(&line)
            } else if line.starts_with('-') {
                self.host.pal.err_bold(&line)
            } else {
                self.host.pal.dim(&line)
            };
            eprintln!("{rail}  {styled}");
        }
        if !self.host.ask_each {
            return Approval::Run;
        }
        eprint!("{}", self.host.pal.step_action_bar());
        match hud::ask_step_action(&self.host.pal).await {
            StepAction::Run => Approval::Run,
            StepAction::AutoRest => {
                self.host.ask_each = false;
                let icon = if self.host.pal.is_ascii() { "*" } else { "◈" };
                eprintln!(
                    "{}  {}",
                    self.host.pal.rail(),
                    self.host.pal.cyber_bold(&format!(
                        "{icon} Switched to Agent auto (safety guard & sudo prompts active)"
                    ))
                );
                Approval::Run
            }
            StepAction::Skip => {
                eprint!("{}", self.host.pal.step_note(false, "skipped"));
                self.host.steps.push(StepLog {
                    command: what.to_owned(),
                    result: "skipped".to_owned(),
                    output: String::new(),
                });
                Approval::Skip
            }
            StepAction::Abort => {
                eprint!("{}", self.host.pal.step_note(true, "aborted"));
                self.host.steps.push(StepLog {
                    command: what.to_owned(),
                    result: "stopped".to_owned(),
                    output: String::new(),
                });
                Approval::Abort
            }
        }
    }

    async fn secret_read(&mut self, tool: &str, path: &Path, args: &Value) -> Result<String> {
        let rel = path.strip_prefix(&self.root).unwrap_or(path).display();
        if !self.host.ask_each {
            bail!("refused: reading secret file `{rel}` requires interactive approval");
        }
        self.step += 1;
        let what = format!("{tool} {rel} (sensitive file)");
        match self
            .host
            .approve(self.step, &what, "accessing a sensitive file")
            .await
        {
            Approval::Run => {
                let root = self.root.clone();
                let args_owned = args.clone();
                let is_read = tool == "read_file";
                let res = blocking_mcp(move || {
                    if is_read {
                        mcp::read_file(&root, &args_owned)
                    } else {
                        mcp::search_text(&root, &args_owned)
                    }
                })
                .await;
                let (failed, note) = match &res {
                    Ok(_) => (false, "done".to_owned()),
                    Err(e) => (true, format!("failed: {e}")),
                };
                eprint!("{}", self.host.pal.step_note(failed, &note));
                res
            }
            Approval::Skip => {
                Ok("not read: the user declined reading this sensitive file".to_owned())
            }
            Approval::Abort => {
                self.aborted = true;
                Ok("not read: the user stopped the run".to_owned())
            }
        }
    }

    /// Runs one tool call. Returns the MCP result.
    async fn call(&mut self, tool: &str, args: &Value) -> Value {
        if self.aborted {
            return mcp::tool_text("the user stopped the run", true);
        }
        let short = tool.strip_prefix("mcp__xsh__").unwrap_or(tool);
        let res = match short {
            "run_command" => self.run_command(args).await,
            "write_file" | "edit_file" => self.change_file(short, args).await,
            "read_file" => self.call_read_file(args).await,
            "search_text" => self.call_search_text(args).await,
            "list_dir" | "find_files" => self.call_walk_tool(short, args).await,
            "shell_info" => Ok(self.shell_info()),
            "check_command" => {
                let command = args["command"].as_str().unwrap_or_default();
                Ok(match self.verdict(command) {
                    v if v.is_allowed() => "allowed by the rule guard".to_owned(),
                    v => format!("refused: {v}"),
                })
            }
            other => Err(anyhow::anyhow!("unknown tool `{other}`")),
        };
        match res {
            Ok(text) => mcp::tool_text(&text, false),
            Err(e) => mcp::tool_text(&format!("error: {e:#}"), true),
        }
    }

    async fn call_read_file(&mut self, args: &Value) -> Result<String> {
        let what = args["path"].as_str().unwrap_or(".").to_owned();
        let root = self.root.clone();
        let path_arg = what.clone();
        let resolved = blocking_mcp(move || {
            let full = mcp::resolve(&root, &path_arg)?;
            let secret = mcp::is_secret_path(&root, &full);
            Ok((full, secret))
        })
        .await;
        match resolved {
            Ok((full, true)) => self.secret_read("read_file", &full, args).await,
            Ok((_, false)) => {
                self.host.clear_thinking();
                eprintln!(
                    "{}  {}",
                    self.host.pal.rail(),
                    self.host.pal.dim(&format!("· read_file {what}"))
                );
                let root = self.root.clone();
                let args_owned = args.clone();
                blocking_mcp(move || mcp::read_file(&root, &args_owned)).await
            }
            Err(e) => Err(e),
        }
    }

    async fn call_search_text(&mut self, args: &Value) -> Result<String> {
        let path_arg = args["path"].as_str().unwrap_or(".").to_owned();
        let what = args["path"]
            .as_str()
            .or_else(|| args["query"].as_str())
            .unwrap_or(".")
            .to_owned();
        let root = self.root.clone();
        let resolved = blocking_mcp(move || {
            let full = mcp::resolve(&root, &path_arg)?;
            let secret_file = full.is_file() && mcp::is_secret_path(&root, &full);
            Ok((full, secret_file))
        })
        .await;
        match resolved {
            Ok((full, true)) => self.secret_read("search_text", &full, args).await,
            Ok((_, false)) => {
                self.host.clear_thinking();
                eprintln!(
                    "{}  {}",
                    self.host.pal.rail(),
                    self.host.pal.dim(&format!("· search_text {what}"))
                );
                let root = self.root.clone();
                let args_owned = args.clone();
                blocking_mcp(move || mcp::search_text(&root, &args_owned)).await
            }
            Err(e) => Err(e),
        }
    }

    async fn call_walk_tool(&mut self, short: &str, args: &Value) -> Result<String> {
        let what = args["path"]
            .as_str()
            .or_else(|| args["pattern"].as_str())
            .unwrap_or(".");
        self.host.clear_thinking();
        eprintln!(
            "{}  {}",
            self.host.pal.rail(),
            self.host.pal.dim(&format!("· {short} {what}"))
        );
        let root = self.root.clone();
        let args_owned = args.clone();
        let is_list = short == "list_dir";
        blocking_mcp(move || {
            if is_list {
                mcp::list_dir(&root, &args_owned)
            } else {
                mcp::find_files(&root, &args_owned)
            }
        })
        .await
    }

    async fn run_command(&mut self, args: &Value) -> Result<String> {
        let command = args["command"].as_str().unwrap_or_default().trim();
        let reason = args["reason"].as_str().unwrap_or_default();
        if command.is_empty() {
            bail!("`command` is empty");
        }
        if let Some(msg) = self.check_step_limit() {
            return Ok(msg);
        }
        self.step += 1;
        let step = self.step;
        let verdict = self.verdict(command);
        if !verdict.is_allowed() {
            let text = verdict.to_string();
            self.host.event(StepEvent::Blocked {
                step,
                command,
                reason: text.clone(),
            });
            return Ok(format!("not run: {text}"));
        }
        match self.host.approve(step, command, reason).await {
            Approval::Run => {
                let out = self.host.run(command).await;
                self.host.event(StepEvent::Ran {
                    step,
                    command,
                    output: &out,
                });
                if self.host.stopped() {
                    self.aborted = true;
                }
                Ok(render(&out))
            }
            Approval::Skip => Ok("not run: the user declined this command".to_owned()),
            Approval::Abort => {
                self.aborted = true;
                Ok("not run: the user stopped the run".to_owned())
            }
        }
    }

    async fn change_file(&mut self, tool: &str, args: &Value) -> Result<String> {
        if let Some(msg) = self.check_step_limit() {
            return Ok(msg);
        }
        let root = self.root.clone();
        let tool_owned = tool.to_owned();
        let args_owned = args.clone();
        let (full, mut what, sensitive, preview) = blocking_mcp(move || {
            let (full, what) = mcp::describe_write(&root, &tool_owned, &args_owned)?;
            let sensitive = mcp::is_secret_path(&root, &full);
            let preview = mcp::preview_write_diff(&root, &args_owned);
            Ok((full, what, sensitive, preview))
        })
        .await?;
        if sensitive && !self.host.ask_each {
            let rel = full.strip_prefix(&self.root).unwrap_or(&full).display();
            bail!("refused: modifying sensitive file `{rel}` requires interactive approval");
        }
        if sensitive {
            what.push_str(" (sensitive file)");
        }
        let reason = args["reason"].as_str().unwrap_or_default();
        self.step += 1;
        match self
            .approve_with_preview(self.step, &what, reason, preview.as_deref())
            .await
        {
            Approval::Run => {
                let root = self.root.clone();
                let target = full.clone();
                let args_owned = args.clone();
                let is_write = tool == "write_file";
                let res = blocking_mcp(move || {
                    if is_write {
                        mcp::write_file(&root, &target, &args_owned)
                    } else {
                        mcp::edit_file(&root, &target, &args_owned)
                    }
                })
                .await;
                let pal = &self.host.pal;
                let (status, result) = match &res {
                    Ok(_) => (0, "done".to_owned()),
                    Err(e) => (1, format!("failed: {e}")),
                };
                eprint!("{}", pal.step_note(status != 0, &result));
                self.host.steps.push(StepLog {
                    command: what,
                    result,
                    output: String::new(),
                });
                res
            }
            Approval::Skip => Ok("not changed: the user declined this change".to_owned()),
            Approval::Abort => {
                self.aborted = true;
                Ok("not changed: the user stopped the run".to_owned())
            }
        }
    }

    fn shell_info(&self) -> String {
        let shell = &*self.host.shell;
        let mut out = format!(
            "working directory: {}\nfile tools are limited to: {}\nlast exit status: {}\n",
            shell.state().cwd().display(),
            self.root.display(),
            shell.last_status()
        );
        if let Some(f) = shell.last_failure() {
            let cmd = rushy_ai::redact_secrets(&f.command);
            let stderr = rushy_ai::redact_secrets(&f.stderr);
            let _ = writeln!(
                out,
                "last failed command: {} (exit {}, in {})\nits error output:\n{}",
                cmd,
                f.exit_code,
                f.cwd.display(),
                tail(&stderr, 4_000)
            );
        }
        if !self.session.bundles.is_empty() {
            let _ = writeln!(out, "active bundles: {}", self.session.bundles.join(", "));
        }
        if !self.session.history.is_empty() {
            out.push_str("recent commands, oldest first:\n");
            for c in &self.session.history {
                let _ = writeln!(out, "  {}", rushy_ai::redact_secrets(c));
            }
        }
        out
    }
}

fn handle_stream_event(host: &mut CliHost<'_>, inner: &Value, state: &mut StreamState) {
    match inner["type"].as_str() {
        Some("message_start") => {
            if state.model.is_none()
                && let Some(m) = inner["message"]["model"].as_str().filter(|s| !s.is_empty())
            {
                state.model = Some(m.to_owned());
            }
        }
        Some("content_block_delta") => {
            if inner["delta"]["type"] == "text_delta"
                && let Some(text) = inner["delta"]["text"].as_str()
                && !text.is_empty()
            {
                if !state.streaming {
                    host.clear_thinking();
                }
                state.write_delta(&host.pal, text);
            }
        }
        Some("content_block_stop" | "message_stop") => {
            state.finish_stream();
        }
        _ => {}
    }
}

fn handle_assistant_event(host: &mut CliHost<'_>, ev: &Value, state: &mut StreamState) {
    state.finish_stream();
    if state.model.is_none()
        && let Some(m) = ev["message"]["model"].as_str().filter(|s| !s.is_empty())
    {
        state.model = Some(m.to_owned());
    }
    if !state.has_result_usage
        && let Some(u) = parse_claude_usage(&ev["message"]["usage"])
    {
        state.usage += u;
    }
    let blocks = ev["message"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let uses_tools = blocks.iter().any(|b| b["type"] == "tool_use");
    if state.streamed_turn {
        if !uses_tools {
            for b in &blocks {
                if let Some(text) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    text.clone_into(&mut state.answer);
                }
            }
            if state.answer.is_empty() && !state.turn_buf.trim().is_empty() {
                state.answer = std::mem::take(&mut state.turn_buf);
            }
        }
        state.streamed_turn = false;
        state.turn_buf.clear();
    } else {
        for b in &blocks {
            if let Some(text) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                if uses_tools {
                    host.event(StepEvent::Said { text });
                } else {
                    text.clone_into(&mut state.answer);
                }
            }
        }
    }
    if uses_tools {
        host.event(StepEvent::Thinking);
    }
}

fn handle_result_event(ev: &Value, state: &mut StreamState) {
    state.finish_stream();
    if let Some(sid) = ev["session_id"].as_str().filter(|s| !s.is_empty()) {
        state.session_id = Some(sid.to_owned());
    }
    if let Some(text) = ev["result"].as_str().filter(|t| !t.trim().is_empty()) {
        text.clone_into(&mut state.answer);
    } else if state.answer.is_empty() && !state.turn_buf.trim().is_empty() {
        state.answer = std::mem::take(&mut state.turn_buf);
    }
    if ev["is_error"].as_bool() == Some(true) && state.answer.is_empty() {
        state.answer = format!(
            "*Claude Code stopped: {}*",
            ev["subtype"].as_str().unwrap_or("error")
        );
    }
    if let Some(cost) = ev["total_cost_usd"].as_f64()
        && cost.is_finite()
        && cost >= 0.0
    {
        state.total_cost_usd = Some(cost);
    }
    if let Some(u) = parse_claude_usage(&ev["usage"]) {
        state.usage = u;
        state.has_result_usage = true;
    }
}

/// Prints Claude Code's streaming deltas and `assistant` / `result` events,
/// tracking the final answer, model, token usage, and USD cost.
fn show_event(host: &mut CliHost<'_>, ev: &Value, state: &mut StreamState) {
    match ev["type"].as_str() {
        Some("system") if ev["subtype"] == "init" => {
            if state.model.is_none()
                && let Some(m) = ev["model"].as_str().filter(|s| !s.is_empty())
            {
                state.model = Some(m.to_owned());
            }
            if let Some(sid) = ev["session_id"].as_str().filter(|s| !s.is_empty()) {
                state.session_id = Some(sid.to_owned());
            }
            let ok = ev["mcp_servers"].as_array().is_some_and(|list| {
                list.iter()
                    .any(|s| s["name"] == mcp::SERVER && s["status"] == "connected")
            });
            if !ok {
                host.clear_thinking();
                eprintln!("xsh: Claude Code could not reach the xsh tools; it cannot act");
            }
        }
        Some("stream_event") => handle_stream_event(host, &ev["event"], state),
        Some(
            "content_block_delta"
            | "content_block_stop"
            | "message_start"
            | "message_delta"
            | "message_stop",
        ) => handle_stream_event(host, ev, state),
        Some("assistant") => handle_assistant_event(host, ev, state),
        Some("result") => handle_result_event(ev, state),
        _ => {}
    }
}

struct StartOpts<'a> {
    claude: &'a Path,
    root: &'a Path,
    path: Option<&'a str>,
    goal: &'a str,
    model: Option<&'a str>,
    continue_session: bool,
    resume: Option<&'a str>,
}

/// A running Claude Code and the socket its MCP server talks to.
struct Started {
    /// Removed when the run ends.
    _dir: TempDir,
    child: tokio::process::Child,
    events: mpsc::Receiver<String>,
    rx: mpsc::Receiver<Call>,
    acceptor: tokio::task::JoinHandle<()>,
    event_reader: tokio::task::JoinHandle<()>,
    stderr_reader: tokio::task::JoinHandle<String>,
}

async fn read_stderr_bounded(mut stderr: tokio::process::ChildStderr) -> String {
    let mut kept = Vec::new();
    let mut buf = [0u8; 4096];
    let mut truncated = false;
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > STDERR_CAP {
                    let excess = kept.len() - STDERR_CAP;
                    kept.drain(..excess);
                    truncated = true;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&kept);
    if truncated {
        format!("… (stderr truncated)\n{text}")
    } else {
        text.into_owned()
    }
}

/// Opens the tool socket and starts Claude Code in `root` with `goal`.
async fn start(opts: StartOpts<'_>) -> Result<Started> {
    let dir = private_dir()?;
    let socket = dir.0.join("s");
    let listener = UnixListener::bind(&socket).context("cannot open the tool socket")?;
    let exe = std::env::current_exe().context("cannot find the xsh program")?;
    let token = random_token();
    let config = mcp_config(&exe, &socket);
    let mut cmd = tokio::process::Command::new(opts.claude);
    cmd.args(claude_args(
        &config,
        opts.model,
        opts.continue_session,
        opts.resume,
    ))
    .env(mcp::TOKEN_VAR, &token)
    .current_dir(opts.root)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    if let Some(p) = opts.path {
        cmd.env("PATH", p);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot start {}", opts.claude.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(opts.goal.as_bytes()).await?;
        drop(stdin);
    }
    let stdout = child.stdout.take().context("no output from Claude Code")?;
    let stderr = child.stderr.take().context("no stderr from Claude Code")?;
    let (ev_tx, events) = mpsc::channel::<String>(64);
    let event_reader = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        while let Ok(Some(line)) = mcp::read_line_capped(&mut reader, mcp::MAX_LINE_BYTES).await {
            if ev_tx.send(line).await.is_err() {
                break;
            }
        }
    });
    let stderr_reader = tokio::spawn(read_stderr_bounded(stderr));
    let (tx, rx) = mpsc::channel::<Call>(1);
    Ok(Started {
        _dir: dir,
        child,
        events,
        rx,
        acceptor: tokio::spawn(accept(listener, tx, token)),
        event_reader,
        stderr_reader,
    })
}

fn claude_banner(
    pal: &Pal,
    goal: &str,
    auto: bool,
    max_steps: Option<usize>,
    env_line: &str,
) -> String {
    if let Some(limit) = max_steps {
        return pal.agent_banner(goal, auto, limit, env_line);
    }
    let banner = pal.agent_banner(goal, false, 0, env_line);
    let badge = " ASK · 0/0 ";
    let replacement = " ASK ";
    let pad_cols = badge
        .chars()
        .count()
        .saturating_sub(replacement.chars().count());
    let rule_char = if pal.is_ascii() { '-' } else { '─' };
    let Some(badge_pos) = banner.find(badge) else {
        return banner;
    };
    let Some(rule_pos) = banner[..badge_pos].rfind(rule_char) else {
        return banner;
    };
    let insert_at = rule_pos + rule_char.len_utf8();
    let pad: String = std::iter::repeat_n(rule_char, pad_cols).collect();
    let mut out = String::with_capacity(banner.len() + pad.len());
    out.push_str(&banner[..insert_at]);
    out.push_str(&pad);
    out.push_str(&banner[insert_at..badge_pos]);
    out.push_str(replacement);
    out.push_str(&banner[badge_pos + badge.len()..]);
    out
}

fn format_usage_summary(
    usage: Option<TokenUsage>,
    cost_usd: Option<f64>,
    session_id: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(u) = usage
        && !u.is_empty()
    {
        parts.push(format!(
            "tokens: {} in / {} out ({} total)",
            u.input_tokens,
            u.output_tokens,
            u.total()
        ));
    }
    if let Some(cost) = cost_usd
        && cost.is_finite()
        && cost >= 0.0
    {
        parts.push(format!("cost: ${cost:.4}"));
    }
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        parts.push(format!("session: {}", sanitize_line(sid)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn print_captured_stderr(pal: &Pal, stderr: &str) {
    if stderr.trim().is_empty() {
        return;
    }
    eprintln!("\n{}  {}", pal.rail(), pal.err_bold("Claude Code stderr:"));
    for line in stderr.trim().lines() {
        eprintln!("{}  {}", pal.rail(), pal.dim(&sanitize_line(line)));
    }
}

fn save_claude_transcript(
    app: &App,
    goal: &str,
    answer: &str,
    model: Option<&str>,
    usage: Option<TokenUsage>,
) {
    let messages = vec![
        ChatMessage::user(rushy_ai::redact_secrets(goal)),
        ChatMessage::assistant(rushy_ai::redact_secrets(answer), Vec::new()),
    ];
    let mut transcript =
        Transcript::new("claude", rushy_history::now_ms(), "claude", messages).with_usage(usage);
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        transcript = transcript.with_model(m);
    }
    let source = match KeySource::from_mode(&app.cfg.history.key_source, rushy_ai::KEYRING_SERVICE)
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xsh: transcript not saved: {e}");
            return;
        }
    };
    let saved =
        TranscriptStore::open(app.paths.ai_dir(), &source).and_then(|s| s.save(&transcript));
    if let Err(e) = saved {
        eprintln!("xsh: transcript not saved: {e}");
    }
}

fn final_answer(
    answer: String,
    stopped: bool,
    limit_reached: bool,
    steps: usize,
    status: Option<i32>,
) -> String {
    if limit_reached {
        format!("*Stopped after {AUTOPILOT_MAX_STEPS} steps (the limit).*")
    } else if stopped {
        format!("*Stopped by you after {steps} step(s).*")
    } else if answer.trim().is_empty() {
        match status {
            Some(0) => "*Claude Code gave no summary.*".to_owned(),
            Some(c) => format!("*Claude Code ended with status {c}; see the messages above.*"),
            None => "*Claude Code was stopped.*".to_owned(),
        }
    } else {
        answer
    }
}

fn validate_flag_value(name: &str, value: Option<&str>) -> Result<()> {
    if let Some(v) = value
        && (v.starts_with('-') || v.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        bail!("invalid `{name}` value: `{v}`");
    }
    Ok(())
}

struct RunFinish<'a> {
    goal: &'a str,
    model: Option<&'a str>,
    pal: &'a Pal,
    started: Instant,
    steps: &'a [StepLog],
    stream_state: StreamState,
    stopped: bool,
    limit_reached: bool,
    status: Option<i32>,
    captured_stderr: &'a str,
}

fn finish_run(app: &App, fin: RunFinish<'_>) -> i32 {
    if fin.status != Some(0) && !fin.stopped && !fin.limit_reached {
        print_captured_stderr(fin.pal, fin.captured_stderr);
    }
    let usage = fin.stream_state.effective_usage();
    let cost_usd = fin.stream_state.total_cost_usd;
    let session_id = fin.stream_state.session_id.as_deref();
    let resolved_model = fin
        .stream_state
        .model
        .as_deref()
        .or(fin.model)
        .map(str::to_owned);
    let answer = final_answer(
        fin.stream_state.answer,
        fin.stopped,
        fin.limit_reached,
        fin.steps.len(),
        fin.status,
    );
    save_claude_transcript(app, fin.goal, &answer, resolved_model.as_deref(), usage);
    let completed = !fin.stopped && !fin.limit_reached && fin.status == Some(0);
    print!(
        "\n{}",
        fin.pal.agent_report_with_usage(
            fin.goal,
            &answer,
            fin.steps,
            Some(fin.started.elapsed()),
            completed,
            usage.as_ref(),
        )
    );
    if let Some(meta) = format_usage_summary(usage, cost_usd, session_id) {
        println!("  {}", fin.pal.dim(&meta));
    }
    if fin.stopped {
        130
    } else if fin.limit_reached {
        0
    } else {
        fin.status.unwrap_or(1)
    }
}

fn resolve_approval_mode(app: &App, auto: bool) -> (bool, Option<usize>) {
    // Read `ai.toml` only for approval/autopilot preferences; never fail
    // `ai claude` on an unrelated xsh provider key or network error.
    let ai_cfg = AiConfig::load(&app.paths.ai_file()).ok();
    let auto = auto || ai_cfg.as_ref().is_some_and(|c| c.default.autopilot);
    let ask_each = !auto && ai_cfg.as_ref().is_none_or(|c| c.default.approve_each_step);
    let max_steps = (!ask_each).then_some(AUTOPILOT_MAX_STEPS);
    (ask_each, max_steps)
}

/// `ai claude [--auto] [--model M] [--continue | --resume ID] <goal>`.
pub async fn run_with_options(
    app: &mut App,
    goal: &str,
    auto: bool,
    model: Option<&str>,
    continue_session: bool,
    resume: Option<&str>,
) -> Result<i32> {
    // `--model` names a Claude Code model here, not one for the xsh provider.
    app.set_model_override(None);
    validate_flag_value("--model", model)?;
    validate_flag_value("--resume", resume)?;
    let claude = find_claude(app)?;
    let root = app
        .shell
        .state()
        .cwd()
        .canonicalize()
        .context("the working directory is not available")?;
    let (ask_each, max_steps) = resolve_approval_mode(app, auto);
    let session = Session {
        history: app.recent_commands(15),
        bundles: app.effects.active.iter().cloned().collect(),
    };

    let path = app.shell.state().var("PATH").map(str::to_owned);
    let Started {
        _dir,
        mut child,
        mut events,
        mut rx,
        acceptor,
        event_reader,
        stderr_reader,
    } = start(StartOpts {
        claude: &claude,
        root: &root,
        path: path.as_deref(),
        goal,
        model,
        continue_session,
        resume,
    })
    .await?;

    let started = Instant::now();
    let pal = Pal::for_app(app);
    let cwd_display = display_path(&root, app.shell.state().home().as_deref());
    let model_tag = model.map_or_else(|| "claude".to_owned(), |m| format!("claude/{m}"));
    let env_line = format!("{cwd_display} · {model_tag} · xsh tools · guard ON");
    eprint!(
        "{}",
        claude_banner(&pal, goal, !ask_each, max_steps, &env_line)
    );
    let fg = app.shell.state().foreground();
    let host = CliHost {
        shell: &mut app.shell,
        ask_each,
        limit: max_steps,
        busy: Arc::new(AtomicBool::new(false)),
        interrupted: Arc::new(AtomicBool::new(false)),
        pal: pal.clone(),
        spinner: None,
        last_elapsed: Duration::ZERO,
        last_ran_live: false,
        streamed_text: false,
        term_int: app.cfg.shell.terminal_integration,
        steps: Vec::new(),
    };
    let mut run = Run {
        host,
        root,
        step: 0,
        max_steps,
        session,
        aborted: false,
        limit_reached: false,
    };
    let (stream_state, stopped) = run.drive(&mut events, &mut rx, &fg).await;
    run.host.clear_thinking();
    let limit_reached = run.limit_reached;
    if stopped || limit_reached {
        let _ = child.start_kill();
    }
    let status = child.wait().await.ok().and_then(|s| s.code());
    acceptor.abort();
    event_reader.abort();
    let captured_stderr = tokio::time::timeout(Duration::from_millis(500), stderr_reader)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let steps = std::mem::take(&mut run.host.steps);
    drop(run);

    Ok(finish_run(
        app,
        RunFinish {
            goal,
            model,
            pal: &pal,
            started,
            steps: &steps,
            stream_state,
            stopped,
            limit_reached,
            status,
            captured_stderr: &captured_stderr,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_gets_no_tools_of_its_own() {
        let config = mcp_config(Path::new("/x/xsh"), Path::new("/tmp/s"));
        assert_eq!(config["mcpServers"]["xsh"]["args"][0], "mcp");
        let args = claude_args(&config, Some("sonnet"), false, None);
        let pair = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        assert_eq!(pair("--tools").as_deref(), Some(""));
        assert_eq!(pair("--permission-mode").as_deref(), Some("dontAsk"));
        assert_eq!(pair("--allowedTools").as_deref(), Some("mcp__xsh"));
        assert_eq!(pair("--model").as_deref(), Some("sonnet"));
        assert!(pair("--disallowedTools").is_some_and(|t| t.contains("Bash")));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        assert!(args.iter().any(|a| a == "--restricted"));
        assert!(args.iter().any(|a| a == "--include-partial-messages"));
        assert!(!args.iter().any(|a| a == "--continue" || a == "--resume"));

        let cont = claude_args(&config, None, true, None);
        assert!(cont.iter().any(|a| a == "--continue"));
        assert!(!cont.iter().any(|a| a == "--resume"));

        let resumed = claude_args(&config, None, false, Some("sess-42"));
        let res_id = resumed
            .iter()
            .position(|a| a == "--resume")
            .and_then(|i| resumed.get(i + 1));
        assert_eq!(res_id.map(String::as_str), Some("sess-42"));
    }

    #[test]
    fn render_redacts_secrets_in_stdout_and_stderr() {
        let out = CommandOutput {
            status: 1,
            stdout: "OPENAI_API_KEY=sk-proj-1234567890abcdef\nok\n".into(),
            stderr: "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig_123\n"
                .into(),
        };
        let rendered = render(&out);
        assert!(!rendered.contains("sk-proj-1234567890abcdef"), "{rendered}");
        assert!(!rendered.contains("eyJhbGciOi"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }

    #[test]
    fn banner_omits_step_limit_in_ask_mode_with_exact_width() {
        for ascii in [false, true] {
            let pal = Pal::plain(ascii, 68);
            let ask = claude_banner(&pal, "fix tests", false, None, "~/proj · claude");
            assert!(ask.contains(" ASK "), "{ask}");
            assert!(!ask.contains("0/50"), "{ask}");
            assert!(!ask.contains("0/0"), "{ask}");
            for line in ask.trim().lines() {
                assert_eq!(
                    ratatui::text::Span::raw(line).width(),
                    68,
                    "ask banner width mismatch: {line:?}"
                );
            }
            let auto = claude_banner(&pal, "fix tests", true, Some(50), "~/proj · claude");
            assert!(auto.contains("AUTO · 0/50"), "{auto}");
        }
    }

    #[test]
    fn parses_result_usage_and_cost() {
        let u = parse_claude_usage(&json!({
            "input_tokens": 1200,
            "cache_read_input_tokens": 300,
            "output_tokens": 450
        }));
        assert_eq!(
            u,
            Some(TokenUsage {
                input_tokens: 1500,
                output_tokens: 450,
            })
        );
        let summary = format_usage_summary(u, Some(0.0123), Some("sess-9"));
        assert_eq!(
            summary.as_deref(),
            Some("tokens: 1500 in / 450 out (1950 total) · cost: $0.0123 · session: sess-9")
        );
        assert!(validate_flag_value("--resume", Some("--dangerously-skip-permissions")).is_err());
        assert!(validate_flag_value("--resume", Some("sess-9")).is_ok());
    }

    #[test]
    fn output_tail_keeps_the_end() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
        assert_eq!(tail("aé", 1), "");
    }
}
