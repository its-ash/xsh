//! Interactive terminal HUD widgets for agent and suggest modes:
//! inline mode picker (`Ask agent` vs `Agent auto`), live animated thinking
//! spinner with synchronized output, single-line approval / confirmation bars,
//! and secure `sudo` elevation prompt.

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Write as _};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use rushy_core::ast::{AndOr, Command, Compound, List, Pipe, Seg, Simple, Word};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use crate::pretty::Pal;
use crate::term::{SYNC_END, SYNC_START};

/// What the user picked in the `ai <prompt>` mode selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentChoice {
    /// Step-by-step approval before each command.
    Ask,
    /// Autopilot with safety checks active.
    Auto,
    /// Cancelled with Esc or `q`.
    Cancel,
    /// Interrupted with Ctrl-C.
    Interrupted,
}

/// What the user chose for a single agent step in Ask mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAction {
    /// Run this command now.
    Run,
    /// Skip this command and tell the agent.
    Skip,
    /// Switch to Agent auto for this and remaining steps.
    AutoRest,
    /// Abort the agent run.
    Abort,
}

/// What the user chose in the `ai suggest` / `ai fix` confirmation pill bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestAction {
    /// Place the command into the prompt buffer for editing.
    Insert,
    /// Run the command immediately.
    Run,
    /// Cancel without running or inserting.
    Cancel,
    /// Interrupted with Ctrl-C.
    Interrupted,
}

/// Outcome of a `sudo` credential prompt inside agent mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoAuth {
    /// Credentials verified and cached in the controlling terminal's sudo timestamp.
    Authenticated,
    /// User skipped/cancelled, entered an empty password, or failed all attempts.
    Declined,
    /// User pressed Ctrl-C during the prompt.
    Interrupted,
}

/// Restores cooked terminal mode and cursor visibility on drop.
struct RawGuard {
    active: bool,
}

impl RawGuard {
    fn enter() -> Option<Self> {
        enable_raw_mode().ok()?;
        let mut err = std::io::stderr();
        let _ = err.write_all(b"\x1b[?25l");
        let _ = err.flush();
        Some(Self { active: true })
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        if self.active {
            let mut err = std::io::stderr();
            let _ = err.write_all(b"\x1b[?25h");
            let _ = err.flush();
            let _ = disable_raw_mode();
        }
    }
}

/// Stops a blocking raw-mode poll loop when the caller drops its future.
struct StopFlag(Arc<AtomicBool>);

