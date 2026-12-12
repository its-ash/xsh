//! Terminal formatting for AI answers, agent HUD cards, diffs, and Markdown.
//!
//! - [`markdown`] renders headings, lists, quotes, fenced code blocks with
//!   language tags and soft wrapping, `inline code`, **bold** (`**`/`__`),
//!   *italic* (`*`/`_`), ~~strikethrough~~, `[links](url)` (OSC 8 when colored),
//!   and pipe tables with column alignment (`:--`, `--:`, `:-:`).
//! - [`Pal::bubble`] puts an answer in a speech bubble said by the xsh mascot.
//! - [`Pal::step_head`] and friends draw agent steps, diffs, and confirmation bars.
//!
//! With the `mono` theme, `NO_COLOR`, or non-terminal output there are no ANSI
//! color escapes. In screen-reader mode only ASCII characters are used.

use std::fmt::Write as _;
use std::io::IsTerminal as _;

use nu_ansi_term::{Color, Style};
use ratatui::style::Color as Ui;
use rushy_ai::TokenUsage;
use rushy_tui::Theme;

/// The widest a block of AI text gets, even on a wide terminal.
const MAX_WIDTH: usize = 100;

/// Maximum diff body lines shown inside [`Pal::diff_card`] before truncating.
#[cfg(test)]
const MAX_DIFF_LINES: usize = 20;

/// Display width of plain text (wide characters count as two columns).
fn width(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

fn perceived_luma(r: u8, g: u8, b: u8) -> f32 {
    0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
}

/// Whether `bg` is a light terminal background (high perceived luminance).
fn is_light_bg(bg: Ui) -> bool {
    match bg {
        Ui::White | Ui::Gray => true,
        Ui::Rgb(r, g, b) => perceived_luma(r, g, b) > 140.0,
        _ => false,
    }
}

fn rel_luminance(r: u8, g: u8, b: u8) -> f32 {
    let chan = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
}

fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let l1 = rel_luminance(a.0, a.1, a.2);
    let l2 = rel_luminance(b.0, b.1, b.2);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0.0..=255.0 before rounding to u8"
)]
fn blend_u8(a: u8, b: u8, t: f32) -> u8 {
    let v = f32::from(a) * t + f32::from(b) * (1.0 - t);
    v.round().clamp(0.0, 255.0) as u8
}

fn to_nu(c: Ui) -> Option<Color> {
    Some(match c {
        Ui::Reset => return None,
        Ui::Black => Color::Black,
        Ui::Red => Color::Red,
        Ui::Green => Color::Green,
        Ui::Yellow => Color::Yellow,
        Ui::Blue => Color::Blue,
        Ui::Magenta => Color::Magenta,
        Ui::Cyan => Color::Cyan,
        Ui::Gray => Color::LightGray,
        Ui::DarkGray => Color::DarkGray,
        Ui::LightRed => Color::LightRed,
        Ui::LightGreen => Color::LightGreen,
        Ui::LightYellow => Color::LightYellow,
        Ui::LightBlue => Color::LightBlue,
        Ui::LightMagenta => Color::LightMagenta,
        Ui::LightCyan => Color::LightCyan,
        Ui::White => Color::White,
        Ui::Rgb(r, g, b) => Color::Rgb(r, g, b),
        Ui::Indexed(i) => Color::Fixed(i),
    })
}

fn rgb_of(c: Ui) -> Option<(u8, u8, u8)> {
    match c {
        Ui::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

fn nu_rgb(c: Color) -> Option<(u8, u8, u8)> {
    match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

fn blend_color(fg: Color, bg: Ui, weight: f32, fallback: Color) -> Color {
    match (nu_rgb(fg), rgb_of(bg)) {
        (Some((fr, fg_, fb)), Some((br, bg_, bb))) => Color::Rgb(
            blend_u8(fr, br, weight),
            blend_u8(fg_, bg_, weight),
            blend_u8(fb, bb, weight),
        ),
        _ => fallback,
    }
}

fn pill_fg(bg: Color, light: bool) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            if perceived_luma(r, g, b) > 145.0 {
                Color::Rgb(0x0b, 0x0e, 0x14)
            } else {
                Color::Rgb(0xff, 0xff, 0xff)
            }
        }
        Color::Yellow | Color::LightYellow | Color::White | Color::LightGray | Color::LightCyan => {
            Color::Rgb(0x0b, 0x0e, 0x14)
        }
        _ if light => Color::Rgb(0xff, 0xff, 0xff),
        _ => Color::Rgb(0x0b, 0x0e, 0x14),
    }
}

fn pick_warn(theme: &Theme, light: bool) -> Color {
    if let Some(&c) = theme.ansi.get(3)
        && let Some(nu) = to_nu(c)
    {
        let ok = match (rgb_of(c), rgb_of(theme.background)) {
            (Some(a), Some(b)) => contrast_ratio(a, b) >= 2.8,
            _ => !light || !matches!(c, Ui::Yellow | Ui::LightYellow),
        };
        if ok {
            return nu;
        }
    }
    if light {
        Color::Rgb(0xb4, 0x53, 0x09)
    } else {
        Color::Rgb(0xfb, 0xbf, 0x24)
    }
}

