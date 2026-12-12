//! Terminal integration: window title, OSC 7 working directory, OSC 133
//! prompt marks, OSC 9;4 progress, OSC 8 hyperlinks, synchronized output, and
//! notices when a long command ends.

use std::io::{self, IsTerminal as _, Write as _};
use std::path::Path;

use nu_ansi_term::{Color, Style};

/// Begins a synchronized output frame (`CSI ?2026h`) so terminals repaint
/// atomically without tearing or flicker.
pub const SYNC_START: &str = "\x1b[?2026h";

/// Ends a synchronized output frame (`CSI ?2026l`).
pub const SYNC_END: &str = "\x1b[?2026l";

/// Removes control characters so command text or URLs cannot inject escapes.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Percent-encodes a path for a `file://` URL.
fn encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
    }
    out
}

fn emit(seq: &str) {
    let mut out = io::stdout();
    if out.is_terminal() {
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }
}

/// Sets the title of the terminal.
pub fn set_title(title: &str) {
    emit(&format!("\x1b]0;{}\x07", clean(title)));
}

/// Before the prompt: report the directory, set the title, and mark the prompt.
pub fn prompt_start(cwd: &Path, host: &str) {
    let dir = cwd.to_string_lossy();
    let name = cwd
        .file_name()
        .map_or_else(|| dir.to_string(), |n| n.to_string_lossy().into_owned());
    emit(&format!(
        "\x1b]7;file://{}{}\x07\x1b]0;xsh: {}\x07\x1b]133;A\x07",
        clean(host),
        encode(&dir),
        clean(&name)
    ));
}

/// After the line is submitted: title shows the command; output starts.
pub fn command_start(line: &str) {
    let first: String = clean(line.lines().next().unwrap_or_default())
        .chars()
        .take(60)
        .collect();
    emit(&format!("\x1b]0;{first}\x07\x1b]133;C\x07"));
}

/// When the command ends, with its exit status.
pub fn command_end(status: i32) {
    emit(&format!("\x1b]133;D;{status}\x07"));
}

fn progress_seq(state: u8, pct: u8) -> String {
    let clamped = pct.min(100);
    format!("\x1b]9;4;{state};{clamped}\x07")
}

/// Reports determinate progress (`0..=100`) via `OSC 9;4;1;<pct>`.
pub fn progress_set(enabled: bool, pct: u8) {
    if enabled {
        emit(&progress_seq(1, pct));
    }
}

/// Reports indeterminate progress via `OSC 9;4;3;0`.
pub fn progress_indeterminate(enabled: bool) {
    if enabled {
        emit(&progress_seq(3, 0));
    }
}

/// Reports error progress (`0..=100`) via `OSC 9;4;2;<pct>`.
pub fn progress_error(enabled: bool, pct: u8) {
    if enabled {
        emit(&progress_seq(2, pct));
    }
}

/// Clears any terminal progress indicator via `OSC 9;4;0;0`.
pub fn progress_clear(enabled: bool) {
    if enabled {
        emit(&progress_seq(0, 0));
    }
}

/// Wraps `label` in an `OSC 8` clickable hyperlink when `color` is enabled.
///
/// Control characters are stripped from `url` to prevent escape injection.
/// Returns `label` unchanged when `color` is false or the cleaned URL is empty.
#[must_use]
pub fn hyperlink(url: &str, label: &str, color: bool) -> String {
    if !color {
        return label.to_owned();
    }
    let safe_url = clean(url);
    if safe_url.is_empty() {
        return label.to_owned();
    }
    format!("\x1b]8;;{safe_url}\x1b\\{label}\x1b]8;;\x1b\\")
}