impl Drop for StopFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek().copied() {
                Some('[') => {
                    it.next();
                    for n in it.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(n) = it.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && it.peek() == Some(&'\\') {
                            it.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    it.next();
                }
                None => {}
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn vis_width(s: &str) -> usize {
    ratatui::text::Span::raw(strip_ansi(s)).width()
}

fn truncate_display(s: &str, max: usize, ascii: bool) -> String {
    if vis_width(s) <= max {
        return s.to_owned();
    }
    let ellipsis = if ascii { "..." } else { "…" };
    let ew = if ascii { 3 } else { 1 };
    if max <= ew {
        return s.chars().take(max).collect();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let cw = ratatui::text::Span::raw(&*ch.encode_utf8(&mut buf)).width();
        if w + cw + ew > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push_str(ellipsis);
    out
}

fn visual_rows_for(widths: &[usize], cols: usize) -> usize {
    let cols = cols.max(1);
    widths.iter().map(|&w| w.max(1).div_ceil(cols)).sum()
}

fn read_cooked() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_lowercase()
}

/// Maps a non-TTY text reply for the mode picker.
fn parse_mode_reply(reply: &str) -> AgentChoice {
    match reply.trim().to_ascii_lowercase().as_str() {
        "2" | "auto" | "agent auto" | "autopilot" | "u" => AgentChoice::Auto,
        "c" | "cancel" | "q" | "quit" | "abort" => AgentChoice::Cancel,
        "\x03" => AgentChoice::Interrupted,
        _ => AgentChoice::Ask,
    }
}

/// Maps a non-TTY text reply for step approval (empty/EOF safely skips).
fn parse_action_reply(reply: &str) -> StepAction {
    match reply.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "r" | "run" => StepAction::Run,
        "f" | "auto" | "all" => StepAction::AutoRest,
        "a" | "abort" | "q" | "quit" | "\x03" => StepAction::Abort,
        _ => StepAction::Skip,
    }
}

/// Maps a non-TTY text reply for suggestion confirmation.
fn parse_suggest_reply(reply: &str, allow_insert: bool) -> SuggestAction {
    match reply.trim().to_ascii_lowercase().as_str() {
        "\x03" => SuggestAction::Interrupted,
        "r" | "run" | "y" | "yes" => SuggestAction::Run,
        "" | "i" | "insert" if allow_insert => SuggestAction::Insert,
        _ => SuggestAction::Cancel,
    }
}

fn write_raw_frame(frame: &str) {
    let mut err = std::io::stderr();
    let _ = err.write_all(SYNC_START.as_bytes());
    for line in frame.lines() {
        let _ = err.write_all(line.as_bytes());
        let _ = err.write_all(b"\r\n");
    }
    let _ = err.write_all(SYNC_END.as_bytes());
    let _ = err.flush();
}

fn clear_raw_lines(rows: usize) {
    if rows == 0 {
        return;
    }
    let mut err = std::io::stderr();
    let _ = write!(err, "{SYNC_START}\x1b[{rows}A\r\x1b[J{SYNC_END}");
    let _ = err.flush();
}

fn pick_mode_raw(pal: &Pal, prompt: &str, stop: &AtomicBool) -> AgentChoice {
    let Some(_raw) = RawGuard::enter() else {
        return pick_mode_cooked(pal, prompt);
    };
    let mut pal = pal.clone();
    let mut term_cols = ratatui::crossterm::terminal::size()
        .map_or(pal.width + 2, |(c, _)| usize::from(c))
        .max(1);
    let mut selected = 0usize;
    let (frame, _) = pal.mode_picker_frame(prompt, selected);
    let mut line_widths: Vec<usize> = frame.lines().map(vis_width).collect();
    let mut rows = visual_rows_for(&line_widths, term_cols);
    write_raw_frame(&frame);
    let choice = loop {
        if stop.load(Ordering::SeqCst) {
            break AgentChoice::Interrupted;
        }
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break AgentChoice::Cancel,
        }
        let Ok(ev) = event::read() else {
            break AgentChoice::Cancel;
        };
        let k = match ev {
            Event::Resize(new_cols, _) => {
                let new_cols = usize::from(new_cols).max(1);
                let reflowed_rows = visual_rows_for(&line_widths, new_cols);
                clear_raw_lines(reflowed_rows);
                term_cols = new_cols;
                pal.width = new_cols.saturating_sub(2).clamp(20, 100);
                let (next_frame, _) = pal.mode_picker_frame(prompt, selected);
                line_widths = next_frame.lines().map(vis_width).collect();
                rows = visual_rows_for(&line_widths, term_cols);
                write_raw_frame(&next_frame);
                continue;
            }
            Event::Key(k) => k,
            _ => continue,
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let prev = selected;
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                break AgentChoice::Interrupted;
            }
            KeyCode::Esc | KeyCode::Char('q' | 'Q') => break AgentChoice::Cancel,
            KeyCode::Char('1' | 'a' | 'A') => break AgentChoice::Ask,
            KeyCode::Char('2' | 'u' | 'U') => break AgentChoice::Auto,
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::Char('j' | 'J' | 'k' | 'K')
            | KeyCode::Tab
            | KeyCode::BackTab => {
                selected = usize::from(selected == 0);
            }
            KeyCode::Enter => {
                break if selected == 0 {
                    AgentChoice::Ask
                } else {
                    AgentChoice::Auto
                };
            }
            _ => {}
        }
        if selected != prev {
            clear_raw_lines(rows);
            let (next_frame, _) = pal.mode_picker_frame(prompt, selected);
            line_widths = next_frame.lines().map(vis_width).collect();
            rows = visual_rows_for(&line_widths, term_cols);
            write_raw_frame(&next_frame);
        }
    };
    clear_raw_lines(rows);
    choice
}

fn pick_mode_cooked(pal: &Pal, prompt: &str) -> AgentChoice {
    let (frame, _) = pal.mode_picker_frame(prompt, 0);
    eprintln!("{frame}");
    eprint!("Select mode: [1] Ask agent, [2] Agent auto, [q] cancel (default: 1): ");
    let _ = std::io::stderr().flush();
    parse_mode_reply(&read_cooked())
}

/// Shows the inline 2-mode selector (`Ask agent` vs `Agent auto`) for `prompt`.
pub async fn pick_agent_mode(pal: &Pal, prompt: &str) -> AgentChoice {
    let pal = pal.clone();
    let prompt = prompt.to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopFlag(Arc::clone(&stop));
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    tokio::task::spawn_blocking(move || {
        if tty {
            pick_mode_raw(&pal, &prompt, &stop)
        } else {
            pick_mode_cooked(&pal, &prompt)
        }
    })
    .await
    .unwrap_or(AgentChoice::Cancel)
}