fn pick_secondary(theme: &Theme, accent: Color, light: bool) -> Color {
    for candidate in [
        Some(theme.prompt_path),
        theme.ansi.get(6).copied(),
        theme.ansi.get(5).copied(),
        Some(theme.prompt_user),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(nu) = to_nu(candidate)
            && nu != accent
        {
            let legible = match (rgb_of(candidate), rgb_of(theme.background)) {
                (Some(a), Some(b)) => contrast_ratio(a, b) >= 2.8,
                _ => true,
            };
            if legible {
                return nu;
            }
        }
    }
    if light {
        Color::Rgb(0x0e, 0x74, 0x90)
    } else {
        Color::Rgb(0x38, 0xd9, 0xff)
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
    warn: &'static str,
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
    warn: "⚠",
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
    warn: "!",
    diamond: "*",
    arrow: ">",
    prompt: ">",
    skip: "-",
    node: "@",
};

/// Colors and glyphs for AI output, derived from the active [`Theme`].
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
    strike: Style,
    link: Style,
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
            strike: Style::new(),
            link: Style::new(),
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

    /// Theme-aware AI palette derived from `theme`.
    /// `color` is false when output is not a terminal or `NO_COLOR` is set.
    #[must_use]
    pub fn new(theme: &Theme, ascii: bool, color: bool, width: usize) -> Self {
        let mut p = Self::plain(ascii, width);
        if color && !theme.plain {
            p.color = true;
            let light = is_light_bg(theme.background);
            let accent = to_nu(theme.accent).unwrap_or(if light {
                Color::Rgb(0x6d, 0x28, 0xd9)
            } else {
                Color::Rgb(0xc0, 0x84, 0xfc)
            });
            let cyber = pick_secondary(theme, accent, light);
            let ok = to_nu(theme.success).unwrap_or(if light {
                Color::Rgb(0x04, 0x78, 0x57)
            } else {
                Color::Rgb(0x34, 0xd3, 0x99)
            });
            let err = to_nu(theme.error).unwrap_or(if light {
                Color::Rgb(0xbe, 0x12, 0x3c)
            } else {
                Color::Rgb(0xff, 0x4d, 0x6d)
            });
            let warn = pick_warn(theme, light);
            let text = to_nu(theme.foreground).unwrap_or(if light {
                Color::Rgb(0x1e, 0x29, 0x3b)
            } else {
                Color::Rgb(0xe2, 0xec, 0xff)
            });
            let border = blend_color(
                accent,
                theme.background,
                if light { 0.65 } else { 0.58 },
                if light {
                    Color::Rgb(0x81, 0x8c, 0xf8)
                } else {
                    Color::Rgb(0x6d, 0x5c, 0xae)
                },
            );
            let dim = blend_color(
                text,
                theme.background,
                if light { 0.68 } else { 0.60 },
                if light {
                    Color::Rgb(0x64, 0x74, 0x8b)
                } else {
                    Color::Rgb(0x88, 0x92, 0xb0)
                },
            );

            p.accent = Style::new().fg(accent);
            p.cyber = Style::new().fg(cyber);
            p.border = Style::new().fg(border);
            p.text = Style::new().fg(text);
            p.bold = Style::new().fg(text).bold();
            p.italic = Style::new().fg(cyber).italic();
            p.strike = Style::new().fg(dim).strikethrough();
            p.link = Style::new().fg(accent).underline();
            p.ok = Style::new().fg(ok);
            p.warn = Style::new().fg(warn);
            p.err = Style::new().fg(err);
            p.dim = Style::new().fg(dim);
            p.code = Style::new().fg(cyber);
            p.pill_auto = Style::new().fg(pill_fg(cyber, light)).on(cyber).bold();
            p.pill_ask = Style::new().fg(pill_fg(accent, light)).on(accent).bold();
            p.pill_ok = Style::new().fg(pill_fg(ok, light)).on(ok).bold();
            p.pill_err = Style::new().fg(pill_fg(err, light)).on(err).bold();
            p.pill_warn = Style::new().fg(pill_fg(warn, light)).on(warn).bold();
            p.selected = Style::new().fg(pill_fg(accent, light)).on(accent).bold();
        }
        p
    }

    /// Whether ASCII / screen-reader mode is enabled.
    #[must_use]
    pub const fn is_ascii(&self) -> bool {
        self.ascii
    }

    /// The palette for the current process: the app's theme and settings,
    /// using `stderr().is_terminal()` so piping stdout keeps stderr HUD color.
    #[must_use]
    pub fn for_app(app: &crate::app::App) -> Self {
        let tty = std::io::stderr().is_terminal();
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

    /// Primary theme accent, bold.
    #[must_use]
    pub fn accent_bold(&self, text: &str) -> String {
        self.paint(self.accent.bold(), text)
    }

    /// Dimmed text, for status lines such as "thinking".
    #[must_use]
    pub fn dim(&self, text: &str) -> String {
        self.paint(self.dim, text)
    }

    /// Secondary-accented text for HUD telemetry, headers, and spinners.
    #[must_use]
    pub fn cyber(&self, text: &str) -> String {
        self.paint(self.cyber, text)
    }

    /// Bold secondary-accented text.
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

    /// Formats a token count compactly (e.g. `340`, `1.2k`, `1.5M`).
    #[must_use]
    pub fn fmt_tokens(n: u64) -> String {
        if n < 1_000 {
            n.to_string()
        } else if n < 1_000_000 {
            let tenths = (n + 50) / 100;
            format!("{}.{}k", tenths / 10, tenths % 10)
        } else {
            let tenths = (n + 50_000) / 100_000;
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    }

    /// Formats a compact token usage summary such as `1.2k in · 340 out`.
    #[must_use]
    pub fn fmt_usage(usage: &TokenUsage) -> String {
        format!(
            "{} in · {} out",
            Self::fmt_tokens(usage.input_tokens),
            Self::fmt_tokens(usage.output_tokens)
        )
    }

    /// Styled one-line token usage summary (empty if `usage` is empty).
    #[must_use]
    pub fn usage_line(&self, usage: &TokenUsage) -> String {
        if usage.is_empty() {
            return String::new();
        }
        format!(
            "{}  {} {}\n",
            self.rail(),
            self.dim("tokens:"),
            self.cyber(&Self::fmt_usage(usage))
        )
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

    // ------------------------------------------------------------ bubble & reports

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
        self.agent_report_with_usage(question, answer, steps, elapsed, completed, None)
    }

    /// Like [`Pal::agent_report`], additionally displaying token usage when provided.
    #[must_use]
    pub fn agent_report_with_usage(
        &self,
        question: &str,
        answer: &str,
        steps: &[StepLog],
        elapsed: Option<std::time::Duration>,
        completed: bool,
        usage: Option<&TokenUsage>,
    ) -> String {
        let md = build_report_markdown(question, answer, steps);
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
        let usage_tag = usage
            .filter(|u| !u.is_empty())
            .map(|u| format!(" {} ", Self::fmt_usage(u)));
        let min_w = (width(&title_plain) + width(&meta_plain) + 1)
            .max(usage_tag.as_deref().map_or(0, |t| width(t) + 2));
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
        if let Some(tag) = usage_tag {
            let bot_fill = (w + 1).saturating_sub(width(&tag)).max(1);
            let _ = writeln!(
                out,
                "{}{}{}{}",
                border(&format!("{}{}", g.bl, g.h)),
                self.dim(&tag),
                border(&self.rule(bot_fill)),
                border(g.br),
            );
        } else {
            let _ = writeln!(
                out,
                "{}{}{}",
                border(g.bl),
                border(&self.rule(w + 2)),
                border(g.br)
            );
        }
        out
    }

    // ------------------------------------------------------------ suggest / warnings / diff

    /// Styled safety-refusal banner card for `ai suggest` / `ai fix`.
    #[must_use]
    pub fn refused(&self, reason: &str) -> String {
        let g = &self.g;
        let left_plain = format!(" {} REFUSED ", g.fail);
        let badge_plain = " BLOCKED ";
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}",
            self.hud_header_line(
                &self.paint(self.err.bold(), &left_plain),
                width(&left_plain),
                &self.paint(self.pill_err, badge_plain),
                width(badge_plain),
            )
        );
        let inner = self.width.saturating_sub(4).max(16);
        for line in wrap(
            &spans_with_mode(reason.trim(), self.color),
            inner.saturating_sub(2).max(12),
        ) {
            let (text, lw) = self.styled_as(&line, self.text);
            out.push_str(&self.hud_box_row(&format!(" {text}"), lw + 1));
        }
        out.push_str(&self.hud_bottom_closed());
        out
    }

    /// Styled warning banner card (for safety warnings or cautions).
    #[must_use]
    pub fn warning_banner(&self, msg: &str) -> String {
        let g = &self.g;
        let left_plain = format!(" {} WARNING ", g.warn);
        let badge_plain = " CAUTION ";
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}",
            self.hud_header_line(
                &self.paint(self.warn.bold(), &left_plain),
                width(&left_plain),
                &self.paint(self.pill_warn, badge_plain),
                width(badge_plain),
            )
        );
        let inner = self.width.saturating_sub(4).max(16);
        for line in wrap(
            &spans_with_mode(msg.trim(), self.color),
            inner.saturating_sub(2).max(12),
        ) {
            let (text, lw) = self.styled_as(&line, self.text);
            out.push_str(&self.hud_box_row(&format!(" {text}"), lw + 1));
        }
        out.push_str(&self.hud_bottom_closed());
        out
    }

    /// Single-line styled confirmation pill bar for `ai suggest` / `ai fix`
    /// with the default choice highlighted.
    #[must_use]
    pub fn confirm_bar(&self, allow_insert: bool) -> String {
        let default_sel = usize::from(!allow_insert);
        self.confirm_bar_line(allow_insert, default_sel)
    }

    /// Single-line interactive confirmation pill bar (`Insert / Run / Cancel`
    /// or `Run / Cancel`), clamped to `self.width`.
    #[must_use]
    pub fn confirm_bar_line(&self, allow_insert: bool, selected: usize) -> String {
        if allow_insert {
            self.render_pill_bar(
                &["[I] Insert", "[R] Run", "[C] Cancel"],
                &["[I]Ins", "[R]Run", "[C]No"],
                &["I", "R", "C"],
                selected.min(2),
            )
        } else {
            self.render_pill_bar(
                &["[R] Run", "[C] Cancel"],
                &["[R]Run", "[C]No"],
                &["R", "C"],
                selected.min(1),
            )
        }
    }

    /// Renders a clean colored unified diff preview card for file edits,
    /// capped at ~20 diff lines with an overflow note.
    #[cfg(test)]
    #[must_use]
    pub fn diff_card(&self, path: &str, old: &str, new: &str) -> String {
        let g = &self.g;
        let ops = compute_diff_ops(old, new);
        let added = ops.iter().filter(|op| matches!(op, DiffOp::Add(_))).count();
        let removed = ops.iter().filter(|op| matches!(op, DiffOp::Del(_))).count();
        let stats_plain = format!(" +{added} -{removed} ");
        let safe_path = strip_ansi(path);
        let avail_path = self.width.saturating_sub(width(&stats_plain) + 15).max(8);
        let path_fit = truncate(&safe_path, avail_path);
        let title_plain = format!(" {} DIFF · {path_fit} ", g.diamond);

        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}",
            self.hud_header_line(
                &self.paint(self.accent.bold(), &title_plain),
                width(&title_plain),
                &self.paint(self.pill_ask, &stats_plain),
                width(&stats_plain),
            )
        );

        let inner = self.width.saturating_sub(4).max(16);
        let hunks = select_diff_context(&ops, 2);
        if hunks.is_empty() {
            let note = "(no changes)";
            out.push_str(&self.hud_box_row(&format!(" {}", self.dim(note)), width(note) + 1));
            out.push_str(&self.hud_bottom_closed());
            return out;
        }

        let total_shown = hunks.len();
        let limit = total_shown.min(MAX_DIFF_LINES);
        for op in &hunks[..limit] {
            let (prefix, text, style) = match op {
                DiffOp::Ctx(s) => (" ", s.as_str(), self.dim),
                DiffOp::Add(s) => ("+", s.as_str(), self.ok),
                DiffOp::Del(s) => ("-", s.as_str(), self.err),
                DiffOp::Gap => (" ", "···", self.dim),
            };
            let clean_line = strip_ansi(text);
            let fit = truncate(&clean_line, inner.saturating_sub(2).max(8));
            let lw = 2 + width(&fit);
            let styled = self.paint(style, &format!("{prefix} {fit}"));
            out.push_str(&self.hud_box_row(&styled, lw));
        }
        if total_shown > MAX_DIFF_LINES {
            let extra = total_shown - MAX_DIFF_LINES;
            let ellipsis = if self.ascii { "..." } else { "…" };
            let note = format!("{ellipsis} +{extra} more diff line(s)");
            let fit = truncate(&note, inner.saturating_sub(1).max(8));
            let lw = 1 + width(&fit);
            out.push_str(&self.hud_box_row(&format!(" {}", self.dim(&fit)), lw));
        }
        out.push_str(&self.hud_bottom_closed());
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
        let box_w = self.width.clamp(20, 76);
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

    fn render_pill_bar(
        &self,
        full: &[&str],
        compact: &[&str],
        tiny: &[&str],
        selected: usize,
    ) -> String {
        let g = &self.g;
        let hint = if self.ascii {
            "(<-/-> Enter)"
        } else {
            "(←→ Enter)"
        };
        let build = |labels: &[&str], sep: &str, with_hint: bool, tight: bool| -> (String, usize) {
            let mut parts = Vec::with_capacity(labels.len());
            let mut vis = width(g.rail) + if tight { 1 } else { 2 };
            for (i, label) in labels.iter().enumerate() {
                if i > 0 {
                    vis += sep.len();
                }
                if i == selected {
                    if tight {
                        vis += width(label);
                        parts.push(self.selected(label));
                    } else {
                        let pill = format!(" {label} ");
                        vis += width(g.arrow) + 1 + width(&pill);
                        parts.push(format!(
                            "{} {}",
                            self.paint(self.cyber.bold(), g.arrow),
                            self.selected(&pill)
                        ));
                    }
                } else if tight {
                    vis += width(label);
                    parts.push(self.dim(label));
                } else {
                    vis += 2 + width(label);
                    parts.push(format!("  {}", self.dim(label)));
                }
            }
            let lead = if tight { " " } else { "  " };
            if with_hint {
                vis += 2 + width(hint);
                (
                    format!(
                        "{}{lead}{}  {}",
                        self.rail(),
                        parts.join(sep),
                        self.dim(hint)
                    ),
                    vis,
                )
            } else {
                (format!("{}{lead}{}", self.rail(), parts.join(sep)), vis)
            }
        };

        for (labels, sep, with_hint, tight) in [
            (full, "  ", true, false),
            (full, "  ", false, false),
            (full, " ", false, true),
            (compact, " ", false, true),
            (tiny, " ", false, true),
        ] {
            let (line, vis) = build(labels, sep, with_hint, tight);
            if vis <= self.width {
                return line;
            }
        }
        // Final fallback for ultra-narrow panes: show only the active label.
        let active = full.get(selected).copied().unwrap_or_default();
        let fit = truncate(active, self.width.saturating_sub(3).max(4));
        format!("{} {}", self.rail(), self.selected(&fit))
    }

    /// Renders a single-line interactive approval bar (`Run / Skip / Auto / Abort`),
    /// clamped to `self.width` so narrow terminals never wrap.
    #[must_use]
    pub fn action_bar_line(&self, selected: usize) -> String {
        self.render_pill_bar(
            &["[Y] Run", "[N] Skip", "[F] Auto rest", "[Q] Abort"],
            &["[Y]Run", "[N]Skip", "[F]Auto", "[Q]Quit"],
            &["Y", "N", "F", "Q"],
            selected.min(3),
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
            match &t.kind {
                Kind::Plain => s.push_str(&self.paint(self.text, &t.text)),
                Kind::Bold => s.push_str(&self.paint(self.bold, &t.text)),
                Kind::Italic => s.push_str(&self.paint(self.italic, &t.text)),
                Kind::Strike => s.push_str(&self.paint(self.strike, &t.text)),
                Kind::Code => s.push_str(&self.paint(self.code, &t.text)),
                Kind::Link(url) => {
                    let styled_label = self.paint(self.link, &t.text);
                    s.push_str(&crate::term::hyperlink(url, &styled_label, self.color));
                }
            }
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

// ------------------------------------------------------------ diff engine

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffOp {
    Ctx(String),
    Add(String),
    Del(String),
    Gap,
}

#[cfg(test)]
fn compute_diff_ops(old: &str, new: &str) -> Vec<DiffOp> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a == b {
        return Vec::new();
    }
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (a.len() - prefix)
        && suffix < (b.len() - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(a.len().max(b.len()));
    for &line in &a[..prefix] {
        ops.push(DiffOp::Ctx(line.to_owned()));
    }
    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];

    if mid_a.len().saturating_mul(mid_b.len()) <= 200_000 {
        lcs_diff(mid_a, mid_b, &mut ops);
    } else {
        for &line in mid_a {
            ops.push(DiffOp::Del(line.to_owned()));
        }
        for &line in mid_b {
            ops.push(DiffOp::Add(line.to_owned()));
        }
    }

    for &line in &a[a.len() - suffix..] {
        ops.push(DiffOp::Ctx(line.to_owned()));
    }
    ops
}

#[cfg(test)]
fn lcs_diff(old_lines: &[&str], new_lines: &[&str], out: &mut Vec<DiffOp>) {
    let old_len = old_lines.len();
    let new_len = new_lines.len();
    let cols = new_len + 1;
    let mut dp = vec![0u32; (old_len + 1) * cols];
    for row in (0..old_len).rev() {
        for col in (0..new_len).rev() {
            dp[row * cols + col] = if old_lines[row] == new_lines[col] {
                dp[(row + 1) * cols + (col + 1)] + 1
            } else {
                dp[(row + 1) * cols + col].max(dp[row * cols + (col + 1)])
            };
        }
    }
    let (mut row, mut col) = (0, 0);
    while row < old_len && col < new_len {
        if old_lines[row] == new_lines[col] {
            out.push(DiffOp::Ctx(old_lines[row].to_owned()));
            row += 1;
            col += 1;
        } else if dp[(row + 1) * cols + col] >= dp[row * cols + (col + 1)] {
            out.push(DiffOp::Del(old_lines[row].to_owned()));
            row += 1;
        } else {
            out.push(DiffOp::Add(new_lines[col].to_owned()));
            col += 1;
        }
    }
    while row < old_len {
        out.push(DiffOp::Del(old_lines[row].to_owned()));
        row += 1;
    }
    while col < new_len {
        out.push(DiffOp::Add(new_lines[col].to_owned()));
        col += 1;
    }
}

#[cfg(test)]
fn select_diff_context(ops: &[DiffOp], ctx: usize) -> Vec<DiffOp> {
    let mut keep = vec![false; ops.len()];
    for (idx, op) in ops.iter().enumerate() {
        if matches!(op, DiffOp::Add(_) | DiffOp::Del(_)) {
            let start = idx.saturating_sub(ctx);
            let end = (idx + ctx + 1).min(ops.len());
            for slot in &mut keep[start..end] {
                *slot = true;
            }
        }
    }
    let mut out = Vec::new();
    let mut in_gap = false;
    for (idx, op) in ops.iter().enumerate() {
        if keep[idx] {
            if in_gap && !out.is_empty() {
                out.push(DiffOp::Gap);
            }
            in_gap = false;
            out.push(op.clone());
        } else if !out.is_empty() {
            in_gap = true;
        }
    }
    out
}

fn build_report_markdown(question: &str, answer: &str, steps: &[StepLog]) -> String {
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
    md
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Plain,
    Bold,
    Italic,
    Strike,
    Code,
    Link(String),
}

/// A word with its style, and whether a space comes before it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tok {
    text: String,
    kind: Kind,
    space: bool,
}

