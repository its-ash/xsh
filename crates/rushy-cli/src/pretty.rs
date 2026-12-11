//! Terminal formatting for AI answers.
//!
//! - [`markdown`] renders the Markdown that models write: headings, lists,
//!   quotes, code blocks, `inline code`, **bold**, and pipe tables, which
//!   become box-drawn tables that fit the terminal width.
//! - [`Pal::bubble`] puts an answer in a speech bubble said by the xsh mascot.
//! - [`Pal::card_head`] and friends draw one agent step as a card.
//!
//! With the `mono` theme, `NO_COLOR`, or output that is not a terminal there
//! are no colors. In screen-reader mode only ASCII is used.

use std::fmt::Write as _;

use nu_ansi_term::{Color, Style};
use ratatui::style::Color as Ui;
use rushy_tui::Theme;

/// The widest a block of AI text gets, even on a wide terminal.
const MAX_WIDTH: usize = 100;

/// Display width of plain text (wide characters count as two columns).
fn width(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

/// Whether `bg` is a light terminal background (high perceived luminance).
fn is_light_bg(bg: Ui) -> bool {
    match bg {
        Ui::White | Ui::Gray => true,
        Ui::Rgb(r, g, b) => {
            let lum = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
            lum > 140.0
        }
        _ => false,
    }
}

/// Box-drawing characters, or their ASCII stand-ins.
#[derive(Debug, Clone, Copy)]
struct Glyphs {
    h: &'static str,
    v: &'static str,
    rail: &'static str,
    tl: &'static str,
    tr: &'static str,
    bl: &'static str,
    br: &'static str,
    lt: &'static str,
    rt: &'static str,
    tt: &'static str,
    bt: &'static str,
    cross: &'static str,
    bullet: &'static str,
    ok: &'static str,
    fail: &'static str,
    diamond: &'static str,
    arrow: &'static str,
    prompt: &'static str,
    skip: &'static str,
    node: &'static str,
}

const UNICODE: Glyphs = Glyphs {
    h: "─",
    v: "│",
    rail: "┃",
    tl: "╭",
    tr: "╮",
    bl: "╰",
    br: "╯",
    lt: "├",
    rt: "┤",
    tt: "┬",
    bt: "┴",
    cross: "┼",
    bullet: "•",
    ok: "✓",
    fail: "✗",
    diamond: "◈",
    arrow: "▸",
    prompt: "❯",
    skip: "○",
    node: "⏣",
};

const ASCII: Glyphs = Glyphs {
    h: "-",
    v: "|",
    rail: "|",
    tl: "+",
    tr: "+",
    bl: "+",
    br: "+",
    lt: "+",
    rt: "+",
    tt: "+",
    bt: "+",
    cross: "+",
    bullet: "*",
    ok: "ok",
    fail: "x",
    diamond: "*",
    arrow: ">",
    prompt: ">",
    skip: "-",
    node: "@",
};

/// Colors and glyphs for AI output.
///
/// Uses a dedicated AI color palette (electric violet, holographic cyan, and
/// cool ice-white on dark terminals; royal indigo, deep teal, and slate on
/// light terminals) so AI panels and prose stay distinct from shell output.
#[derive(Debug, Clone)]
pub struct Pal {
    g: Glyphs,
    color: bool,
    ascii: bool,
    accent: Style,
    cyber: Style,
    border: Style,
    text: Style,
    bold: Style,
    italic: Style,
    ok: Style,
    warn: Style,
    err: Style,
    dim: Style,
    code: Style,
    pill_auto: Style,
    pill_ask: Style,
    pill_ok: Style,
    pill_err: Style,
    pill_warn: Style,
    selected: Style,
    /// Columns available.
    pub width: usize,
}

/// One styled line and its display width.
pub type Out = (String, usize);

impl Pal {
    /// Plain output: no colors, `width` columns.
    #[must_use]
    pub fn plain(ascii: bool, width: usize) -> Self {
        Self {
            g: if ascii { ASCII } else { UNICODE },
            color: false,
            ascii,
            accent: Style::new(),
            cyber: Style::new(),
            border: Style::new(),
            text: Style::new(),
            bold: Style::new(),
            italic: Style::new(),
            ok: Style::new(),
            warn: Style::new(),
            err: Style::new(),
            dim: Style::new(),
            code: Style::new(),
            pill_auto: Style::new(),
            pill_ask: Style::new(),
            pill_ok: Style::new(),
            pill_err: Style::new(),
            pill_warn: Style::new(),
            selected: Style::new(),
            width: width.clamp(20, MAX_WIDTH),
        }
    }

    /// Styles derived for `theme` using a dedicated futuristic AI palette.
    /// `color` is false when the output is not a terminal.
    #[must_use]
    pub fn new(theme: &Theme, ascii: bool, color: bool, width: usize) -> Self {
        let mut p = Self::plain(ascii, width);
        if color && !theme.plain {
            p.color = true;
            if is_light_bg(theme.background) {
                let violet = Color::Rgb(0x6d, 0x28, 0xd9);
                let cyan = Color::Rgb(0x0e, 0x74, 0x90);
                let ok = Color::Rgb(0x04, 0x78, 0x57);
                let warn = Color::Rgb(0xb4, 0x53, 0x09);
                let err = Color::Rgb(0xbe, 0x12, 0x3c);
                let white = Color::Rgb(0xff, 0xff, 0xff);
                p.accent = Style::new().fg(violet);
                p.cyber = Style::new().fg(cyan);
                p.border = Style::new().fg(Color::Rgb(0x81, 0x8c, 0xf8));
                p.text = Style::new().fg(Color::Rgb(0x1e, 0x29, 0x3b));
                p.bold = Style::new().fg(Color::Rgb(0x0f, 0x17, 0x2a)).bold();
                p.italic = Style::new().fg(Color::Rgb(0x4c, 0x1d, 0x95)).italic();
                p.ok = Style::new().fg(ok);
                p.warn = Style::new().fg(warn);
                p.err = Style::new().fg(err);
                p.dim = Style::new().fg(Color::Rgb(0x64, 0x74, 0x8b));
                p.code = Style::new().fg(Color::Rgb(0x03, 0x69, 0xa1));
                p.pill_auto = Style::new().fg(white).on(cyan).bold();
                p.pill_ask = Style::new().fg(white).on(violet).bold();
                p.pill_ok = Style::new().fg(white).on(ok).bold();
                p.pill_err = Style::new().fg(white).on(err).bold();
                p.pill_warn = Style::new().fg(white).on(warn).bold();
                p.selected = Style::new().fg(white).on(violet).bold();
            } else {
                let ink = Color::Rgb(0x05, 0x05, 0x0a);
                let violet = Color::Rgb(0xc0, 0x84, 0xfc);
                let cyan = Color::Rgb(0x38, 0xd9, 0xff);
                let ok = Color::Rgb(0x34, 0xd3, 0x99);
                let warn = Color::Rgb(0xfb, 0xbf, 0x24);
                let err = Color::Rgb(0xff, 0x4d, 0x6d);
                p.accent = Style::new().fg(violet);
                p.cyber = Style::new().fg(cyan);
                p.border = Style::new().fg(Color::Rgb(0x6d, 0x5c, 0xae));
                p.text = Style::new().fg(Color::Rgb(0xe2, 0xec, 0xff));
                p.bold = Style::new().fg(Color::Rgb(0xff, 0xff, 0xff)).bold();
                p.italic = Style::new().fg(Color::Rgb(0xc4, 0xb5, 0xfd)).italic();
                p.ok = Style::new().fg(ok);
                p.warn = Style::new().fg(warn);
                p.err = Style::new().fg(err);
                p.dim = Style::new().fg(Color::Rgb(0x88, 0x92, 0xb0));
                p.code = Style::new().fg(Color::Rgb(0x7d, 0xf9, 0xff));
                p.pill_auto = Style::new().fg(ink).on(cyan).bold();
                p.pill_ask = Style::new().fg(ink).on(violet).bold();
                p.pill_ok = Style::new().fg(ok).on(Color::Rgb(0x0a, 0x29, 0x20)).bold();
                p.pill_err = Style::new()
                    .fg(Color::Rgb(0xff, 0xff, 0xff))
                    .on(Color::Rgb(0xe1, 0x1d, 0x48))
                    .bold();
                p.pill_warn = Style::new().fg(ink).on(warn).bold();
                p.selected = Style::new().fg(ink).on(violet).bold();
            }
        }
        p
    }

    /// Whether ASCII / screen-reader mode is enabled.
    #[must_use]
    pub const fn is_ascii(&self) -> bool {
        self.ascii
    }

    /// The palette for the current process: the app's theme and settings,
    /// and the width of the terminal on standard error.
    #[must_use]
    pub fn for_app(app: &crate::app::App) -> Self {
        use std::io::IsTerminal as _;
        let tty = std::io::stderr().is_terminal() && std::io::stdout().is_terminal();
        let cols = ratatui::crossterm::terminal::size().map_or(80, |(c, _)| usize::from(c));
        Self::new(
            &app.theme,
            app.cfg.ui.screen_reader,
            tty && !app.cfg.ui.no_color && std::env::var_os("NO_COLOR").is_none(),
            cols.saturating_sub(2),
        )
    }

    fn paint(&self, style: Style, text: &str) -> String {
        if self.color && style != Style::new() {
            style.paint(text).to_string()
        } else {
            text.to_owned()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.paint(self.bold, text)
    }

    /// Primary AI violet accent, bold.
    #[must_use]
    pub fn accent_bold(&self, text: &str) -> String {
        self.paint(self.accent.bold(), text)
    }

    /// Dimmed text, for status lines such as "thinking".
    #[must_use]
    pub fn dim(&self, text: &str) -> String {
        self.paint(self.dim, text)
    }

    /// Cyber-accented text for HUD telemetry, headers, and spinners.
    #[must_use]
    pub fn cyber(&self, text: &str) -> String {
        self.paint(self.cyber, text)
    }

    /// Bold cyber-accented text.
    #[must_use]
    pub fn cyber_bold(&self, text: &str) -> String {
        self.paint(self.cyber.bold(), text)
    }

    /// Success-colored bold text.
    #[must_use]
    pub fn ok_bold(&self, text: &str) -> String {
        self.paint(self.ok.bold(), text)
    }

    /// Warning/elevation bold text.
    #[must_use]
    pub fn warn_bold(&self, text: &str) -> String {
        self.paint(self.warn.bold(), text)
    }

    /// Error-colored bold text.
    #[must_use]
    pub fn err_bold(&self, text: &str) -> String {
        self.paint(self.err.bold(), text)
    }

    /// Highlighted active choice pill for interactive pickers.
    #[must_use]
    pub fn selected(&self, text: &str) -> String {
        self.paint(self.selected, text)
    }

    /// The vertical timeline rail prefix (`┃` or `|`).
    #[must_use]
    pub fn rail(&self) -> String {
        self.paint(self.border, self.g.rail)
    }

    /// Formats a step duration such as `0.14s` or `1m02s`.
    #[must_use]
    pub fn fmt_elapsed(d: std::time::Duration) -> String {
        let secs = d.as_secs_f64();
        if secs < 60.0 {
            format!("{secs:.2}s")
        } else {
            let s = d.as_secs();
            format!("{}m{:02}s", s / 60, s % 60)
        }
    }

    fn rule(&self, n: usize) -> String {
        self.g.h.repeat(n)
    }

    /// Full-width framed header bar: `╭─ <left> ──── <right> ─╮`.
    fn hud_header_line(&self, left: &str, left_w: usize, right: &str, right_w: usize) -> String {
        let g = &self.g;
        let total = self.width;
        let used = 4 + left_w + right_w;
        let fill = total.saturating_sub(used).max(1);
        format!(
            "{}{}{}{}{}{}",
            self.paint(self.border, &format!("{}{}", g.tl, g.h)),
            left,
            self.paint(self.border, &self.rule(fill)),
            right,
            self.paint(self.border, g.h),
            self.paint(self.border, g.tr),
        )
    }

    /// Full-width open-right divider: `├─ <label> ────╯`.
    fn hud_divider_open(&self, label: &str) -> String {
        let g = &self.g;
        let title = format!(" {label} ");
        let fill = self.width.saturating_sub(width(&title) + 3).max(4);
        format!(
            "{}{}{}{}\n",
            self.paint(self.border, &format!("{}{}", g.lt, g.h)),
            self.paint(self.cyber.bold(), &title),
            self.paint(self.border, &self.rule(fill)),
            self.paint(self.border, g.br),
        )
    }

    /// Full-width closed bottom border: `╰──────────────╯`.
    fn hud_bottom_closed(&self) -> String {
        let g = &self.g;
        let fill = self.width.saturating_sub(2).max(4);
        format!(
            "{}{}{}\n",
            self.paint(self.border, g.bl),
            self.paint(self.border, &self.rule(fill)),
            self.paint(self.border, g.br),
        )
    }

    /// Padded row inside a closed HUD box: `│  <content><pad> │`.
    fn hud_box_row(&self, styled_content: &str, content_w: usize) -> String {
        let g = &self.g;
        let inner = self.width.saturating_sub(4).max(16);
        let pad = " ".repeat(inner.saturating_sub(content_w));
        format!(
            "{} {styled_content}{pad} {}\n",
            self.paint(self.border, g.v),
            self.paint(self.border, g.v),
        )
    }

    // ------------------------------------------------------------ bubble

    /// `text` (Markdown) in a speech bubble, said by the xsh robot named `who`.
    #[must_use]
    pub fn bubble(&self, text: &str, who: &str) -> String {
        let inner = self.width.saturating_sub(4).max(16);
        let mut lines = markdown(text, inner, self);
        while lines.last().is_some_and(|(_, w)| *w == 0) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push((String::new(), 0));
        }
        let w = lines.iter().map(|(_, w)| *w).max().unwrap_or(0).max(12);
        let g = &self.g;
        let border = |s: &str| self.paint(self.accent, s);
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}",
            border(&format!("{}{}{}", g.tl, self.rule(w + 2), g.tr))
        );
        for (line, lw) in &lines {
            let pad = " ".repeat(w.saturating_sub(*lw));
            let _ = writeln!(out, "{} {line}{pad} {}", border(g.v), border(g.v));
        }
        let _ = writeln!(
            out,
            "{}",
            border(&format!("{}{}{}", g.bl, self.rule(w + 2), g.br))
        );
        out.push_str(&self.mascot(who));
        out
    }

    /// The end of an agent run: status banner, answer, and step telemetry table.
    #[must_use]
    pub fn agent_report(
        &self,
        question: &str,
        answer: &str,
        steps: &[StepLog],
        elapsed: Option<std::time::Duration>,
        completed: bool,
    ) -> String {
        let mut md = format!(
            "### Question\n{}\n\n### Answer\n{}\n",
            question.trim(),
            answer.trim()
        );
        if !steps.is_empty() {
            md.push_str("\n### Execution\n| # | Command | Result | Output |\n|---|---|---|---|\n");
            for (n, s) in steps.iter().enumerate() {
                let _ = writeln!(
                    md,
                    "| {} | {} | {} | {} |",
                    n + 1,
                    code_cell(&s.command),
                    s.result.replace('|', "\\|"),
                    code_cell(&truncate(&s.output, 60)),
                );
            }
        }
        let inner = self.width.saturating_sub(4).max(16);
        let mut lines = markdown(&md, inner, self);
        while lines.last().is_some_and(|(_, w)| *w == 0) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push((String::new(), 0));
        }
        let g = &self.g;
        let title_plain = if completed {
            format!(" {} XSH AGENT // COMPLETE ", g.diamond)
        } else {
            format!(" {} XSH AGENT // STOPPED ", g.diamond)
        };
        let status_mark = if completed { g.ok } else { g.fail };
        let meta_plain = match elapsed {
            Some(d) => format!(
                " {} step(s) · {} · {} ",
                steps.len(),
                Self::fmt_elapsed(d),
                status_mark
            ),
            None => format!(" {} step(s) · {} ", steps.len(), status_mark),
        };
        let min_w = width(&title_plain) + width(&meta_plain) + 1;
        let w = lines
            .iter()
            .map(|(_, lw)| *lw)
            .max()
            .unwrap_or(0)
            .max(min_w)
            .min(inner.max(min_w));
        let border = |s: &str| self.paint(self.border, s);
        let title_style = if completed {
            self.cyber.bold()
        } else {
            self.err.bold()
        };
        let meta_style = if completed {
            self.pill_ok
        } else {
            self.pill_err
        };
        let fill = w
            .saturating_sub(width(&title_plain) + width(&meta_plain))
            .max(1);
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}{}{}{}{}{}",
            border(&format!("{}{}", g.tl, g.h)),
            self.paint(title_style, &title_plain),
            border(&self.rule(fill)),
            self.paint(meta_style, &meta_plain),
            border(g.h),
            border(g.tr),
        );
        for (line, lw) in &lines {
            let pad = " ".repeat(w.saturating_sub(*lw));
            let _ = writeln!(out, "{} {line}{pad} {}", border(g.v), border(g.v));
        }
        let _ = writeln!(
            out,
            "{}{}{}",
            border(g.bl),
            border(&self.rule(w + 2)),
            border(g.br)
        );
        out
    }

    // ------------------------------------------------------------ futuristic HUD

    /// Mission header printed once at the start of an agent run in this terminal.
    #[must_use]
    pub fn agent_banner(&self, goal: &str, auto: bool, max_steps: usize, env_line: &str) -> String {
        let g = &self.g;
        let title_plain = format!(" {} XSH // AGENT ", g.diamond);
        let badge_plain = if auto {
            format!(" AUTO · 0/{max_steps} ")
        } else {
            format!(" ASK · 0/{max_steps} ")
        };
        let badge_style = if auto { self.pill_auto } else { self.pill_ask };
        let mut out = String::from("\n");
        let _ = writeln!(
            out,
            "{}",
            self.hud_header_line(
                &self.paint(self.accent.bold(), &title_plain),
                width(&title_plain),
                &self.paint(badge_style, &badge_plain),
                width(&badge_plain),
            )
        );
        let inner = self.width.saturating_sub(4).max(16);
        let goal_w = inner.saturating_sub(3).max(12);
        for (idx, line) in wrap(&spans(goal.trim()), goal_w).iter().enumerate() {
            let (text, lw) = self.styled_as(line, self.bold);
            let prefix = if idx == 0 {
                format!(" {} ", self.paint(self.cyber.bold(), g.prompt))
            } else {
                "   ".to_owned()
            };
            out.push_str(&self.hud_box_row(&format!("{prefix}{text}"), lw + 3));
        }
        if !env_line.is_empty() {
            let trimmed = truncate(env_line, inner.saturating_sub(3));
            let lw = width(&trimmed);
            out.push_str(&self.hud_box_row(
                &format!(
                    " {} {}",
                    self.paint(self.accent, g.node),
                    self.dim(&trimmed)
                ),
                lw + 3,
            ));
        }
        out.push_str(&self.hud_bottom_closed());
        out
    }

    /// Top of a futuristic step card with step counter and safety badge.
    #[must_use]
    pub fn step_head(
        &self,
        step: usize,
        limit: Option<usize>,
        command: &str,
        reason: &str,
        blocked: bool,
    ) -> String {
        let g = &self.g;
        let label = match limit {
            Some(max) => format!(" {} STEP {step:02}/{max:02} ", g.arrow),
            None => format!(" {} STEP {step:02} ", g.arrow),
        };
        let (badge_plain, badge_style) = if blocked {
            (" BLOCKED ".to_owned(), self.pill_err)
        } else {
            (format!(" GUARD {} ", g.ok), self.pill_ok)
        };
        let mut out = String::from("\n");
        let _ = writeln!(
            out,
            "{}",
            self.hud_header_line(
                &self.paint(self.cyber.bold(), &label),
                width(&label),
                &self.paint(badge_style, &badge_plain),
                width(&badge_plain),
            )
        );
        let inner = self.width.saturating_sub(4).max(16);
        let cmd_clean = strip_ansi(command);
        let cmd_toks: Vec<Tok> = cmd_clean
            .split_whitespace()
            .enumerate()
            .map(|(i, w)| Tok {
                text: w.to_owned(),
                kind: Kind::Code,
                space: i > 0,
            })
            .collect();
        let cmd_lines = wrap(&cmd_toks, inner.saturating_sub(3).max(12));
        for (i, line) in cmd_lines.iter().enumerate() {
            let (text, lw) = self.styled_as(line, self.code.bold());
            let lead = if i == 0 {
                format!(" {} ", self.paint(self.accent.bold(), "$"))
            } else {
                "   ".to_owned()
            };
            out.push_str(&self.hud_box_row(&format!("{lead}{text}"), lw + 3));
        }
        if !reason.is_empty() {
            for line in wrap(&spans(reason), inner.saturating_sub(3).max(12)) {
                let (text, lw) = self.styled_as(&line, self.dim);
                out.push_str(&self.hud_box_row(&format!("   {text}"), lw + 3));
            }
        }
        out
    }

    /// Open-right divider before live command output in the same terminal.
    #[must_use]
    pub fn step_output_bar(&self) -> String {
        self.hud_divider_open("LIVE OUTPUT")
    }

    /// Open-right divider before the interactive approval action bar.
    #[must_use]
    pub fn step_action_bar(&self) -> String {
        self.hud_divider_open("APPROVAL")
    }

    /// Divider inside a step card when elevated sudo credentials are required.
    #[must_use]
    pub fn step_sudo_bar(&self) -> String {
        let g = &self.g;
        let left = " SUDO AUTH ";
        let badge = " ELEVATION ";
        let fill = self
            .width
            .saturating_sub(4 + width(left) + width(badge))
            .max(1);
        format!(
            "{}{}{}{}{}{}\n",
            self.paint(self.border, &format!("{}{}", g.lt, g.h)),
            self.paint(self.warn.bold(), left),
            self.paint(self.border, &self.rule(fill)),
            self.paint(self.pill_warn, badge),
            self.paint(self.border, g.h),
            self.paint(self.border, g.br),
        )
    }

    /// Footer after a command completes, showing status and elapsed duration.
    #[must_use]
    pub fn step_done(&self, status: i32, elapsed: std::time::Duration) -> String {
        let g = &self.g;
        let dur = Self::fmt_elapsed(elapsed);
        let (badge, style) = if status == 0 {
            (format!(" {} exit 0 · {dur} ", g.ok), self.pill_ok)
        } else {
            (format!(" {} exit {status} · {dur} ", g.fail), self.pill_err)
        };
        let fill = self.width.saturating_sub(width(&badge) + 2).max(4);
        format!(
            "{}{}{}\n",
            self.paint(self.border, &format!("{}{}", g.bl, g.h)),
            self.paint(style, &badge),
            self.paint(self.border, &self.rule(fill)),
        )
    }

    /// Footer for a skipped, aborted, or refused step.
    #[must_use]
    pub fn step_note(&self, failed: bool, note: &str) -> String {
        let g = &self.g;
        let mark = if failed { g.fail } else { g.skip };
        let style = if failed { self.err.bold() } else { self.dim };
        let label = format!(" {mark} {note} ");
        let fill = self.width.saturating_sub(width(&label) + 2).max(4);
        format!(
            "{}{}{}\n",
            self.paint(self.border, &format!("{}{}", g.bl, g.h)),
            self.paint(style, &label),
            self.paint(self.border, &self.rule(fill)),
        )
    }

    /// Renders the inline 2-mode selector (`Ask agent` vs `Agent auto`).
    /// Returns `(rendered_text, line_count)` with every line within `self.width`.
    #[must_use]
    pub fn mode_picker_frame(&self, prompt: &str, selected: usize) -> (String, usize) {
        let g = &self.g;
        let box_w = self.width.clamp(36, 76);
        let inner = box_w.saturating_sub(4).max(16);
        let border = |s: &str| self.paint(self.border, s);
        let mut lines: Vec<String> = Vec::new();

        let title_plain = format!(" {} XSH // AI ", g.diamond);
        let badge_plain = " MODE ";
        let fill = box_w
            .saturating_sub(4 + width(&title_plain) + width(badge_plain))
            .max(1);
        lines.push(format!(
            "{}{}{}{}{}{}",
            border(&format!("{}{}", g.tl, g.h)),
            self.paint(self.accent.bold(), &title_plain),
            border(&self.rule(fill)),
            self.paint(self.pill_ask, badge_plain),
            border(g.h),
            border(g.tr),
        ));

        let prompt_lines = wrap(&spans(prompt.trim()), inner.saturating_sub(3).max(12));
        for (i, tok_line) in prompt_lines.iter().take(2).enumerate() {
            let (text, lw) = self.styled_as(tok_line, self.bold);
            let prefix = if i == 0 {
                format!(" {} ", self.paint(self.cyber.bold(), g.prompt))
            } else {
                "   ".to_owned()
            };
            let pad = " ".repeat(inner.saturating_sub(lw + 3));
            lines.push(format!(
                "{} {prefix}{text}{pad} {}",
                border(g.v),
                border(g.v)
            ));
        }

        let div_plain = " SELECT MODE ";
        let div_fill = box_w.saturating_sub(width(div_plain) + 3).max(2);
        lines.push(format!(
            "{}{}{}{}",
            border(&format!("{}{}", g.lt, g.h)),
            self.paint(self.cyber, div_plain),
            border(&self.rule(div_fill)),
            border(g.rt),
        ));

        let choices = [
            ("[1] Ask agent", "Approve each command before it runs"),
            ("[2] Agent auto", "Autopilot · safety guard & sudo prompts"),
        ];
        for (idx, (name, desc)) in choices.iter().enumerate() {
            let active = idx == selected;
            let cursor = if active { g.arrow } else { " " };
            let pill = format!(" {name:<14} ");
            let pill_w = width(&pill);
            let desc_room = inner.saturating_sub(pill_w + 4);
            let desc_fit = if desc_room >= 6 {
                format!(" {}", truncate(desc, desc_room))
            } else {
                String::new()
            };
            let row_w = 3 + pill_w + width(&desc_fit);
            let pad = " ".repeat(inner.saturating_sub(row_w));
            let content = if active {
                format!(
                    " {} {}{}",
                    self.paint(self.cyber.bold(), cursor),
                    self.selected(&pill),
                    self.paint(self.text, &desc_fit)
                )
            } else {
                format!("   {}{}", self.dim(&pill), self.dim(&desc_fit))
            };
            lines.push(format!("{} {content}{pad} {}", border(g.v), border(g.v)));
        }

        let hint = if self.ascii {
            " up/down · 1/2 · Enter · Esc "
        } else {
            " ↑↓ move · 1/2 pick · Enter · Esc "
        };
        let hint_fit = truncate(hint, box_w.saturating_sub(4));
        let bot_fill = box_w.saturating_sub(width(&hint_fit) + 3).max(1);
        lines.push(format!(
            "{}{}{}{}",
            border(&format!("{}{}", g.bl, g.h)),
            self.dim(&hint_fit),
            border(&self.rule(bot_fill)),
            border(g.br),
        ));

        let count = lines.len();
        (lines.join("\n"), count)
    }

    /// Renders a single-line interactive approval bar (`Run / Skip / Auto / Abort`).
    #[must_use]
    pub fn action_bar_line(&self, selected: usize) -> String {
        let g = &self.g;
        let items = ["[Y] Run", "[N] Skip", "[F] Auto rest", "[Q] Abort"];
        let mut parts = Vec::with_capacity(items.len());
        for (i, label) in items.iter().enumerate() {
            if i == selected {
                parts.push(format!(
                    "{} {}",
                    self.paint(self.cyber.bold(), g.arrow),
                    self.selected(&format!(" {label} "))
                ));
            } else {
                parts.push(format!("  {}", self.dim(label)));
            }
        }
        format!(
            "{}  {}  {}",
            self.rail(),
            parts.join("  "),
            self.dim(if self.ascii {
                "(<-/-> Enter)"
            } else {
                "(←→ Enter)"
            })
        )
    }

    fn mascot(&self, who: &str) -> String {
        let (top, face, feet) = if self.g.h == "-" {
            (".---.", "|o_o|", "'---'")
        } else {
            ("╭───╮", "│•‿•│", "╰┬─┬╯")
        };
        let a = |s: &str| self.paint(self.accent, s);
        format!(
            "    \\   {}\n     \\  {}  {}\n        {}\n",
            a(top),
            a(face),
            self.bold(who),
            a(feet)
        )
    }

    /// Shown under `LIVE OUTPUT` when the command printed nothing.
    #[must_use]
    pub fn card_no_output(&self) -> String {
        format!("{}  {}\n", self.rail(), self.dim("(no output)"))
    }

    /// `text` (Markdown) rendered for the terminal, ending in a newline.
    #[must_use]
    pub fn answer(&self, text: &str) -> String {
        let mut out = String::new();
        for (line, _) in markdown(text, self.width, self) {
            let _ = writeln!(out, "{line}");
        }
        out
    }

    /// A suggested command and its one-line explanation.
    #[must_use]
    pub fn suggestion(&self, command: &str, note: &str) -> String {
        let mut out = format!(
            "  {} {}\n",
            self.paint(self.accent.bold(), "$"),
            self.paint(self.code.bold(), command)
        );
        if !note.is_empty() {
            for line in wrap(&spans(note), self.width.saturating_sub(4).max(16)) {
                let (text, _) = self.styled_as(&line, self.dim);
                let _ = writeln!(out, "  {text}");
            }
        }
        out
    }

    /// The short note the model writes with a command.
    #[must_use]
    pub fn said(&self, text: &str) -> String {
        let mut out = String::new();
        let rail = self.rail();
        let icon = self.paint(self.accent.bold(), self.g.diamond);
        for (idx, (line, _)) in markdown(text, self.width.saturating_sub(5).max(16), self)
            .into_iter()
            .enumerate()
        {
            if idx == 0 {
                let _ = writeln!(out, "{rail}  {icon} {line}");
            } else {
                let _ = writeln!(out, "{rail}    {line}");
            }
        }
        out
    }

    // ------------------------------------------------------------ inline

    fn styled(&self, tokens: &[Tok]) -> Out {
        let mut s = String::new();
        let mut w = 0;
        for t in tokens {
            if t.space {
                s.push(' ');
                w += 1;
            }
            let style = match t.kind {
                Kind::Plain => self.text,
                Kind::Bold => self.bold,
                Kind::Italic => self.italic,
                Kind::Code => self.code,
            };
            s.push_str(&self.paint(style, &t.text));
            w += width(&t.text);
        }
        (s, w)
    }

    fn styled_as(&self, tokens: &[Tok], style: Style) -> Out {
        let mut plain = String::new();
        let mut w = 0;
        for t in tokens {
            if t.space {
                plain.push(' ');
                w += 1;
            }
            plain.push_str(&t.text);
            w += width(&t.text);
        }
        (self.paint(style, &plain), w)
    }
}