fn action_bar_raw(pal: &Pal, stop: &AtomicBool) -> StepAction {
    let Some(_raw) = RawGuard::enter() else {
        return action_bar_cooked();
    };
    let mut pal = pal.clone();
    let mut selected = 0usize;
    let draw = |p: &Pal, sel: usize| {
        let mut err = std::io::stderr();
        let _ = write!(
            err,
            "{SYNC_START}\r\x1b[2K{}{SYNC_END}",
            p.action_bar_line(sel)
        );
        let _ = err.flush();
    };
    draw(&pal, selected);
    let action = loop {
        if stop.load(Ordering::SeqCst) {
            break StepAction::Abort;
        }
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break StepAction::Skip,
        }
        let k = match event::read() {
            Ok(Event::Resize(cols, _)) => {
                pal.width = usize::from(cols).saturating_sub(2).clamp(20, 100);
                draw(&pal, selected);
                continue;
            }
            Ok(Event::Key(k)) => k,
            Ok(_) => continue,
            Err(_) => break StepAction::Skip,
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let prev = selected;
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                break StepAction::Abort;
            }
            KeyCode::Char('y' | 'Y') => break StepAction::Run,
            KeyCode::Char('n' | 'N') => break StepAction::Skip,
            KeyCode::Char('f' | 'F') => break StepAction::AutoRest,
            KeyCode::Esc | KeyCode::Char('q' | 'Q' | 'a' | 'A') => break StepAction::Abort,
            KeyCode::Left | KeyCode::Char('h' | 'H') | KeyCode::BackTab => {
                selected = (selected + 3) % 4;
            }
            KeyCode::Right | KeyCode::Char('l' | 'L') | KeyCode::Tab => {
                selected = (selected + 1) % 4;
            }
            KeyCode::Enter => {
                break match selected {
                    0 => StepAction::Run,
                    1 => StepAction::Skip,
                    2 => StepAction::AutoRest,
                    _ => StepAction::Abort,
                };
            }
            _ => {}
        }
        if selected != prev {
            draw(&pal, selected);
        }
    };
    let mut err = std::io::stderr();
    let _ = write!(err, "{SYNC_START}\r\x1b[2K{SYNC_END}");
    let _ = err.flush();
    action
}

fn action_bar_cooked() -> StepAction {
    eprint!("[y]es run, [n]o skip, [f] auto rest, [a]bort (default: skip)? ");
    let _ = std::io::stderr().flush();
    parse_action_reply(&read_cooked())
}

/// Interactive single-line approval bar for an agent step.
pub async fn ask_step_action(pal: &Pal) -> StepAction {
    let pal = pal.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopFlag(Arc::clone(&stop));
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    tokio::task::spawn_blocking(move || {
        if tty {
            action_bar_raw(&pal, &stop)
        } else {
            action_bar_cooked()
        }
    })
    .await
    .unwrap_or(StepAction::Skip)
}

// ---------------------------------------------------------------- suggest bar

fn confirm_suggest_cooked(allow_insert: bool) -> SuggestAction {
    if allow_insert {
        eprint!("[i]nsert in prompt (default), [r]un now, [c]ancel? ");
    } else {
        eprint!("[r]un now, [c]ancel (default)? ");
    }
    let _ = std::io::stderr().flush();
    parse_suggest_reply(&read_cooked(), allow_insert)
}

fn confirm_suggest_raw_with_stop(
    pal: &Pal,
    allow_insert: bool,
    stop: &AtomicBool,
) -> SuggestAction {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return confirm_suggest_cooked(allow_insert);
    }
    let Some(_raw) = RawGuard::enter() else {
        return confirm_suggest_cooked(allow_insert);
    };
    let mut pal = pal.clone();
    let count = if allow_insert { 3usize } else { 2usize };
    let mut selected = usize::from(!allow_insert);
    let draw = |p: &Pal, sel: usize| {
        let mut err = std::io::stderr();
        let _ = write!(
            err,
            "{SYNC_START}\r\x1b[2K{}{SYNC_END}",
            p.confirm_bar_line(allow_insert, sel)
        );
        let _ = err.flush();
    };
    draw(&pal, selected);
    let action = loop {
        if stop.load(Ordering::SeqCst) {
            break SuggestAction::Interrupted;
        }
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break SuggestAction::Cancel,
        }
        let k = match event::read() {
            Ok(Event::Resize(cols, _)) => {
                pal.width = usize::from(cols).saturating_sub(2).clamp(20, 100);
                draw(&pal, selected);
                continue;
            }
            Ok(Event::Key(k)) => k,
            Ok(_) => continue,
            Err(_) => break SuggestAction::Cancel,
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let prev = selected;
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                break SuggestAction::Interrupted;
            }
            KeyCode::Char('i' | 'I') if allow_insert => break SuggestAction::Insert,
            KeyCode::Char('r' | 'R' | 'y' | 'Y') => break SuggestAction::Run,
            KeyCode::Esc | KeyCode::Char('c' | 'C' | 'q' | 'Q' | 'n' | 'N') => {
                break SuggestAction::Cancel;
            }
            KeyCode::Left | KeyCode::Char('h' | 'H') | KeyCode::BackTab => {
                selected = (selected + count - 1) % count;
            }
            KeyCode::Right | KeyCode::Char('l' | 'L') | KeyCode::Tab => {
                selected = (selected + 1) % count;
            }
            KeyCode::Enter => {
                break if allow_insert {
                    match selected {
                        0 => SuggestAction::Insert,
                        1 => SuggestAction::Run,
                        _ => SuggestAction::Cancel,
                    }
                } else if selected == 0 {
                    SuggestAction::Run
                } else {
                    SuggestAction::Cancel
                };
            }
            _ => {}
        }
        if selected != prev {
            draw(&pal, selected);
        }
    };
    let mut err = std::io::stderr();
    let _ = write!(err, "{SYNC_START}\r\x1b[2K{SYNC_END}");
    let _ = err.flush();
    action
}

