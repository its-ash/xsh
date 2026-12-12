//! Live theme-aware styling, line-editor palette, and unified diagnostic and
//! table rendering.
//!
//! All colors derive from the active [`rushy_tui::Theme`] with light/dark
//! background contrast awareness. With the `mono` theme or `NO_COLOR`, no
//! ANSI color escapes are emitted — only bold, dim, underline, and reverse.

use std::fmt::Write as _;
use std::io::IsTerminal as _;

use nu_ansi_term::{Color, Style};
use ratatui::style::Color as Ui;
use rushy_tui::Theme;

/// Whether `bg` is a light terminal background (high perceived luminance).
#[must_use]
pub fn is_light_bg(bg: Ui) -> bool {
    match bg {
        Ui::White | Ui::Gray => true,
        Ui::Rgb(r, g, b) => perceived_luma(r, g, b) > 140.0,
        _ => false,
    }
}

fn perceived_luma(r: u8, g: u8, b: u8) -> f32 {
    0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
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

/// Converts a [`ratatui::style::Color`] into a [`nu_ansi_term::Color`].
#[must_use]
pub fn to_nu_color(c: Ui) -> Option<Color> {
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

fn fg(c: Ui) -> Style {
    to_nu_color(c).map_or_else(Style::new, |c| Style::new().fg(c))
}

fn rgb_of(c: Ui) -> Option<(u8, u8, u8)> {
    match c {
        Ui::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

/// Muted/secondary foreground color with guaranteed legibility on `theme`'s background.
#[must_use]
pub fn muted_color(theme: &Theme) -> Color {
    if let (Some((fr, fg_, fb)), Some((br, bg, bb))) =
        (rgb_of(theme.foreground), rgb_of(theme.background))
    {
        let weight = if is_light_bg(theme.background) {
            0.70
        } else {
            0.58
        };
        return Color::Rgb(
            blend_u8(fr, br, weight),
            blend_u8(fg_, bg, weight),
            blend_u8(fb, bb, weight),
        );
    }
    if is_light_bg(theme.background) {
        Color::Rgb(0x64, 0x74, 0x8b)
    } else {
        Color::Rgb(0x88, 0x92, 0xb0)
    }
}

/// Warm amber/yellow color with contrast verified against `theme.background`.
#[must_use]
pub fn warm_color(theme: &Theme) -> Color {
    let light = is_light_bg(theme.background);
    if let Some(&ansi_yellow) = theme.ansi.get(3)
        && let Some(nu) = to_nu_color(ansi_yellow)
    {
        let ok = match (rgb_of(ansi_yellow), rgb_of(theme.background)) {
            (Some(fg_rgb), Some(bg_rgb)) => contrast_ratio(fg_rgb, bg_rgb) >= 2.8,
            _ => !light || !matches!(ansi_yellow, Ui::Yellow | Ui::LightYellow),
        };
        if ok {
            return nu;
        }
    }
    if light {
        Color::Rgb(0xb4, 0x53, 0x09)
    } else {
        Color::Rgb(0xe0, 0xaf, 0x68)
    }
}

/// Contrasting text color (dark ink or crisp white) on top of `bg`.
#[must_use]
pub fn contrast_text_on(bg: Color, light_theme: bool) -> Color {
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
        _ if light_theme => Color::Rgb(0xff, 0xff, 0xff),
        _ => Color::Rgb(0x0b, 0x0e, 0x14),
    }
}

fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").is_some()
}

fn stderr_has_color(theme: &Theme) -> bool {
    !theme.plain && !no_color_env() && std::io::stderr().is_terminal()
}

fn stdout_has_color(theme: &Theme) -> bool {
    !theme.plain && !no_color_env() && std::io::stdout().is_terminal()
}

/// Styles for every part of the prompt line, syntax highlighter, and menus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    /// Use ASCII only (no box-drawing characters).
    pub ascii: bool,
    /// A command that exists.
    pub command: Style,
    /// A shell built-in command.
    pub builtin: Style,
    /// A command that does not exist.
    pub invalid: Style,
    /// A subcommand of the command.
    pub sub: Style,
    /// An option such as `-v` or `--verbose`.
    pub flag: Style,
    /// A quoted string.
    pub string: Style,
    /// A variable such as `$HOME` or `FOO=bar`.
    pub var: Style,
    /// A variable interpolated inside double quotes (`"$HOME"`).
    pub var_in_string: Style,
    /// `|`, `;`, `&`, `<`, `>`.
    pub op: Style,
    /// A reserved keyword (`if`, `for`, `time`, `select`, `declare`, `local`).
    pub keyword: Style,
    /// A `# comment`.
    pub comment: Style,
    /// An existing file or directory path.
    pub path: Style,
    /// An unclosed quote or syntax error token.
    pub unclosed: Style,
    /// A directory in completions.
    pub dir: Style,
    /// The muted ghost suggestion that follows the cursor.
    pub hint: Style,
    /// The line that separates subcommands from files.
    pub sep: Style,
    /// Warning / caution style.
    pub warn: Style,
    /// Completion menu entries.
    pub menu_text: Style,
    /// The selected menu entry.
    pub menu_selected: Style,
    /// Menu descriptions.
    pub menu_desc: Style,
    /// The typed part inside menu entries.
    pub menu_match: Style,
}

impl Look {
    /// No colors. Commands and subcommands stay bold, which needs no color support.
    #[must_use]
    pub fn plain(ascii: bool) -> Self {
        let s = Style::new();
        Self {
            ascii,
            command: s.bold(),
            builtin: s.bold(),
            invalid: s,
            sub: s.bold(),
            flag: s,
            string: s,
            var: s,
            var_in_string: s.bold(),
            op: s,
            keyword: s.bold(),
            comment: s.dimmed().italic(),
            path: s.underline(),
            unclosed: s.underline().bold(),
            dir: s.bold(),
            hint: s.dimmed(),
            sep: s.dimmed(),
            warn: s.bold(),
            menu_text: s,
            menu_selected: s.reverse(),
            menu_desc: s.dimmed(),
            menu_match: s.underline(),
        }
    }

    /// Styles derived from `theme`, respecting `theme.plain` and `NO_COLOR`.
    #[must_use]
    pub fn from_theme(theme: &Theme, ascii: bool) -> Self {
        Self::from_theme_with_color(theme, ascii, !no_color_env())
    }

    /// Styles derived from `theme` with an explicit `color` toggle.
    #[must_use]
    pub fn from_theme_with_color(theme: &Theme, ascii: bool, color: bool) -> Self {
        if !color || theme.plain {
            return Self::plain(ascii);
        }
        let light = is_light_bg(theme.background);
        let muted = Style::new().fg(muted_color(theme));
        let warm = Style::new().fg(warm_color(theme));
        let accent_style = fg(theme.accent);
        let menu_selected = to_nu_color(theme.accent).map_or_else(
            || Style::new().reverse().bold(),
            |acc| Style::new().fg(contrast_text_on(acc, light)).on(acc).bold(),
        );
        Self {
            ascii,
            command: fg(theme.success).bold(),
            builtin: accent_style.bold(),
            invalid: fg(theme.error),
            sub: accent_style.bold(),
            flag: fg(theme.prompt_user),
            string: warm,
            var: fg(theme.prompt_path),
            var_in_string: fg(theme.prompt_path).bold(),
            op: accent_style,
            keyword: fg(theme.prompt_path).bold(),
            comment: muted.italic(),
            path: fg(theme.foreground).underline(),
            unclosed: fg(theme.error).underline().bold(),
            dir: accent_style,
            hint: muted,
            sep: muted,
            warn: warm.bold(),
            menu_text: fg(theme.foreground),
            menu_selected,
            menu_desc: muted,
            menu_match: fg(theme.success).bold().underline(),
        }
    }

    /// Ghost-text / autosuggestion hint style for the line editor.
    #[must_use]
    pub const fn hint_style(&self) -> Style {
        self.hint
    }

    /// Theme-aware [`reedline::MenuTextStyle`] for `ColumnarMenu`.
    #[must_use]
    pub fn menu_text_style(&self) -> reedline::MenuTextStyle {
        reedline::MenuTextStyle {
            selected_text_style: self.menu_selected,
            text_style: self.menu_text,
            description_style: self.menu_desc,
            selected_match_style: self.menu_selected.underline(),
            match_style: self.menu_match,
        }
    }
}

// ------------------------------------------------------------ diagnostics

fn paint_if(color: bool, style: Style, text: &str) -> String {
    if color && style != Style::new() {
        style.paint(text).to_string()
    } else {
        text.to_owned()
    }
}

/// Formats an error line with a styled `✗ error:` / `[error]` badge.
#[must_use]
pub fn format_error(theme: &Theme, ascii: bool, color: bool, msg: &str) -> String {
    let badge = if ascii { "[error]" } else { "✗ error:" };
    let st = if color && !theme.plain {
        fg(theme.error).bold()
    } else {
        Style::new()
    };
    format!("{} {msg}", paint_if(color && !theme.plain, st, badge))
}

/// Formats a warning line with a styled `⚠ warn:` / `[warn]` badge.
#[must_use]
pub fn format_warn(theme: &Theme, ascii: bool, color: bool, msg: &str) -> String {
    let badge = if ascii { "[warn]" } else { "⚠ warn:" };
    let st = if color && !theme.plain {
        Style::new().fg(warm_color(theme)).bold()
    } else {
        Style::new()
    };
    format!("{} {msg}", paint_if(color && !theme.plain, st, badge))
}

/// Formats a hint line with a styled `▸ hint:` / `> hint:` badge.
#[must_use]
pub fn format_hint(theme: &Theme, ascii: bool, color: bool, msg: &str) -> String {
    let badge = if ascii { "> hint:" } else { "▸ hint:" };
    let st = if color && !theme.plain {
        fg(theme.accent).bold()
    } else {
        Style::new()
    };
    format!("{} {msg}", paint_if(color && !theme.plain, st, badge))
}

/// Formats a success line with a styled `✓` / `[ok]` badge.
#[must_use]
pub fn format_ok(theme: &Theme, ascii: bool, color: bool, msg: &str) -> String {
    let badge = if ascii { "[ok]" } else { "✓" };
    let st = if color && !theme.plain {
        fg(theme.success).bold()
    } else {
        Style::new()
    };
    format!("{} {msg}", paint_if(color && !theme.plain, st, badge))
}

/// Prints a themed error diagnostic to standard error.
pub fn print_error(theme: &Theme, ascii: bool, msg: &str) {
    eprintln!(
        "{}",
        format_error(theme, ascii, stderr_has_color(theme), msg)
    );
}

/// Prints a themed warning diagnostic to standard error.
pub fn print_warn(theme: &Theme, ascii: bool, msg: &str) {
    eprintln!(
        "{}",
        format_warn(theme, ascii, stderr_has_color(theme), msg)
    );
}

/// Prints a themed hint diagnostic to standard error.
pub fn print_hint(theme: &Theme, ascii: bool, msg: &str) {
    eprintln!(
        "{}",
        format_hint(theme, ascii, stderr_has_color(theme), msg)
    );
}

/// Prints a themed success notice to standard error.
pub fn print_ok(theme: &Theme, ascii: bool, msg: &str) {
    eprintln!("{}", format_ok(theme, ascii, stderr_has_color(theme), msg));
}

/// Formats a spanned syntax diagnostic from `rushy-core` with themed caret and hint.
#[must_use]
pub fn format_syntax_error(
    theme: &Theme,
    ascii: bool,
    color: bool,
    err: &rushy_core::Error,
    src: &str,
    filename: Option<&str>,
) -> String {
    let raw = err.format_diagnostic(src, filename);
    let use_color = color && !theme.plain;
    let err_st = fg(theme.error).bold();
    let acc_st = fg(theme.accent).bold();
    let muted_st = Style::new().fg(muted_color(theme));
    let mut out = String::with_capacity(raw.len() + 64);

    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 {
            let body = line.strip_prefix("error: ").unwrap_or(line);
            let _ = writeln!(out, "{}", format_error(theme, ascii, use_color, body));
            continue;
        }
        if let Some(loc) = line.strip_prefix("  --> ") {
            let arrow = if ascii { "-->" } else { "──▸" };
            let _ = writeln!(
                out,
                "  {} {}",
                paint_if(use_color, acc_st, arrow),
                paint_if(use_color, muted_st, loc)
            );
            continue;
        }
        if let Some(hint_msg) = line.strip_prefix("  = hint: ") {
            let _ = writeln!(out, "  {}", format_hint(theme, ascii, use_color, hint_msg));
            continue;
        }
        if let Some((gutter, rest)) = line.split_once(" |") {
            let bar = if ascii { "|" } else { "│" };
            let gutter_styled = paint_if(use_color, muted_st, &format!("{gutter} {bar}"));
            if let Some(hint_msg) = rest.strip_prefix(" hint: ") {
                let _ = writeln!(
                    out,
                    "{gutter_styled} {}",
                    format_hint(theme, ascii, use_color, hint_msg)
                );
            } else if rest.trim_start().starts_with('^') {
                let trimmed = rest.trim_start();
                let lead = &rest[..rest.len() - trimmed.len()];
                let _ = writeln!(
                    out,
                    "{gutter_styled}{lead}{}",
                    paint_if(use_color, err_st, trimmed)
                );
            } else {
                let _ = writeln!(out, "{gutter_styled}{rest}");
            }
            continue;
        }
        let _ = writeln!(out, "{line}");
    }
    out
}