/// One agent step, for the table at the end of the run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepLog {
    /// The command.
    pub command: String,
    /// `ok (exit 0)`, `failed (exit 1)`, `refused`, `skipped`, or `stopped`.
    pub result: String,
    /// The last line of its output, if any.
    pub output: String,
}

impl StepLog {
    /// The last non-empty line of `stdout`, or of `stderr` when stdout has none.
    #[must_use]
    pub fn last_line(stdout: &str, stderr: &str) -> String {
        [stdout, stderr]
            .iter()
            .find_map(|s| {
                s.lines()
                    .rev()
                    .map(strip_ansi)
                    .find(|l| !l.trim().is_empty())
            })
            .map(|l| l.trim().to_owned())
            .unwrap_or_default()
    }
}

/// `text` as a table cell shown literally: in a code span (so `*` is not
/// italics), with `|` escaped.
fn code_cell(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = text.replace('|', "\\|");
    if text.contains('`') {
        text
    } else {
        format!("`{text}`")
    }
}

fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = width(c.encode_utf8(&mut [0; 4]));
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Removes ANSI escape sequences, so command output cannot change the colors
/// of the card or move the cursor.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek().copied() {
                Some('[') => {
                    it.next();
                    for c in it.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(c) = it.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && it.peek() == Some(&'\\') {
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
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------- inline Markdown

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Bold,
    Italic,
    Code,
}

/// A word with its style, and whether a space comes before it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tok {
    text: String,
    kind: Kind,
    space: bool,
}