/// Async interactive pill-bar confirmation picker for `ai suggest` / `ai fix`
/// that exits cleanly if dropped.
pub async fn ask_suggest_action(pal: &Pal, allow_insert: bool) -> SuggestAction {
    let pal = pal.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopFlag(Arc::clone(&stop));
    tokio::task::spawn_blocking(move || confirm_suggest_raw_with_stop(&pal, allow_insert, &stop))
        .await
        .unwrap_or(SuggestAction::Cancel)
}

// ---------------------------------------------------------------- spinner

const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PULSE: &[&str] = &[
    "▰▱▱▱",
    "▰▰▱▱",
    "▰▰▰▱",
    "▰▰▰▰",
    "▱▰▰▰",
    "▱▱▰▰",
    "▱▱▱▰",
    "▱▱▱▱",
];

fn spinner_line_fit(
    pal: &Pal,
    label: &str,
    tick: usize,
    elapsed: Duration,
    max_cols: usize,
) -> String {
    let max_cols = max_cols.max(12);
    let spin = BRAILLE[tick % BRAILLE.len()];
    let bar = PULSE[(tick / 2) % PULSE.len()];
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let hint = "(Ctrl-C to stop)";
    let clean_label = strip_ansi(label);
    let rail_w = 1usize;
    let secs_w = secs.len();
    let label_w = vis_width(&clean_label);

    // Full layout: `{rail}  {spin} {bar}  {label}  {secs}  (Ctrl-C to stop)`
    let full_w = rail_w + 2 + 1 + 1 + 4 + 2 + label_w + 2 + secs_w + 2 + hint.len();
    if full_w <= max_cols {
        return format!(
            "{}  {} {}  {}  {}  {}",
            pal.rail(),
            pal.accent_bold(spin),
            pal.cyber(bar),
            pal.dim(&clean_label),
            pal.cyber(&secs),
            pal.dim(hint),
        );
    }

    // Medium layout (drop Ctrl-C hint): `{rail}  {spin} {bar}  {label}  {secs}`
    let fixed_with_bar = rail_w + 2 + 1 + 1 + 4 + 2 + 2 + secs_w;
    if max_cols >= fixed_with_bar + 4 {
        let room = max_cols - fixed_with_bar;
        let fit = truncate_display(&clean_label, room, pal.is_ascii());
        return format!(
            "{}  {} {}  {}  {}",
            pal.rail(),
            pal.accent_bold(spin),
            pal.cyber(bar),
            pal.dim(&fit),
            pal.cyber(&secs),
        );
    }

    // Narrow layout (drop pulse bar): `{rail}  {spin}  {label}  {secs}`
    let fixed_no_bar = rail_w + 2 + 1 + 2 + 2 + secs_w;
    if max_cols >= fixed_no_bar + 4 {
        let room = max_cols - fixed_no_bar;
        let fit = truncate_display(&clean_label, room, pal.is_ascii());
        return format!(
            "{}  {}  {}  {}",
            pal.rail(),
            pal.accent_bold(spin),
            pal.dim(&fit),
            pal.cyber(&secs),
        );
    }

    // Ultra-narrow fallback: `{rail} {spin} {secs}` clamped to `max_cols`.
    let compact = format!("{spin} {secs}");
    let fit = truncate_display(&compact, max_cols.saturating_sub(2).max(4), pal.is_ascii());
    format!("{} {}", pal.rail(), pal.accent_bold(&fit))
}

#[cfg(test)]
fn spinner_line(pal: &Pal, label: &str, tick: usize, elapsed: Duration) -> String {
    spinner_line_fit(pal, label, tick, elapsed, pal.width)
}

/// Live animated thinking indicator that clears cleanly without interleaving.
pub struct Spinner {
    active: Arc<Mutex<bool>>,
    label: Arc<Mutex<String>>,
    task: Option<tokio::task::JoinHandle<()>>,
    animated: bool,
}