fn format_notify_stderr(cmd: &str, status: i32, took: &str, color: bool) -> String {
    let ok = status == 0;
    let state = if ok { "done" } else { "failed" };
    if !color {
        let badge = if ok { "[ok]" } else { "[fail]" };
        return format!("{badge} xsh: `{cmd}` {state} ({status}) after {took}");
    }
    let badge = if ok {
        Style::new().fg(Color::Green).bold().paint("✓").to_string()
    } else {
        Style::new().fg(Color::Red).bold().paint("✗").to_string()
    };
    let cmd_styled = Style::new().bold().paint(cmd).to_string();
    let detail = if ok {
        Style::new()
            .dimmed()
            .paint(format!("{state} · {took}"))
            .to_string()
    } else {
        format!(
            "{} {}",
            Style::new()
                .fg(Color::Red)
                .paint(format!("{state} ({status})")),
            Style::new().dimmed().paint(format!("· {took}"))
        )
    };
    format!("{badge} {cmd_styled} {detail}")
}

fn format_notify_osc(msg: &str) -> String {
    // Use ECMA-48 ST (\x1b\\) terminators so silent mode never emits a BEL (\x07).
    format!("\x1b]9;{msg}\x1b\\\x1b]777;notify;xsh;{msg}\x1b\\")
}

/// A bell, desktop notification, and styled one-line notice after a long
/// command; `silent` skips the `\x07` terminal bell.
///
/// Emits both `OSC 9` and `OSC 777;notify;xsh;<msg>` for desktop notifications
/// and prints a styled diagnostic notice on standard error.
pub fn notify_with_opts(line: &str, status: i32, took: &str, silent: bool) {
    let cmd: String = clean(line).chars().take(60).collect();
    let took = clean(took);
    let state = if status == 0 { "done" } else { "failed" };
    let stderr_tty = io::stderr().is_terminal();
    let color = stderr_tty && std::env::var_os("NO_COLOR").is_none();
    let notice = format_notify_stderr(&cmd, status, &took, color);
    if !silent && stderr_tty {
        eprintln!("\x07{notice}");
    } else {
        eprintln!("{notice}");
    }
    let msg = format!("xsh: {cmd} {state} after {took}");
    emit(&format_notify_osc(&msg));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_sequences_clamp_percent() {
        assert_eq!(progress_seq(1, 42), "\x1b]9;4;1;42\x07");
        assert_eq!(progress_seq(1, 250), "\x1b]9;4;1;100\x07");
        assert_eq!(progress_seq(2, 120), "\x1b]9;4;2;100\x07");
        assert_eq!(progress_seq(3, 0), "\x1b]9;4;3;0\x07");
        assert_eq!(progress_seq(0, 0), "\x1b]9;4;0;0\x07");
    }

    #[test]
    fn hyperlink_emits_osc8_and_sanitizes_controls() {
        assert_eq!(
            hyperlink("https://example.com", "docs", true),
            "\x1b]8;;https://example.com\x1b\\docs\x1b]8;;\x1b\\"
        );
        assert_eq!(hyperlink("https://example.com", "docs", false), "docs");
        assert_eq!(
            hyperlink("https://a.test/\x1b]0;evil\x07x", "safe", true),
            "\x1b]8;;https://a.test/]0;evilx\x1b\\safe\x1b]8;;\x1b\\"
        );
        assert_eq!(hyperlink("\x07\x1b", "empty", true), "empty");
    }

    #[test]
    fn notify_formats_osc_and_styled_stderr() {
        let osc = format_notify_osc("xsh: cargo test done after 12.3s");
        assert!(osc.contains("\x1b]9;xsh: cargo test done after 12.3s\x1b\\"));
        assert!(osc.contains("\x1b]777;notify;xsh;xsh: cargo test done after 12.3s\x1b\\"));
        assert!(!osc.contains('\x07'), "OSC notifications must not emit BEL");

        let plain_ok = format_notify_stderr("cargo build", 0, "4.2s", false);
        assert_eq!(plain_ok, "[ok] xsh: `cargo build` done (0) after 4.2s");
        let styled_err = format_notify_stderr("cargo test", 1, "8.1s", true);
        assert!(styled_err.contains('✗') && styled_err.contains("failed (1)"));
        assert_eq!(SYNC_START, "\x1b[?2026h");
        assert_eq!(SYNC_END, "\x1b[?2026l");
    }
}