/// Splits `text` into styled words: `code`, **bold**, *italic*. Unclosed
/// markers stay as literal text.
fn spans(text: &str) -> Vec<Tok> {
    let chars: Vec<char> = text.chars().collect();
    let mut runs: Vec<(String, Kind)> = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    let find = |from: usize, pat: &[char]| -> Option<usize> {
        (from..chars.len().saturating_sub(pat.len() - 1)).find(|&j| chars[j..j + pat.len()] == *pat)
    };
    while i < chars.len() {
        let c = chars[i];
        let (pat, kind): (&[char], Kind) = match c {
            '`' => (&['`'], Kind::Code),
            '*' if chars.get(i + 1) == Some(&'*') => (&['*', '*'], Kind::Bold),
            '*' if chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) => (&['*'], Kind::Italic),
            _ => {
                plain.push(c);
                i += 1;
                continue;
            }
        };
        let start = i + pat.len();
        if let Some(end) = find(start, pat).filter(|&end| end > start) {
            if !plain.is_empty() {
                runs.push((std::mem::take(&mut plain), Kind::Plain));
            }
            runs.push((chars[start..end].iter().collect(), kind));
            i = end + pat.len();
        } else {
            plain.extend(&chars[i..start]);
            i = start;
        }
    }
    if !plain.is_empty() {
        runs.push((plain, Kind::Plain));
    }
    // Words keep their run's style; a space is kept only where the text had one.
    let mut toks: Vec<Tok> = Vec::new();
    let mut space = false;
    for (text, kind) in runs {
        let mut word = String::new();
        for c in text.chars() {
            if c.is_whitespace() {
                if !word.is_empty() {
                    toks.push(Tok {
                        text: std::mem::take(&mut word),
                        kind,
                        space,
                    });
                }
                space = true;
            } else {
                word.push(c);
            }
        }
        if !word.is_empty() {
            toks.push(Tok {
                text: word,
                kind,
                space,
            });
            space = false;
        }
    }
    if let Some(first) = toks.first_mut() {
        first.space = false;
    }
    toks
}