/// Tries to parse `[label](url)` starting at `chars[i] == '['`.
/// Returns `(label, url, next_index)` on success.
fn parse_md_link(chars: &[char], i: usize) -> Option<(String, String, usize)> {
    if chars.get(i) != Some(&'[') {
        return None;
    }
    let mut j = i + 1;
    while j < chars.len() {
        if chars[j] == '[' {
            return None;
        }
        if chars[j] == ']' {
            break;
        }
        j += 1;
    }
    if j == i + 1 || chars.get(j) != Some(&']') || chars.get(j + 1) != Some(&'(') {
        return None;
    }
    let label: String = chars[i + 1..j].iter().collect();
    let url_start = j + 2;
    let mut k = url_start;
    let mut depth = 0usize;
    while k < chars.len() {
        let ch = chars[k];
        if ch.is_whitespace() || ch.is_control() {
            return None;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            if depth == 0 {
                break;
            }
            depth -= 1;
        }
        k += 1;
    }
    if k == url_start || chars.get(k) != Some(&')') {
        return None;
    }
    let url: String = chars[url_start..k].iter().collect();
    Some((label, url, k + 1))
}

fn spans(text: &str) -> Vec<Tok> {
    spans_with_mode(text, true)
}

/// Splits `text` into styled words: `` `code` ``, `**bold**`, `__bold__`,
/// `*italic*`, `_italic_`, `~~strike~~`, and `[label](url)`. Unclosed markers
/// stay as literal text.
fn spans_with_mode(text: &str, osc8_links: bool) -> Vec<Tok> {
    let chars: Vec<char> = text.chars().collect();
    let mut runs: Vec<(String, Kind)> = Vec::new();
    let mut plain = String::new();
    let mut i = 0;

    let find_pat = |from: usize, pat: &[char], word_boundary: bool| -> Option<usize> {
        let limit = chars.len().saturating_sub(pat.len() - 1);
        (from..limit).find(|&j| {
            if chars[j..j + pat.len()] != *pat {
                return false;
            }
            if word_boundary {
                let prev_ok = j > from && !chars[j - 1].is_whitespace();
                let next_ok = chars
                    .get(j + pat.len())
                    .is_none_or(|n| !n.is_alphanumeric());
                prev_ok && next_ok
            } else {
                true
            }
        })
    };

    while i < chars.len() {
        let c = chars[i];
        if c == '['
            && let Some((label, url, next_i)) = parse_md_link(&chars, i)
        {
            if !plain.is_empty() {
                runs.push((std::mem::take(&mut plain), Kind::Plain));
            }
            if osc8_links {
                runs.push((label, Kind::Link(url)));
            } else if label == url {
                runs.push((label, Kind::Plain));
            } else {
                runs.push((format!("{label} ({url})"), Kind::Plain));
            }
            i = next_i;
            continue;
        }

        let prev_is_alnum = i > 0 && chars[i - 1].is_alphanumeric();
        let (pat, kind, boundary): (&[char], Kind, bool) = match c {
            '`' => (&['`'], Kind::Code, false),
            '*' if chars.get(i + 1) == Some(&'*') => (&['*', '*'], Kind::Bold, false),
            '*' if chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) => {
                (&['*'], Kind::Italic, false)
            }
            '_' if !prev_is_alnum
                && chars.get(i + 1) == Some(&'_')
                && chars.get(i + 2).is_some_and(|n| !n.is_whitespace()) =>
            {
                (&['_', '_'], Kind::Bold, true)
            }
            '_' if !prev_is_alnum && chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) => {
                (&['_'], Kind::Italic, true)
            }
            '~' if chars.get(i + 1) == Some(&'~')
                && chars.get(i + 2).is_some_and(|n| !n.is_whitespace()) =>
            {
                (&['~', '~'], Kind::Strike, false)
            }
            _ => {
                plain.push(c);
                i += 1;
                continue;
            }
        };
        let start = i + pat.len();
        if let Some(end) = find_pat(start, pat, boundary).filter(|&end| end > start) {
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
    runs_to_tokens(runs)
}