/// Prints a spanned syntax error diagnostic to standard error.
pub fn print_syntax_error(
    theme: &Theme,
    ascii: bool,
    err: &rushy_core::Error,
    src: &str,
    filename: Option<&str>,
) {
    let rendered = format_syntax_error(theme, ascii, stderr_has_color(theme), err, src, filename);
    eprint!("{rendered}");
}

/// Decodes a shell exit code, naming standard macOS `128 + N` signals.
#[must_use]
pub fn format_exit_badge(code: i32) -> String {
    match code {
        129 => "SIGHUP".to_owned(),
        130 => "SIGINT".to_owned(),
        131 => "SIGQUIT".to_owned(),
        134 => "SIGABRT".to_owned(),
        137 => "SIGKILL".to_owned(),
        138 => "SIGBUS".to_owned(),
        139 => "SIGSEGV".to_owned(),
        141 => "SIGPIPE".to_owned(),
        142 => "SIGALRM".to_owned(),
        143 => "SIGTERM".to_owned(),
        146 => "SIGTSTP".to_owned(),
        _ => code.to_string(),
    }
}

/// Renders a 2-column colored block swatch for theme listings.
#[must_use]
pub fn swatch(color: Ui) -> String {
    if no_color_env() {
        return "  ".to_owned();
    }
    to_nu_color(color).map_or_else(
        || "  ".to_owned(),
        |nu| Style::new().fg(nu).paint("██").to_string(),
    )
}