/// Wraps styled words into lines of at most `max` columns. Words longer than
/// a line are cut.
fn wrap(toks: &[Tok], max: usize) -> Vec<Vec<Tok>> {
    let max = max.max(1);
    let mut lines: Vec<Vec<Tok>> = Vec::new();
    let mut line: Vec<Tok> = Vec::new();
    let mut w = 0;
    for t in toks {
        let mut t = t.clone();
        loop {
            let tw = width(&t.text);
            let gap = usize::from(t.space && !line.is_empty());
            if w + gap + tw <= max {
                t.space = gap == 1;
                w += gap + tw;
                line.push(t);
                break;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                w = 0;
                t.space = false;
                continue;
            }
            // The word alone is too long: cut it.
            let text = std::mem::take(&mut t.text);
            let mut head = String::new();
            let mut hw = 0;
            let mut rest = text.chars();
            let mut tail = None;
            for c in rest.by_ref() {
                let cw = width(c.encode_utf8(&mut [0; 4]));
                if hw + cw > max && !head.is_empty() {
                    let mut more = String::from(c);
                    more.extend(rest.by_ref());
                    tail = Some(more);
                    break;
                }
                head.push(c);
                hw += cw;
            }
            let Some(more) = tail else {
                line.push(Tok {
                    text: head,
                    kind: t.kind,
                    space: false,
                });
                w = hw;
                break;
            };
            lines.push(vec![Tok {
                text: head,
                kind: t.kind,
                space: false,
            }]);
            t.text = more;
            t.space = false;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

// ---------------------------------------------------------------- block Markdown

fn is_table_sep(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.contains('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// The cells of a table row. `\|` is a literal `|` inside a cell.
fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = match t.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => t,
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = t.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('|') => cur.push('|'),
                Some(other) => {
                    cur.push('\\');
                    cur.push(other);
                }
                None => cur.push('\\'),
            },
            '|' => out.push(std::mem::take(&mut cur).trim().to_owned()),
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_owned());
    out
}

fn list_item(line: &str) -> Option<(usize, String, &str)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(m) {
            return Some((indent, String::new(), rest));
        }
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits < 4 {
        let rest = &t[digits..];
        if let Some(body) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((indent, format!("{}.", &t[..digits]), body));
        }
    }
    None
}