fn runs_to_tokens(runs: Vec<(String, Kind)>) -> Vec<Tok> {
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
                        kind: kind.clone(),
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
                kind: t.kind.clone(),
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

/// Soft-wraps a single line of code into chunks of at most `max` display columns,
/// preserving every character instead of truncating with `…`.
fn wrap_code_line(s: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    if s.is_empty() || width(s) <= max {
        return vec![s.to_owned()];
    }
    let mut out = Vec::new();
    let mut rem = s;
    while !rem.is_empty() {
        if width(rem) <= max {
            out.push(rem.to_owned());
            break;
        }
        let mut cut = 0usize;
        let mut last_space = None;
        let mut col = 0usize;
        for (idx, c) in rem.char_indices() {
            let cw = width(c.encode_utf8(&mut [0; 4]));
            if col + cw > max {
                break;
            }
            col += cw;
            cut = idx + c.len_utf8();
            if c == ' ' && col >= max / 2 {
                last_space = Some(cut);
            }
        }
        if cut == 0 {
            let first = rem.chars().next().map_or(rem.len(), char::len_utf8);
            cut = first;
        }
        let split_at = last_space.unwrap_or(cut);
        out.push(rem[..split_at].trim_end_matches(' ').to_owned());
        rem = &rem[split_at..];
    }
    out
}

// ---------------------------------------------------------------- block Markdown

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
}