// ------------------------------------------------------------ table renderer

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

fn clamp_cell(s: &str, max_w: usize, ascii: bool) -> (String, usize) {
    let w = vis_width(s);
    if w <= max_w {
        return (s.to_owned(), w);
    }
    let ellipsis = if ascii { "..." } else { "…" };
    let ew = if ascii { 3 } else { 1 };
    let plain = strip_ansi(s);
    if max_w <= ew {
        let cut: String = plain.chars().take(max_w).collect();
        let cw = ratatui::text::Span::raw(&cut).width();
        return (cut, cw);
    }
    let mut out = String::new();
    let mut acc = 0usize;
    for ch in plain.chars() {
        let mut buf = [0u8; 4];
        let cw = ratatui::text::Span::raw(&*ch.encode_utf8(&mut buf)).width();
        if acc + cw + ew > max_w {
            break;
        }
        out.push(ch);
        acc += cw;
    }
    out.push_str(ellipsis);
    (out, acc + ew)
}

/// Renders a clean box-drawn (or ASCII) aligned table for CLI subcommands
/// (`history`, `theme`, `bundle`, `config`, `help`).
#[must_use]
pub fn render_table(theme: &Theme, ascii: bool, headers: &[&str], rows: &[Vec<String>]) -> String {
    let cols = ratatui::crossterm::terminal::size().map_or(100, |(c, _)| usize::from(c));
    render_table_with_opts(
        theme,
        ascii,
        stdout_has_color(theme),
        cols.max(24),
        headers,
        rows,
    )
}