/// Renders the fenced code block that starts at `lines[start]` and returns
/// the index of the line after it.
fn code_block(lines: &[&str], start: usize, max: usize, pal: &Pal, out: &mut Vec<Out>) -> usize {
    let fence = &lines[start].trim()[..3];
    let bar = pal.paint(pal.border, pal.g.v);
    let mut i = start + 1;
    while i < lines.len() && !lines[i].trim().starts_with(fence) {
        let code = truncate(&strip_ansi(lines[i]), max.saturating_sub(2));
        let w = width(&code) + 2;
        out.push((format!("{bar} {}", pal.paint(pal.code, &code)), w));
        i += 1;
    }
    i + 1
}

/// Renders Markdown `text` into styled lines at most `max` columns wide.
#[must_use]
pub fn markdown(text: &str, max: usize, pal: &Pal) -> Vec<Out> {
    let max = max.max(16);
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<Out> = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let flush = |para: &mut Vec<&str>, out: &mut Vec<Out>| {
        if para.is_empty() {
            return;
        }
        let joined = para.join(" ");
        para.clear();
        out.extend(wrap(&spans(&joined), max).iter().map(|l| pal.styled(l)));
    };
    let blank = |out: &mut Vec<Out>| {
        if out.last().is_some_and(|(_, w)| *w > 0) {
            out.push((String::new(), 0));
        }
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        // Code block.
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush(&mut para, &mut out);
            i = code_block(&lines, i, max, pal, &mut out);
            continue;
        }
        // Table: a header row, then a separator row.
        if trimmed.starts_with('|') && lines.get(i + 1).is_some_and(|next| is_table_sep(next)) {
            flush(&mut para, &mut out);
            let head = cells(line);
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() && lines[i].trim().starts_with('|') {
                rows.push(cells(lines[i]));
                i += 1;
            }
            out.extend(table(&head, &rows, max, pal));
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut para, &mut out);
            blank(&mut out);
        } else if trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ') {
            flush(&mut para, &mut out);
            let heading = trimmed.trim_start_matches('#').trim();
            for words in wrap(&spans(heading), max) {
                out.push(pal.styled_as(&words, pal.accent.bold()));
            }
        } else if matches!(trimmed, "---" | "***" | "___") {
            flush(&mut para, &mut out);
            out.push((pal.paint(pal.border, &pal.rule(max.min(40))), max.min(40)));
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            flush(&mut para, &mut out);
            let bar = pal.paint(pal.border, pal.g.v);
            for words in wrap(&spans(quote.trim()), max.saturating_sub(2)) {
                let (text, cols) = pal.styled_as(&words, pal.dim);
                out.push((format!("{bar} {text}"), cols + 2));
            }
        } else if let Some((indent, num, body)) = list_item(line) {
            flush(&mut para, &mut out);
            let marker = if num.is_empty() {
                pal.g.bullet.to_owned()
            } else {
                num
            };
            let lead = " ".repeat(indent.min(8));
            let mw = width(&lead) + width(&marker) + 1;
            for (n, words) in wrap(&spans(body), max.saturating_sub(mw))
                .iter()
                .enumerate()
            {
                let (text, cols) = pal.styled(words);
                let prefix = if n == 0 {
                    format!("{lead}{} ", pal.paint(pal.accent, &marker))
                } else {
                    " ".repeat(mw)
                };
                out.push((format!("{prefix}{text}"), cols + mw));
            }
        } else {
            para.push(trimmed);
        }
        i += 1;
    }
    flush(&mut para, &mut out);
    while out.last().is_some_and(|(_, w)| *w == 0) {
        out.pop();
    }
    out
}