impl Spinner {
    /// Starts the animated thinking bar on a TTY, or prints one static line
    /// in screen-reader / non-TTY mode.
    #[must_use]
    pub fn start(pal: &Pal, label: &str) -> Self {
        let shared_label = Arc::new(Mutex::new(label.to_owned()));
        let tty = std::io::stderr().is_terminal();
        if !tty || pal.is_ascii() {
            eprintln!("{}  {}", pal.rail(), pal.dim(label));
            return Self {
                active: Arc::new(Mutex::new(false)),
                label: shared_label,
                task: None,
                animated: false,
            };
        }
        let active = Arc::new(Mutex::new(true));
        let flag = Arc::clone(&active);
        let label_ref = Arc::clone(&shared_label);
        let pal = pal.clone();
        let started = Instant::now();
        // Draw frame 0 synchronously inside synchronized output so feedback appears immediately.
        {
            let cols = ratatui::crossterm::terminal::size()
                .map_or(pal.width, |(c, _)| usize::from(c).saturating_sub(1))
                .clamp(12, pal.width);
            let line = spinner_line_fit(&pal, label, 0, Duration::ZERO, cols);
            let mut err = std::io::stderr();
            let _ = write!(err, "{SYNC_START}\r\x1b[2K{line}{SYNC_END}");
            let _ = err.flush();
        }
        let task = tokio::spawn(async move {
            let mut tick = 1usize;
            let mut interval = tokio::time::interval(Duration::from_millis(80));
            interval.tick().await;
            loop {
                interval.tick().await;
                let Ok(guard) = flag.lock() else {
                    break;
                };
                if !*guard {
                    break;
                }
                let text = label_ref.lock().map(|g| g.clone()).unwrap_or_default();
                let cols = ratatui::crossterm::terminal::size()
                    .map_or(pal.width, |(c, _)| usize::from(c).saturating_sub(1))
                    .clamp(12, pal.width);
                let line = spinner_line_fit(&pal, &text, tick, started.elapsed(), cols);
                let mut err = std::io::stderr();
                let _ = write!(err, "{SYNC_START}\r\x1b[2K{line}{SYNC_END}");
                let _ = err.flush();
                drop(guard);
                tick = tick.wrapping_add(1);
            }
        });
        Self {
            active,
            label: shared_label,
            task: Some(task),
            animated: true,
        }
    }

    /// Updates the spinner's status label live (e.g. `"Checking safety…"`,
    /// `"Retrying (2/3)…"`).
    pub fn set_label(&self, label: impl Into<String>) {
        if let Ok(mut guard) = self.label.lock() {
            *guard = label.into();
        }
    }