/// Renders a table with explicit color and maximum-width settings.
#[must_use]
pub fn render_table_with_opts(
    theme: &Theme,
    ascii: bool,
    color: bool,
    max_width: usize,
    headers: &[&str],
    rows: &[Vec<String>],
) -> String {
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return String::new();
    }
    let mut widths: Vec<usize> = (0..col_count)
        .map(|c| {
            let hw = headers.get(c).map_or(0, |h| vis_width(h));
            let rw = rows
                .iter()
                .map(|r| r.get(c).map_or(0, |s| vis_width(s)))
                .max()
                .unwrap_or(0);
            hw.max(rw).max(1)
        })
        .collect();

    let overhead = 3 * col_count + 1;
    let budget = max_width.saturating_sub(overhead).max(col_count * 4);
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, &widest)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if widest <= 4 {
            break;
        }
        widths[idx] -= 1;
    }

    let (tl, tr, bl, br, lt, rt, tt, bt, cross, h, v) = if ascii {
        ("+", "+", "+", "+", "+", "+", "+", "+", "+", "-", "|")
    } else {
        ("╭", "╮", "╰", "╯", "├", "┤", "┬", "┴", "┼", "─", "│")
    };

    let use_color = color && !theme.plain;
    let border_st = Style::new().fg(muted_color(theme));
    let head_st = fg(theme.accent).bold();
    let b = |s: &str| paint_if(use_color, border_st, s);
    let rule = |l: &str, m: &str, r: &str| {
        let segs: Vec<String> = widths.iter().map(|w| h.repeat(w + 2)).collect();
        b(&format!("{l}{}{r}", segs.join(m)))
    };

    let mut out = String::new();
    let _ = writeln!(out, "{}", rule(tl, tt, tr));

    if !headers.is_empty() {
        let bar = b(v);
        out.push_str(&bar);
        for (c, &w) in widths.iter().enumerate() {
            let raw = headers.get(c).copied().unwrap_or("");
            let (cell, cw) = clamp_cell(raw, w, ascii);
            let pad = " ".repeat(w.saturating_sub(cw));
            let styled = paint_if(use_color, head_st, &cell);
            let _ = write!(out, " {styled}{pad} {bar}");
        }
        out.push('\n');
        let _ = writeln!(out, "{}", rule(lt, cross, rt));
    }

    let bar = b(v);
    for row in rows {
        out.push_str(&bar);
        for (c, &w) in widths.iter().enumerate() {
            let raw = row.get(c).map_or("", String::as_str);
            let (cell, cw) = clamp_cell(raw, w, ascii);
            let pad = " ".repeat(w.saturating_sub(cw));
            let _ = write!(out, " {cell}{pad} {bar}");
        }
        out.push('\n');
    }
    let _ = writeln!(out, "{}", rule(bl, bt, br));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_map_to_colors_and_mono_has_none() {
        let tokyo =
            Theme::builtin("tokyo-night").map(|t| Look::from_theme_with_color(&t, false, true));
        let tokyo = tokyo.unwrap_or_else(|_| Look::plain(false));
        assert_eq!(
            tokyo.command,
            Style::new().fg(Color::Rgb(0x9e, 0xce, 0x6a)).bold()
        );
        assert_eq!(tokyo.invalid, Style::new().fg(Color::Rgb(0xf7, 0x76, 0x8e)));
        assert_eq!(
            tokyo.sub,
            Style::new().fg(Color::Rgb(0x7a, 0xa2, 0xf7)).bold()
        );
        assert_ne!(
            tokyo.command, tokyo.sub,
            "command and subcommand must differ"
        );

        let mono = Theme::mono().map(|t| Look::from_theme_with_color(&t, true, true));
        let mono = mono.unwrap_or_else(|_| Look::plain(true));
        assert_eq!(mono, Look::plain(true));
        assert!(mono.command.is_bold && mono.command.foreground.is_none());
        assert!(mono.invalid.foreground.is_none());
    }

    #[test]
    fn light_theme_avoids_low_contrast_yellow_and_dark_gray() -> anyhow::Result<()> {
        let light = Theme::builtin("solarized-light")?;
        let look = Look::from_theme_with_color(&light, false, true);
        assert_ne!(look.string.foreground, Some(Color::Yellow));
        assert_ne!(look.comment.foreground, Some(Color::DarkGray));
        assert_ne!(look.hint.foreground, Some(Color::DarkGray));
        let menu = look.menu_text_style();
        assert_ne!(menu.text_style, Style::new());
        assert!(menu.selected_text_style.is_bold);
        Ok(())
    }

    #[test]
    fn exit_badges_decode_macos_signals() {
        assert_eq!(format_exit_badge(0), "0");
        assert_eq!(format_exit_badge(1), "1");
        assert_eq!(format_exit_badge(129), "SIGHUP");
        assert_eq!(format_exit_badge(130), "SIGINT");
        assert_eq!(format_exit_badge(131), "SIGQUIT");
        assert_eq!(format_exit_badge(134), "SIGABRT");
        assert_eq!(format_exit_badge(137), "SIGKILL");
        assert_eq!(format_exit_badge(138), "SIGBUS");
        assert_eq!(format_exit_badge(139), "SIGSEGV");
        assert_eq!(format_exit_badge(141), "SIGPIPE");
        assert_eq!(format_exit_badge(142), "SIGALRM");
        assert_eq!(format_exit_badge(143), "SIGTERM");
        assert_eq!(format_exit_badge(146), "SIGTSTP");
        assert_eq!(format_exit_badge(140), "140");
    }

    #[test]
    fn diagnostics_and_tables_render_cleanly() -> anyhow::Result<()> {
        let theme = Theme::builtin("tokyo-night")?;
        assert_eq!(format_error(&theme, true, false, "boom"), "[error] boom");
        assert_eq!(
            format_warn(&theme, false, false, "careful"),
            "⚠ warn: careful"
        );
        assert_eq!(format_hint(&theme, true, false, "try -v"), "> hint: try -v");
        assert_eq!(format_ok(&theme, false, false, "saved"), "✓ saved");

        let err = rushy_core::Error::ParseAt {
            msg: "unexpected `)`".to_owned(),
            span: rushy_core::Span {
                offset: 9,
                len: 1,
                line: 1,
                col: 10,
            },
            hint: Some("quote it".to_owned()),
        };
        let diag = format_syntax_error(&theme, false, true, &err, "echo foo )", Some("t.xsh"));
        assert!(
            diag.contains("✗ error:") && diag.contains("t.xsh:1:10") && diag.contains("▸ hint:")
        );

        let sw = swatch(Ui::Rgb(0x7a, 0xa2, 0xf7));
        assert_eq!(vis_width(&sw), 2);
        assert_eq!(swatch(Ui::Reset), "  ");

        let tbl = render_table_with_opts(
            &theme,
            false,
            false,
            60,
            &["Theme", "Swatch"],
            &[vec!["tokyo-night".into(), sw]],
        );
        assert!(tbl.contains("╭─────────────┬────────╮"), "{tbl}");
        assert!(tbl.contains("│ tokyo-night │"), "{tbl}");
        Ok(())
    }
}