/// A pipe table drawn with box characters, with its columns shrunk and the
/// cells wrapped to fit `max` columns.
fn table(head: &[String], rows: &[Vec<String>], max: usize, pal: &Pal) -> Vec<Out> {
    let n = head
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);
    let cell = |r: &[String], c: usize| r.get(c).map_or_else(Vec::new, |s| spans(s));
    let natural = |toks: &[Tok]| pal.styled(toks).1;
    let mut widths: Vec<usize> = (0..n)
        .map(|c| {
            std::iter::once(head)
                .chain(rows.iter().map(Vec::as_slice))
                .map(|r| natural(&cell(r, c)))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let room = max.saturating_sub(3 * n + 1).max(n * 3);
    while widths.iter().sum::<usize>() > room {
        let Some((idx, _)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if widths[idx] <= 3 {
            break;
        }
        widths[idx] -= 1;
    }
    let g = &pal.g;
    let total = widths.iter().sum::<usize>() + 3 * n + 1;
    let border = |l: &str, m: &str, r: &str| {
        let mid: Vec<String> = widths.iter().map(|w| pal.rule(w + 2)).collect();
        (
            pal.paint(pal.border, &format!("{l}{}{r}", mid.join(m))),
            total,
        )
    };
    let row_lines = |r: &[String], header: bool| -> Vec<Out> {
        let wrapped: Vec<Vec<Vec<Tok>>> = (0..n).map(|c| wrap(&cell(r, c), widths[c])).collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        let bar = pal.paint(pal.border, g.v);
        (0..height)
            .map(|k| {
                let mut s = bar.clone();
                for (c, col) in wrapped.iter().enumerate() {
                    let (text, w) = col.get(k).map_or((String::new(), 0), |l| {
                        if header {
                            pal.styled_as(l, pal.cyber.bold())
                        } else {
                            pal.styled(l)
                        }
                    });
                    let pad = " ".repeat(widths[c].saturating_sub(w));
                    let _ = write!(s, " {text}{pad} {bar}");
                }
                (s, total)
            })
            .collect()
    };
    let mut out = vec![border(g.tl, g.tt, g.tr)];
    out.extend(row_lines(head, true));
    out.push(border(g.lt, g.cross, g.rt));
    for r in rows {
        out.extend(row_lines(r, false));
    }
    out.push(border(g.bl, g.bt, g.br));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(text: &str, w: usize) -> Vec<String> {
        markdown(text, w, &Pal::plain(false, 80))
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    #[test]
    fn widths_match_text() {
        let pal = Pal::plain(false, 80);
        for (s, w) in markdown(
            "# Title\n\n- **one** `two`\n1. three\n\n| a | b |\n|---|---|\n| x | yy |",
            40,
            &pal,
        ) {
            assert_eq!(width(&s), w, "{s:?}");
        }
    }

    #[test]
    fn inline_markers() {
        assert_eq!(
            render("use `ls -la` **now** and *maybe*", 80),
            ["use ls -la now and maybe"]
        );
        assert_eq!(render("2 * 3 and a ** b", 80), ["2 * 3 and a ** b"]);
        assert_eq!(render("unclosed `tick", 80), ["unclosed `tick"]);
    }

    #[test]
    fn lists_and_wrapping() {
        let out = render("- alpha beta gamma delta\n2. second", 16);
        assert_eq!(out, ["• alpha beta", "  gamma delta", "2. second"]);
    }

    #[test]
    fn tables_get_boxes_and_fit() {
        let out = render(
            "| Router | OpenRouter |\n|:--|--:|\n| TP-Link Archer | no |",
            80,
        );
        assert_eq!(
            out,
            [
                "╭────────────────┬────────────╮",
                "│ Router         │ OpenRouter │",
                "├────────────────┼────────────┤",
                "│ TP-Link Archer │ no         │",
                "╰────────────────┴────────────╯",
            ]
        );
        let narrow = render(
            "| a | b |\n|---|---|\n| one two three four five | six |",
            20,
        );
        assert!(narrow.iter().all(|l| width(l) <= 20), "{narrow:?}");
        assert!(narrow.len() > 5, "long cells wrap onto more lines");
    }

    #[test]
    fn code_blocks_keep_lines() {
        let out = render("run:\n```sh\nls  -la\n```\ndone", 40);
        assert_eq!(out, ["run:", "│ ls  -la", "done"]);
    }

    #[test]
    fn bubble_and_hud_cards() {
        let pal = Pal::plain(true, 56);
        let b = pal.bubble("hello **there**", "xsh");
        assert!(
            b.starts_with("+--------------+\n| hello there  |\n+--------------+\n"),
            "{b}"
        );
        assert!(b.contains("|o_o|  xsh\n"));
        assert!(
            pal.step_done(0, std::time::Duration::from_millis(140))
                .starts_with("+- ok exit 0 · 0.14s ")
        );
        assert!(
            pal.step_done(2, std::time::Duration::from_millis(50))
                .starts_with("+- x exit 2 · 0.05s ")
        );
        assert!(pal.step_note(false, "skipped").starts_with("+- - skipped "));
        assert!(pal.step_note(true, "aborted").starts_with("+- x aborted "));
        assert_eq!(strip_ansi("\x1b[1mbold\x1b[0m\tx"), "bold    x");
        assert_eq!(
            strip_ansi("\x1b]0;evil title\x07ok\x1b]8;;https://x\x1b\\link"),
            "oklink"
        );
    }

    #[test]
    fn banner_step_cards_and_mode_picker_align_cleanly() {
        let pal = Pal::plain(false, 68);
        let banner = pal.agent_banner(
            "check my router",
            false,
            10,
            "~/code · ollama/test · guard: rules",
        );
        assert!(banner.contains("XSH // AGENT"), "{banner}");
        assert!(banner.contains("ASK · 0/10"), "{banner}");
        assert!(banner.contains("check my router"), "{banner}");
        for line in banner.trim().lines() {
            assert_eq!(width(line), 68, "banner width mismatch: {line:?}");
        }

        let head = pal.step_head(
            1,
            Some(10),
            "route -n get default",
            "find the gateway",
            false,
        );
        assert!(head.contains("STEP 01/10"), "{head}");
        assert!(head.contains("GUARD ✓"), "{head}");
        assert!(head.contains("$ route -n get default"), "{head}");
        assert!(head.contains("find the gateway"), "{head}");
        for line in head.trim().lines() {
            assert_eq!(width(line), 68, "step_head width mismatch: {line:?}");
        }
        assert!(pal.step_output_bar().contains("LIVE OUTPUT"));
        assert!(pal.step_action_bar().contains("APPROVAL"));
        let sudo_bar = pal.step_sudo_bar();
        assert!(sudo_bar.contains("SUDO AUTH") && sudo_bar.contains("ELEVATION"));
        assert_eq!(
            width(sudo_bar.trim()),
            68,
            "sudo_bar width mismatch: {sudo_bar:?}"
        );
        assert_eq!(pal.card_no_output(), "┃  (no output)\n");

        let (picker, rows) = pal.mode_picker_frame("find large files", 1);
        assert_eq!(picker.lines().count(), rows);
        assert!(picker.contains("[1] Ask agent"), "{picker}");
        assert!(picker.contains("[2] Agent auto"), "{picker}");
        let expected_w = width(picker.lines().next().unwrap_or_default());
        for line in picker.lines() {
            assert_eq!(width(line), expected_w, "picker width mismatch: {line:?}");
        }

        let bar = pal.action_bar_line(0);
        assert!(
            bar.contains("[Y] Run") && bar.contains("[F] Auto rest"),
            "{bar}"
        );
    }

    #[test]
    fn agent_report_has_question_answer_and_steps() {
        let pal = Pal::plain(false, 100);
        let steps = [
            StepLog {
                command: "route -n get default | grep gateway".into(),
                result: "ok (exit 0)".into(),
                output: StepLog::last_line("route to: default\ngateway: 192.168.0.1\n\n", ""),
            },
            StepLog {
                command: "ls *.txt".into(),
                result: "skipped".into(),
                output: String::new(),
            },
        ];
        let r = pal.agent_report("which router?", "**TP-Link**", &steps, None, true);
        let lines: Vec<&str> = r.lines().collect();
        assert!(lines[0].contains("XSH AGENT // COMPLETE"), "{r}");
        assert!(lines[0].contains("2 step(s)"), "{r}");
        assert_eq!(lines[1].trim_matches(['│', ' ']), "Question");
        assert!(r.contains("│ which router?"), "{r}");
        assert!(r.contains("│ TP-Link"), "{r}");
        assert!(r.contains("Execution"), "{r}");
        assert!(
            r.contains(
                "│ 1 │ route -n get default | grep gateway │ ok (exit 0) │ gateway: 192.168.0.1 │"
            ),
            "the pipe in the command stays in one cell: {r}"
        );
        assert!(r.contains("│ 2 │ ls *.txt"), "globs are not italics: {r}");
        assert_eq!(cells(r"| a \| b | c |"), ["a | b", "c"]);
    }

    #[test]
    fn dedicated_ai_palette_distinguishes_dark_light_and_plain() -> anyhow::Result<()> {
        let dark = Theme::builtin("neon")?;
        let dark_pal = Pal::new(&dark, false, true, 72);
        let dark_ans = dark_pal.answer("Hello world");
        // Dark AI prose uses cool ice-white (#e2ecff = 226;236;255), distinct from shell neon green.
        assert!(dark_ans.contains("38;2;226;236;255"), "{dark_ans:?}");
        assert!(!dark_ans.contains("38;2;20;255;177"), "{dark_ans:?}");
        let dark_banner = dark_pal.agent_banner("scan", true, 50, "~/code");
        // Electric violet accent (#c084fc = 192;132;252) and cyan auto pill (#38d9ff = 56;217;255).
        assert!(dark_banner.contains("38;2;192;132;252"), "{dark_banner:?}");
        assert!(dark_banner.contains("48;2;56;217;255"), "{dark_banner:?}");

        let light = Theme::builtin("solarized-light")?;
        let light_pal = Pal::new(&light, false, true, 72);
        let light_ans = light_pal.answer("Hello world");
        assert!(light_ans.contains("38;2;30;41;59"), "{light_ans:?}");

        let mono = Theme::builtin("mono")?;
        let mono_pal = Pal::new(&mono, false, true, 72);
        assert!(!mono_pal.answer("Hello world").contains('\x1b'));
        Ok(())
    }
}