    /// Stops the animation and erases the spinner line cleanly.
    pub fn stop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            let was = *guard;
            *guard = false;
            if was && self.animated {
                let mut err = std::io::stderr();
                let _ = write!(err, "{SYNC_START}\r\x1b[2K{SYNC_END}");
                let _ = err.flush();
            }
        }
        if let Some(h) = self.task.take() {
            h.abort();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------- sudo auth

const SUDO_BIN: &str = "/usr/bin/sudo";
const MAX_SUDO_ATTEMPTS: usize = 3;

/// Returns whether `command` invokes `sudo` in a way that may require
/// authentication (including `sudo -n ...`, pipelines, and wrappers).
#[must_use]
pub fn command_uses_sudo(command: &str) -> bool {
    let Ok(list) = rushy_core::parser::parse_program(command, &BTreeMap::new()) else {
        return false;
    };
    list_uses_sudo(&list)
}

fn list_uses_sudo(list: &List) -> bool {
    list.0.iter().any(|item| and_or_uses_sudo(&item.and_or))
}

fn and_or_uses_sudo(ao: &AndOr) -> bool {
    pipe_uses_sudo(&ao.first) || ao.rest.iter().any(|(_, p)| pipe_uses_sudo(p))
}

fn pipe_uses_sudo(pipe: &Pipe) -> bool {
    pipe.commands.iter().enumerate().any(|(i, cmd)| {
        if i > 0
            && let Command::Simple(s) = cmd
            && s.is_pipe_filter()
        {
            return false;
        }
        cmd_uses_sudo(cmd)
    })
}

fn cmd_uses_sudo(cmd: &Command) -> bool {
    match cmd {
        Command::Simple(s) => simple_uses_sudo(s),
        Command::Compound(c, _) => compound_uses_sudo(c),
        Command::Function(_, body) => cmd_uses_sudo(body),
    }
}

fn compound_uses_sudo(c: &Compound) -> bool {
    match c {
        Compound::Group(l) | Compound::Subshell(l) => list_uses_sudo(l),
        Compound::If {
            branches,
            otherwise,
        } => {
            branches
                .iter()
                .any(|(cond, body)| list_uses_sudo(cond) || list_uses_sudo(body))
                || otherwise.as_ref().is_some_and(list_uses_sudo)
        }
        Compound::For { items, body, .. } => {
            items
                .as_ref()
                .is_some_and(|ws| ws.iter().any(word_has_nested_sudo))
                || list_uses_sudo(body)
        }
        Compound::ArithFor { body, .. } => list_uses_sudo(body),
        Compound::While { cond, body, .. } => list_uses_sudo(cond) || list_uses_sudo(body),
        Compound::Case { word, arms } => {
            word_has_nested_sudo(word) || arms.iter().any(|a| list_uses_sudo(&a.body))
        }
        Compound::Arith(w) => word_has_nested_sudo(w),
        Compound::Cond(ws) => ws.iter().any(word_has_nested_sudo),
    }
}

fn word_has_nested_sudo(word: &Word) -> bool {
    word.segs.iter().any(|seg| match seg {
        Seg::Command { body, .. } | Seg::ProcIn(body) | Seg::ProcOut(body) => list_uses_sudo(body),
        Seg::Arith { expr, .. } => word_has_nested_sudo(expr),
        Seg::Lit { .. } | Seg::Tilde(_) | Seg::Param { .. } => false,
    })
}

fn word_literal(word: &Word) -> Option<String> {
    let mut out = String::new();
    for seg in &word.segs {
        if let Seg::Lit { text, .. } = seg {
            out.push_str(text);
        } else {
            return None;
        }
    }
    Some(out)
}

fn simple_uses_sudo(s: &Simple) -> bool {
    if s.assigns.iter().any(|a| word_has_nested_sudo(&a.value))
        || s.words.iter().any(word_has_nested_sudo)
    {
        return true;
    }
    let words: Vec<String> = s
        .words
        .iter()
        .map(|w| word_literal(w).unwrap_or_default())
        .collect();
    let trimmed = skip_wrappers(&words);
    let Some((prog, args)) = trimmed.split_first() else {
        return false;
    };
    let base = prog.rsplit('/').next().unwrap_or(prog);
    base == "sudo" && sudo_needs_auth(args)
}

fn skip_wrappers(mut words: &[String]) -> &[String] {
    loop {
        let Some(head) = words.first() else {
            return words;
        };
        let base = head.rsplit('/').next().unwrap_or(head);
        match base {
            "nohup" | "time" | "command" | "caffeinate" => {
                words = &words[1..];
                while let Some(arg) = words.first() {
                    if arg == "--" {
                        words = &words[1..];
                        break;
                    }
                    if arg.starts_with('-') {
                        words = &words[1..];
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                words = &words[1..];
                while let Some(arg) = words.first() {
                    if arg == "--" {
                        words = &words[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-u" | "-C" | "-S") {
                        words = words.get(2..).unwrap_or_default();
                    } else if arg.starts_with('-') || arg.contains('=') {
                        words = &words[1..];
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                words = &words[1..];
                while let Some(arg) = words.first() {
                    if arg == "-n" {
                        words = words.get(2..).unwrap_or_default();
                    } else if arg.starts_with('-') {
                        words = &words[1..];
                    } else {
                        break;
                    }
                }
            }
            _ => return words,
        }
    }
}

fn sudo_needs_auth(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    if matches!(
        args,
        [a] if matches!(a.as_str(), "-h" | "-k" | "--reset-timestamp")
    ) {
        return false;
    }
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return i + 1 < args.len();
        }
        if matches!(
            arg,
            "--help" | "-V" | "--version" | "-K" | "--remove-timestamp"
        ) {
            return false;
        }
        if matches!(
            arg,
            "-u" | "--user"
                | "-g"
                | "--group"
                | "-C"
                | "--close-from"
                | "-D"
                | "--chdir"
                | "-h"
                | "--host"
                | "-p"
                | "--prompt"
                | "-R"
                | "--chroot"
                | "-r"
                | "--role"
                | "-t"
                | "--type"
                | "-T"
                | "--command-timeout"
                | "-U"
                | "--other-user"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    true
}

/// Returns whether `stderr` indicates `sudo` failed because a password is needed.
#[must_use]
pub fn stderr_needs_sudo_password(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("sudo: a password is required")
        || lower.contains("sudo: a terminal is required to read the password")
        || lower.contains("sudo: no tty present and no askpass program specified")
        || (lower.contains("sudo:") && lower.contains("password is required"))
}

/// Checks non-interactively whether this terminal already holds a valid `sudo` ticket.
pub async fn sudo_has_ticket() -> bool {
    let mut cmd = tokio::process::Command::new(SUDO_BIN);
    cmd.args(["-n", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(3), cmd.status())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|st| st.success())
}

/// Validates `password` with `/usr/bin/sudo -S -p "" -v` to stamp the terminal's
/// credential cache without echoing or logging the secret.
async fn verify_sudo_password(password: &str) -> bool {
    let mut payload = Zeroizing::new(String::with_capacity(password.len() + 1));
    payload.push_str(password);
    payload.push('\n');

    let mut cmd = tokio::process::Command::new(SUDO_BIN);
    cmd.args(["-S", "-p", "", "-v"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes()).await;
        let _ = stdin.flush().await;
    }
    drop(payload);
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|st| st.success())
}

enum PasswordInput {
    Entered(Zeroizing<String>),
    Declined,
    Interrupted,
}

fn append_pasted_password(buf: &mut Zeroizing<String>, pasted: &str) {
    for c in pasted.chars() {
        if c == '\r' || c == '\n' {
            break;
        }
        if !c.is_control() {
            buf.push(c);
        }
    }
}

fn read_password_raw(pal: &Pal, user: &str, stop: &AtomicBool) -> PasswordInput {
    let Some(_raw) = RawGuard::enter() else {
        return PasswordInput::Declined;
    };
    let mut pal = pal.clone();
    let mut buf = Zeroizing::new(String::new());
    let lock = if pal.is_ascii() { "*" } else { "◈" };
    let mask_ch = if pal.is_ascii() { '*' } else { '•' };
    let label = format!("Password for {user}:");
    let hint = "(Enter verify · Esc skip)";

    let draw = |p: &Pal, len: usize| {
        let max_dots = p
            .width
            .saturating_sub(label.len() + hint.len() + 12)
            .clamp(8, 32);
        let shown = len.min(max_dots);
        let dots: String = std::iter::repeat_n(mask_ch, shown).collect();
        let mut err = std::io::stderr();
        let _ = write!(
            err,
            "{SYNC_START}\r\x1b[2K{}  {} {} {}  {}{SYNC_END}",
            p.rail(),
            p.warn_bold(lock),
            p.cyber_bold(&label),
            p.accent_bold(&dots),
            p.dim(hint),
        );
        let _ = err.flush();
    };
    draw(&pal, 0);

    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break PasswordInput::Interrupted;
        }
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break PasswordInput::Declined,
        }
        let k = match event::read() {
            Ok(Event::Paste(text)) => {
                let text = Zeroizing::new(text);
                append_pasted_password(&mut buf, &text);
                draw(&pal, buf.chars().count());
                continue;
            }
            Ok(Event::Resize(cols, _)) => {
                pal.width = usize::from(cols).saturating_sub(2).clamp(20, 100);
                draw(&pal, buf.chars().count());
                continue;
            }
            Ok(Event::Key(k)) => k,
            Ok(_) => continue,
            Err(_) => break PasswordInput::Declined,
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                break PasswordInput::Interrupted;
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                buf.clear();
                draw(&pal, 0);
            }
            KeyCode::Esc => break PasswordInput::Declined,
            KeyCode::Enter => {
                if buf.is_empty() {
                    break PasswordInput::Declined;
                }
                break PasswordInput::Entered(std::mem::take(&mut buf));
            }
            KeyCode::Backspace => {
                buf.pop();
                draw(&pal, buf.chars().count());
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                buf.push(c);
                draw(&pal, buf.chars().count());
            }
            _ => {}
        }
    };

    let mut err = std::io::stderr();
    let _ = write!(err, "{SYNC_START}\r\x1b[2K{SYNC_END}");
    let _ = err.flush();
    result
}

/// Prompts the user inside the active step card for their `sudo` password and
/// validates it with `/usr/bin/sudo -S -p "" -v` (up to 3 attempts).
pub async fn ensure_sudo_auth(pal: &Pal, user: &str) -> SudoAuth {
    let safe_user: String = user.chars().filter(|c| !c.is_control()).collect();
    let who = if safe_user.is_empty() {
        "sudo".to_owned()
    } else {
        safe_user
    };
    let ok_mark = if pal.is_ascii() { "ok" } else { "✓" };
    let fail_mark = if pal.is_ascii() { "x" } else { "✗" };
    let skip_mark = if pal.is_ascii() { "-" } else { "○" };
    let lock_mark = if pal.is_ascii() { "*" } else { "◈" };

    eprint!("{}", pal.step_sudo_bar());
    let _ = std::io::stderr().flush();

    for attempt in 1..=MAX_SUDO_ATTEMPTS {
        let pal_c = pal.clone();
        let who_c = who.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let _guard = StopFlag(Arc::clone(&stop));
        let input = tokio::task::spawn_blocking(move || read_password_raw(&pal_c, &who_c, &stop))
            .await
            .unwrap_or(PasswordInput::Declined);

        let password = match input {
            PasswordInput::Entered(pw) => pw,
            PasswordInput::Declined => {
                eprintln!(
                    "{}  {} {}",
                    pal.rail(),
                    pal.dim(skip_mark),
                    pal.dim("Sudo authentication declined")
                );
                return SudoAuth::Declined;
            }
            PasswordInput::Interrupted => return SudoAuth::Interrupted,
        };

        {
            let mut err = std::io::stderr();
            let _ = write!(
                err,
                "{SYNC_START}\r\x1b[2K{}  {} {}{SYNC_END}",
                pal.rail(),
                pal.warn_bold(lock_mark),
                pal.dim("Verifying credentials…")
            );
            let _ = err.flush();
        }

        let valid = verify_sudo_password(&password).await;
        drop(password);

        if valid {
            eprintln!(
                "\r\x1b[2K{}  {} {} {}",
                pal.rail(),
                pal.ok_bold(ok_mark),
                pal.ok_bold("Sudo authenticated"),
                pal.dim("· credentials cached")
            );
            return SudoAuth::Authenticated;
        }

        let left = MAX_SUDO_ATTEMPTS - attempt;
        if left > 0 {
            let word = if left == 1 { "attempt" } else { "attempts" };
            eprintln!(
                "\r\x1b[2K{}  {} {}",
                pal.rail(),
                pal.err_bold(fail_mark),
                pal.err_bold(&format!("Incorrect password — {left} {word} left"))
            );
        } else {
            eprintln!(
                "\r\x1b[2K{}  {} {}",
                pal.rail(),
                pal.err_bold(fail_mark),
                pal.err_bold("Sudo authentication failed")
            );
        }
    }

    SudoAuth::Declined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_reply_mapping() {
        assert_eq!(parse_mode_reply("1"), AgentChoice::Ask);
        assert_eq!(parse_mode_reply("ask"), AgentChoice::Ask);
        assert_eq!(parse_mode_reply(""), AgentChoice::Ask);
        assert_eq!(parse_mode_reply("2"), AgentChoice::Auto);
        assert_eq!(parse_mode_reply("auto"), AgentChoice::Auto);
        assert_eq!(parse_mode_reply("Agent Auto"), AgentChoice::Auto);
        assert_eq!(parse_mode_reply("q"), AgentChoice::Cancel);
        assert_eq!(parse_mode_reply("cancel"), AgentChoice::Cancel);
        assert_eq!(parse_mode_reply("\x03"), AgentChoice::Interrupted);
    }

    #[test]
    fn action_reply_mapping() {
        assert_eq!(parse_action_reply("y"), StepAction::Run);
        assert_eq!(parse_action_reply("yes"), StepAction::Run);
        assert_eq!(parse_action_reply("n"), StepAction::Skip);
        assert_eq!(parse_action_reply(""), StepAction::Skip);
        assert_eq!(parse_action_reply("f"), StepAction::AutoRest);
        assert_eq!(parse_action_reply("auto"), StepAction::AutoRest);
        assert_eq!(parse_action_reply("a"), StepAction::Abort);
        assert_eq!(parse_action_reply("q"), StepAction::Abort);
        assert_eq!(parse_action_reply("\x03"), StepAction::Abort);
    }

    #[test]
    fn suggest_reply_mapping() {
        assert_eq!(parse_suggest_reply("", true), SuggestAction::Insert);
        assert_eq!(parse_suggest_reply("i", true), SuggestAction::Insert);
        assert_eq!(parse_suggest_reply("r", true), SuggestAction::Run);
        assert_eq!(parse_suggest_reply("c", true), SuggestAction::Cancel);
        assert_eq!(parse_suggest_reply("", false), SuggestAction::Cancel);
        assert_eq!(parse_suggest_reply("i", false), SuggestAction::Cancel);
        assert_eq!(parse_suggest_reply("y", false), SuggestAction::Run);
        assert_eq!(
            parse_suggest_reply("\x03", true),
            SuggestAction::Interrupted
        );
    }

    #[test]
    fn spinner_frame_formats_elapsed_and_clamps_width() {
        let pal = Pal::plain(false, 80);
        let line = spinner_line(&pal, "Thinking…", 2, Duration::from_millis(1250));
        assert!(line.contains("Thinking…"), "{line}");
        assert!(line.contains("1.2s") || line.contains("1.3s"), "{line}");
        assert!(line.contains("Ctrl-C"), "{line}");
        assert!(vis_width(&line) <= pal.width, "{line}");

        for narrow in [20, 28, 40] {
            let p = Pal::plain(false, narrow);
            let clamped = spinner_line(
                &p,
                "Retrying provider request after transient failure (2/3)…",
                3,
                Duration::from_secs(12),
            );
            assert!(
                vis_width(&clamped) <= p.width,
                "spinner overflow at {narrow}: {clamped:?}"
            );
        }
    }

    #[test]
    fn paste_password_strips_newline_and_controls() {
        let mut buf = Zeroizing::new(String::new());
        append_pasted_password(&mut buf, "s3cr\x07et!\nsecond-line");
        assert_eq!(&*buf, "s3cret!");
    }

    #[test]
    fn resize_row_reflow_accounts_for_wrapping() {
        let widths = [40, 40, 40];
        assert_eq!(visual_rows_for(&widths, 80), 3);
        assert_eq!(visual_rows_for(&widths, 20), 6);
    }

    #[test]
    fn detects_sudo_commands_accurately() {
        for yes in [
            "sudo -n nmap -sn -PR 192.168.0.0/24",
            "sudo ls /var/db",
            "/usr/bin/sudo -u root id",
            "FOO=1 sudo dscacheutil -flushcache",
            "env LANG=C sudo arp-scan -l",
            "echo hi | sudo tee /tmp/x",
            "ls && sudo -k nmap -sn 192.168.0.0/24",
            "echo $(sudo whoami)",
            "sudo -v",
        ] {
            assert!(command_uses_sudo(yes), "expected sudo detection for: {yes}");
        }

        for no in [
            "nmap -sn 192.168.0.0/24",
            "sudo --version",
            "sudo -V",
            "sudo -h",
            "sudo --help",
            "sudo -k",
            "sudo -K",
            "sudo",
            "echo \"sudo -n nmap\"",
            "ps aux | \"sudo\"",
        ] {
            assert!(
                !command_uses_sudo(no),
                "unexpected sudo detection for: {no}"
            );
        }
    }

    #[test]
    fn detects_sudo_password_required_stderr() {
        assert!(stderr_needs_sudo_password("sudo: a password is required\n"));
        assert!(stderr_needs_sudo_password(
            "sudo: a terminal is required to read the password; either use the -S option"
        ));
        assert!(stderr_needs_sudo_password(
            "sudo: no tty present and no askpass program specified"
        ));
        assert!(!stderr_needs_sudo_password("nmap: command not found\n"));
        assert!(!stderr_needs_sudo_password(""));
    }
}
