//! Interactive futuristic terminal HUD widgets for agent mode:
//! inline mode picker (`Ask agent` vs `Agent auto`), live animated thinking
//! spinner, and single-line step approval bar.

use std::io::{IsTerminal as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use crate::pretty::Pal;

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

fn write_raw_frame(frame: &str) {
    let mut err = std::io::stderr();
    for line in frame.lines() {
        let _ = err.write_all(line.as_bytes());
        let _ = err.write_all(b"\r\n");
    }
    let _ = err.flush();
}

fn clear_raw_lines(rows: usize) {
    if rows == 0 {
        return;
    }
    let mut err = std::io::stderr();
    let _ = write!(err, "\x1b[{rows}A\r\x1b[J");
    let _ = err.flush();
}

fn pick_mode_raw(pal: &Pal, prompt: &str, stop: &AtomicBool) -> AgentChoice {
    let Some(_raw) = RawGuard::enter() else {
        return pick_mode_cooked(pal, prompt);
    };
    let mut selected = 0usize;
    let (frame, mut rows) = pal.mode_picker_frame(prompt, selected);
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
        let Ok(Event::Key(k)) = event::read() else {
            continue;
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
            let (next_frame, next_rows) = pal.mode_picker_frame(prompt, selected);
            rows = next_rows;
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
    let mut selected = 0usize;
    let draw = |sel: usize| {
        let mut err = std::io::stderr();
        let _ = write!(err, "\r\x1b[2K{}", pal.action_bar_line(sel));
        let _ = err.flush();
    };
    draw(selected);
    let action = loop {
        if stop.load(Ordering::SeqCst) {
            break StepAction::Abort;
        }
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break StepAction::Skip,
        }
        let Ok(Event::Key(k)) = event::read() else {
            continue;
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
            draw(selected);
        }
    };
    let mut err = std::io::stderr();
    let _ = err.write_all(b"\r\x1b[2K");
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

fn spinner_line(pal: &Pal, label: &str, tick: usize, elapsed: Duration) -> String {
    let spin = BRAILLE[tick % BRAILLE.len()];
    let bar = PULSE[(tick / 2) % PULSE.len()];
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    format!(
        "{}  {} {}  {}  {}  {}",
        pal.rail(),
        pal.cyber_bold(spin),
        pal.cyber(bar),
        pal.dim(label),
        pal.cyber(&secs),
        pal.dim("(Ctrl-C to stop)"),
    )
}

/// Live animated thinking indicator that clears cleanly without interleaving.
pub struct Spinner {
    active: Arc<Mutex<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
    animated: bool,
}

impl Spinner {
    /// Starts the animated thinking bar on a TTY, or prints one static line
    /// in screen-reader / non-TTY mode.
    #[must_use]
    pub fn start(pal: &Pal, label: &str) -> Self {
        let tty = std::io::stderr().is_terminal();
        if !tty || pal.is_ascii() {
            eprintln!("{}  {}", pal.rail(), pal.dim(label));
            return Self {
                active: Arc::new(Mutex::new(false)),
                task: None,
                animated: false,
            };
        }
        let active = Arc::new(Mutex::new(true));
        let flag = Arc::clone(&active);
        let pal = pal.clone();
        let label = label.to_owned();
        let started = Instant::now();
        // Draw frame 0 synchronously so feedback appears on the first millisecond.
        {
            let mut err = std::io::stderr();
            let _ = write!(
                err,
                "\r\x1b[2K{}",
                spinner_line(&pal, &label, 0, Duration::ZERO)
            );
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
                let line = spinner_line(&pal, &label, tick, started.elapsed());
                let mut err = std::io::stderr();
                let _ = write!(err, "\r\x1b[2K{line}");
                let _ = err.flush();
                drop(guard);
                tick = tick.wrapping_add(1);
            }
        });
        Self {
            active,
            task: Some(task),
            animated: true,
        }
    }

    /// Stops the animation and erases the spinner line cleanly.
    pub fn stop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            let was = *guard;
            *guard = false;
            if was && self.animated {
                let mut err = std::io::stderr();
                let _ = err.write_all(b"\r\x1b[2K");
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
    fn spinner_frame_formats_elapsed() {
        let pal = Pal::plain(false, 80);
        let line = spinner_line(&pal, "Thinking…", 2, Duration::from_millis(1250));
        assert!(line.contains("Thinking…"), "{line}");
        assert!(line.contains("1.2s") || line.contains("1.3s"), "{line}");
        assert!(line.contains("Ctrl-C"), "{line}");
    }
}