fn is_table_sep(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.contains('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn table_alignments(sep_line: &str) -> Vec<Align> {
    cells(sep_line)
        .into_iter()
        .map(|c| {
            let t = c.trim();
            match (t.starts_with(':'), t.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            }
        })
        .collect()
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

/// Renders the fenced code block that starts at `lines[start]` with a language
/// header border and soft-wrapped lines, returning the index after the fence.
fn code_block(lines: &[&str], start: usize, max: usize, pal: &Pal, out: &mut Vec<Out>) -> usize {
    let trimmed_open = lines[start].trim();
    let fence = &trimmed_open[..3];
    let fence_ch = trimmed_open.chars().next().unwrap_or('`');
    let lang_raw = trimmed_open
        .trim_start_matches(fence_ch)
        .split_whitespace()
        .next()
        .unwrap_or_default();
    let lang = strip_ansi(lang_raw);
    let g = &pal.g;
    let bar = pal.paint(pal.border, g.v);
    let inner_max = max.saturating_sub(2).max(1);

    let mut wrapped: Vec<String> = Vec::new();
    let mut i = start + 1;
    while i < lines.len() && !lines[i].trim().starts_with(fence) {
        let cleaned = strip_ansi(lines[i]);
        wrapped.extend(wrap_code_line(&cleaned, inner_max));
        i += 1;
    }

    let max_body_w = wrapped.iter().map(|l| width(l) + 2).max().unwrap_or(8);
    let tag_plain = if lang.is_empty() {
        String::new()
    } else {
        format!(" {lang} ")
    };
    let min_top = if tag_plain.is_empty() {
        6
    } else {
        width(&tag_plain) + 4
    };
    let frame_w = max_body_w.max(min_top).min(max);

    if tag_plain.is_empty() {
        let top_rule = format!("{}{}", g.tl, pal.rule(frame_w.saturating_sub(1)));
        out.push((pal.paint(pal.border, &top_rule), frame_w));
    } else {
        let fill = frame_w.saturating_sub(width(&tag_plain) + 2).max(2);
        let top = format!(
            "{}{}{}",
            pal.paint(pal.border, &format!("{}{}", g.tl, g.h)),
            pal.paint(pal.cyber.bold(), &tag_plain),
            pal.paint(pal.border, &pal.rule(fill)),
        );
        let top_w = 2 + width(&tag_plain) + fill;
        out.push((top, top_w));
    }

    for line in &wrapped {
        let w = width(line) + 2;
        out.push((format!("{bar} {}", pal.paint(pal.code, line)), w));
    }

    let bot_w = frame_w.max(if tag_plain.is_empty() {
        6
    } else {
        width(&tag_plain) + 4
    });
    let bot_rule = format!("{}{}", g.bl, pal.rule(bot_w.saturating_sub(1)));
    out.push((pal.paint(pal.border, &bot_rule), bot_w));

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
        out.extend(
            wrap(&spans_with_mode(&joined, pal.color), max)
                .iter()
                .map(|l| pal.styled(l)),
        );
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
            let aligns = table_alignments(lines[i + 1]);
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() && lines[i].trim().starts_with('|') {
                rows.push(cells(lines[i]));
                i += 1;
            }
            out.extend(table(&head, &aligns, &rows, max, pal));
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut para, &mut out);
            blank(&mut out);
        } else if trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ') {
            flush(&mut para, &mut out);
            let heading = trimmed.trim_start_matches('#').trim();
            for words in wrap(&spans_with_mode(heading, pal.color), max) {
                out.push(pal.styled_as(&words, pal.accent.bold()));
            }
        } else if matches!(trimmed, "---" | "***" | "___") {
            flush(&mut para, &mut out);
            out.push((pal.paint(pal.border, &pal.rule(max.min(40))), max.min(40)));
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            flush(&mut para, &mut out);
            let bar = pal.paint(pal.border, pal.g.v);
            for words in wrap(
                &spans_with_mode(quote.trim(), pal.color),
                max.saturating_sub(2),
            ) {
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
            for (n, words) in wrap(&spans_with_mode(body, pal.color), max.saturating_sub(mw))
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

/// A pipe table drawn with box characters, honoring column alignments and
/// wrapping cells to fit `max` columns.
fn table(
    head: &[String],
    aligns: &[Align],
    rows: &[Vec<String>],
    max: usize,
    pal: &Pal,
) -> Vec<Out> {
    let n = head
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);
    let cell = |r: &[String], c: usize| {
        r.get(c)
            .map_or_else(Vec::new, |s| spans_with_mode(s, pal.color))
    };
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
                    let rem = widths[c].saturating_sub(w);
                    let align = aligns.get(c).copied().unwrap_or(Align::Left);
                    let (lpad, rpad) = match align {
                        Align::Left => (String::new(), " ".repeat(rem)),
                        Align::Right => (" ".repeat(rem), String::new()),
                        Align::Center => {
                            let left = rem / 2;
                            (" ".repeat(left), " ".repeat(rem - left))
                        }
                    };
                    let _ = write!(s, " {lpad}{text}{rpad} {bar}");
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
            "# Title\n\n- **one** `two` ~~old~~ _em_ __strong__ [docs](https://x.test)\n1. three\n\n```rust\nlet x = 1;\n```\n\n| a | b | c |\n|:--|:-:|--:|\n| x | y | zz |",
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
        assert_eq!(
            render("use __strong__, _italic_, ~~strike~~, and foo_bar_baz", 80),
            ["use strong, italic, strike, and foo_bar_baz"]
        );
        assert_eq!(render("2 * 3 and a ** b", 80), ["2 * 3 and a ** b"]);
        assert_eq!(render("unclosed `tick", 80), ["unclosed `tick"]);
        assert_eq!(
            render("see [xsh docs](https://xsh.dev) now", 80),
            ["see xsh docs (https://xsh.dev) now"]
        );
    }

    #[test]
    fn colored_markdown_emits_osc8_links_and_strike() -> anyhow::Result<()> {
        let theme = Theme::builtin("tokyo-night")?;
        let pal = Pal::new(&theme, false, true, 80);
        let ans = pal.answer("visit [docs](https://example.com) and ~~old~~");
        assert!(ans.contains("\x1b]8;;https://example.com\x1b\\"), "{ans:?}");
        assert!(ans.contains("docs"), "{ans:?}");
        assert!(
            ans.contains("\x1b[9;"),
            "strikethrough SGR missing: {ans:?}"
        );
        Ok(())
    }

    #[test]
    fn lists_and_wrapping() {
        let out = render("- alpha beta gamma delta\n2. second", 16);
        assert_eq!(out, ["• alpha beta", "  gamma delta", "2. second"]);
    }

    #[test]
    fn tables_honor_alignments_and_fit() {
        let out = render(
            "| Router | Mid | OpenRouter |\n|:--|:-:|--:|\n| TP-Link Archer | ok | no |",
            80,
        );
        assert_eq!(
            out,
            [
                "╭────────────────┬─────┬────────────╮",
                "│ Router         │ Mid │ OpenRouter │",
                "├────────────────┼─────┼────────────┤",
                "│ TP-Link Archer │ ok  │         no │",
                "╰────────────────┴─────┴────────────╯",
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
    fn code_blocks_show_lang_tag_and_soft_wrap() {
        let out = render("run:\n```sh\nls  -la\n```\ndone", 40);
        assert_eq!(out[0], "run:");
        assert!(out[1].starts_with("╭─ sh ─"), "{out:?}");
        assert_eq!(out[2], "│ ls  -la");
        assert!(out[3].starts_with("╰──"), "{out:?}");
        assert_eq!(out[4], "done");

        let long_code = "```rust\nlet very_long_identifier = compute_something(alpha, beta);\n```";
        let wrapped = render(long_code, 24);
        assert!(
            wrapped.iter().all(|l| !l.contains('…')),
            "must soft-wrap, not truncate: {wrapped:?}"
        );
        assert!(wrapped.iter().all(|l| width(l) <= 24), "{wrapped:?}");
        assert!(
            wrapped.len() >= 5,
            "should wrap onto multiple code lines: {wrapped:?}"
        );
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
        for narrow_w in [20, 30, 45, 60] {
            let narrow = Pal::plain(false, narrow_w);
            let b = narrow.action_bar_line(2);
            assert!(
                width(&b) <= narrow.width,
                "action bar overflow at {narrow_w}: {b:?}"
            );
            let cb = narrow.confirm_bar_line(true, 0);
            assert!(
                width(&cb) <= narrow.width,
                "confirm bar overflow at {narrow_w}: {cb:?}"
            );
        }
    }

    #[test]
    fn agent_report_has_question_answer_steps_and_usage() {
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
        let usage = TokenUsage {
            input_tokens: 1200,
            output_tokens: 340,
        };
        let r = pal.agent_report_with_usage(
            "which router?",
            "**TP-Link**",
            &steps,
            None,
            true,
            Some(&usage),
        );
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
        assert!(r.contains("1.2k in · 340 out"), "{r}");
        assert_eq!(cells(r"| a \| b | c |"), ["a | b", "c"]);
        assert!(pal.usage_line(&usage).contains("1.2k in · 340 out"));
        assert!(pal.usage_line(&TokenUsage::default()).is_empty());
    }

    #[test]
    fn refused_warning_and_diff_card_render() {
        let pal = Pal::plain(false, 64);
        let ref_card = pal.refused("rm -rf / is destructive");
        assert!(
            ref_card.contains("REFUSED")
                && ref_card.contains("BLOCKED")
                && ref_card.contains("destructive")
        );
        let warn_card = pal.warning_banner("writes outside repo");
        assert!(
            warn_card.contains("WARNING")
                && warn_card.contains("CAUTION")
                && warn_card.contains("writes outside repo")
        );
        assert!(pal.confirm_bar(true).contains("[I] Insert"));
        assert!(!pal.confirm_bar(false).contains("[I] Insert"));

        let old = "a\nb\nc\nd\n";
        let new = "a\nb2\nc\nd\ne\n";
        let diff = pal.diff_card("src/lib.rs", old, new);
        assert!(diff.contains("DIFF · src/lib.rs"), "{diff}");
        assert!(diff.contains("+2 -1"), "{diff}");
        assert!(
            diff.contains("- b") && diff.contains("+ b2") && diff.contains("+ e"),
            "{diff}"
        );

        // Overflow note when > 20 diff lines.
        let mut big_old = String::new();
        let mut big_new = String::new();
        for i in 0..30 {
            let _ = writeln!(big_old, "old-{i}");
            let _ = writeln!(big_new, "new-{i}");
        }
        let big_diff = pal.diff_card("big.txt", &big_old, &big_new);
        assert!(big_diff.contains("more diff line(s)"), "{big_diff}");
    }

    #[test]
    fn theme_aware_palette_adapts_to_active_theme() -> anyhow::Result<()> {
        let tokyo = Theme::builtin("tokyo-night")?;
        let tokyo_pal = Pal::new(&tokyo, false, true, 72);
        let tokyo_ans = tokyo_pal.answer("Hello world");
        // tokyo-night foreground #c0caf5 = 192;202;245
        assert!(tokyo_ans.contains("38;2;192;202;245"), "{tokyo_ans:?}");
        let tokyo_banner = tokyo_pal.agent_banner("scan", false, 10, "~/code");
        // tokyo-night accent #7aa2f7 = 122;162;247
        assert!(
            tokyo_banner.contains("38;2;122;162;247"),
            "{tokyo_banner:?}"
        );

        let light = Theme::builtin("solarized-light")?;
        let light_pal = Pal::new(&light, false, true, 72);
        let light_ans = light_pal.answer("Hello world");
        // solarized-light foreground #657b83 = 101;123;131
        assert!(light_ans.contains("38;2;101;123;131"), "{light_ans:?}");

        let mono = Theme::builtin("mono")?;
        let mono_pal = Pal::new(&mono, false, true, 72);
        assert!(!mono_pal.answer("Hello world").contains('\x1b'));
        Ok(())
    }
}
