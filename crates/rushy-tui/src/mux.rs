//! Drawing multiplexer sessions: pane borders, focus, scrollback, help
//! overlay, and terminal screen contents.

use std::collections::HashMap;
use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect as UiRect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use rushy_pty::{PaneId, PaneView, Rect, View};

use crate::prompt::{display_width, truncate};
use crate::status::{StatusInfo, render_status};
use crate::theme::Theme;

const SCROLLBACK_LEN: usize = 2_000;

const ASCII_BORDER: border::Set = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

/// How to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Plain ASCII borders, no decorative glyphs (screen-reader mode).
    pub ascii: bool,
    /// Reserve and draw the status bar.
    pub status_bar: bool,
}

/// The pane area `(cols, rows)` for a terminal of `term`, leaving a row for the status bar.
#[must_use]
pub fn pane_area(term: (u16, u16), status_bar: bool) -> (u16, u16) {
    (term.0, term.1.saturating_sub(u16::from(status_bar)).max(1))
}

/// Client-side copies of every visible pane's screen with scrollback history.
#[derive(Default)]
pub struct Screens {
    parsers: HashMap<PaneId, vt100::Parser>,
}

impl std::fmt::Debug for Screens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screens")
            .field("panes", &self.parsers.len())
            .finish()
    }
}

impl Screens {
    /// Empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the set match `view`: new panes get a screen sized to their
    /// border-inner area with 2,000 lines of scrollback, existing ones resize,
    /// and missing ones are dropped.
    pub fn sync(&mut self, view: &View) {
        self.parsers
            .retain(|id, _| view.panes.iter().any(|p| p.id == *id));
        for p in &view.panes {
            let inner = p.rect.inner();
            // `vt100` 0.15 panics when a line wraps on a one-row screen;
            // the server never makes a pane smaller than 2 x 2 either.
            let (rows, cols) = (inner.height.max(2), inner.width.max(2));
            self.parsers
                .entry(p.id)
                .and_modify(|s| {
                    if s.screen().size() != (rows, cols) {
                        s.set_size(rows, cols);
                    }
                })
                .or_insert_with(|| vt100::Parser::new(rows, cols, SCROLLBACK_LEN));
        }
    }

    /// Replaces a pane's screen with a server snapshot (escape sequences).
    pub fn snapshot(&mut self, id: PaneId, bytes: &[u8]) {
        if let Some(s) = self.parsers.get_mut(&id) {
            let (rows, cols) = s.screen().size();
            *s = vt100::Parser::new(rows, cols, SCROLLBACK_LEN);
            s.process(bytes);
        }
    }

    /// Feeds incremental output.
    pub fn output(&mut self, id: PaneId, bytes: &[u8]) {
        if let Some(s) = self.parsers.get_mut(&id) {
            s.process(bytes);
        }
    }

    /// Current scrollback offset (lines above the live viewport) for `id`.
    #[must_use]
    pub fn scroll_offset(&self, id: PaneId) -> usize {
        self.parsers.get(&id).map_or(0, |s| s.screen().scrollback())
    }

    /// Whether `id` is currently viewing scrollback history.
    #[must_use]
    pub fn is_scrolled(&self, id: PaneId) -> bool {
        self.scroll_offset(id) > 0
    }

    /// Scrolls `id` up into scrollback history by `lines`, returning the
    /// resulting clamped scrollback offset.
    pub fn scroll_up(&mut self, id: PaneId, lines: usize) -> usize {
        if let Some(s) = self.parsers.get_mut(&id) {
            let target = s.screen().scrollback().saturating_add(lines);
            s.set_scrollback(target);
            return s.screen().scrollback();
        }
        0
    }

    /// Scrolls `id` down toward the live viewport by `lines`, returning the
    /// resulting scrollback offset.
    pub fn scroll_down(&mut self, id: PaneId, lines: usize) -> usize {
        if let Some(s) = self.parsers.get_mut(&id) {
            let target = s.screen().scrollback().saturating_sub(lines);
            s.set_scrollback(target);
            return s.screen().scrollback();
        }
        0
    }

    /// Returns `id` to the live bottom viewport (`scroll_offset == 0`).
    pub fn reset_scroll(&mut self, id: PaneId) {
        if let Some(s) = self.parsers.get_mut(&id) {
            s.set_scrollback(0);
        }
    }

    /// Plain text of a pane's screen.
    #[must_use]
    pub fn contents(&self, id: PaneId) -> Option<String> {
        self.parsers.get(&id).map(|s| s.screen().contents())
    }
}

fn convert_fg(c: vt100::Color, theme: &Theme) -> Color {
    match c {
        vt100::Color::Default => theme.foreground,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn convert_bg(c: vt100::Color, theme: &Theme) -> Color {
    match c {
        vt100::Color::Default => theme.background,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn ui_rect(r: Rect) -> UiRect {
    UiRect::new(r.x, r.y, r.width, r.height)
}

fn shorten_cwd(cwd: &str, max_cols: usize, ascii: bool) -> String {
    let tilde = if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        if cwd == home {
            "~".to_owned()
        } else if let Some(rest) = cwd.strip_prefix(&home)
            && rest.starts_with('/')
        {
            format!("~{rest}")
        } else {
            cwd.to_owned()
        }
    } else {
        cwd.to_owned()
    };

    if display_width(&tilde) <= max_cols {
        return tilde;
    }
    if max_cols == 0 {
        return String::new();
    }
    let mark = if ascii { '~' } else { '…' };
    let target = max_cols.saturating_sub(1);
    let mut used = 0;
    let mut tail: Vec<char> = tilde
        .chars()
        .rev()
        .take_while(|&c| {
            used += display_width(c.encode_utf8(&mut [0u8; 4]));
            used <= target
        })
        .collect();
    tail.push(mark);
    tail.into_iter().rev().collect()
}

fn pane_title(p: &PaneView, zoomed: bool, scroll_offset: usize, width: u16, ascii: bool) -> String {
    let mut suffix = String::new();
    if zoomed {
        suffix.push_str(" [ZOOM]");
    }
    if scroll_offset > 0 {
        let _ = write!(suffix, " [SCROLL +{scroll_offset}]");
    }
    if p.focused {
        suffix.push_str(if ascii { " [active]" } else { " ●" });
    }

    let id_str = p.id.to_string();
    let fixed_w = 2 + display_width(&id_str) + display_width(&suffix);
    let avail = usize::from(width.saturating_sub(2)).saturating_sub(fixed_w);

    let title = p.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cwd = p.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let label = if avail > 2 {
        let budget = avail - 1;
        match (title, cwd) {
            (Some(t), Some(c)) => {
                let short_c = shorten_cwd(c, budget, ascii);
                if t == c || t == short_c {
                    short_c
                } else {
                    let combined = format!("{t} {short_c}");
                    if display_width(&combined) <= budget {
                        combined
                    } else {
                        truncate(t, budget, ascii)
                    }
                }
            }
            (Some(t), None) => truncate(t, budget, ascii),
            (None, Some(c)) => shorten_cwd(c, budget, ascii),
            (None, None) => String::new(),
        }
    } else {
        String::new()
    };

    if label.is_empty() {
        format!(" {id_str}{suffix} ")
    } else {
        format!(" {id_str} {label}{suffix} ")
    }
}

fn blit(buf: &mut Buffer, area: UiRect, screen: &vt100::Screen, theme: &Theme) {
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let Some(dst) = buf.cell_mut((area.x + col, area.y + row)) else {
                continue;
            };
            if cell.has_contents() {
                let text = cell.contents();
                dst.set_symbol(if text.is_empty() { " " } else { &text });
            } else {
                dst.set_symbol(" ");
            }
            let mut style = Style::default();
            if !theme.plain {
                style = style
                    .fg(convert_fg(cell.fgcolor(), theme))
                    .bg(convert_bg(cell.bgcolor(), theme));
            }
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse() {
                style = style.add_modifier(Modifier::REVERSED);
            }
            dst.set_style(style);
        }
    }
}

fn draw_pane(
    f: &mut Frame<'_>,
    p: &PaneView,
    screens: &Screens,
    theme: &Theme,
    opts: Options,
    zoomed: bool,
    single_pane: bool,
) {
    // The view may describe a larger terminal than the frame (the client
    // shrank and the server's new layout has not arrived yet): clip.
    let area = ui_rect(p.rect).intersection(f.area());
    if area.is_empty() {
        return;
    }
    let scroll_offset = screens.scroll_offset(p.id);
    let borderless = single_pane && !zoomed && !opts.ascii && scroll_offset == 0;
    let inner = if borderless {
        area
    } else {
        let title = pane_title(p, zoomed, scroll_offset, area.width, opts.ascii);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .style(theme.text())
            .border_style(if p.focused {
                theme.focus()
            } else {
                theme.style(theme.foreground)
            });
        if opts.ascii {
            block = block.border_set(ASCII_BORDER);
        }
        let inner = block.inner(area);
        f.render_widget(block, area);
        inner
    };
    if let Some(parser) = screens.parsers.get(&p.id) {
        blit(f.buffer_mut(), inner, parser.screen(), theme);
        if p.focused && scroll_offset == 0 && !parser.screen().hide_cursor() {
            let (row, col) = parser.screen().cursor_position();
            if col < inner.width && row < inner.height {
                f.set_cursor_position((inner.x + col, inner.y + row));
            }
        }
    }
}

/// Draws all panes of `view`, then the status bar on the last row.
///
/// A single unsplit, unzoomed, non-scrolled pane is drawn borderless unless
/// `opts.ascii` (screen-reader mode) is enabled.
pub fn draw(
    f: &mut Frame<'_>,
    view: &View,
    screens: &Screens,
    theme: &Theme,
    status: Option<&StatusInfo>,
    opts: Options,
) {
    let area = f.area();
    f.render_widget(Block::default().style(theme.text()), area);
    let zoomed = view
        .windows
        .iter()
        .find(|w| w.active)
        .is_some_and(|w| w.zoomed);
    let single_pane = view.panes.len() == 1;
    for p in &view.panes {
        draw_pane(f, p, screens, theme, opts, zoomed, single_pane);
    }
    if let (true, Some(info)) = (opts.status_bar, status) {
        let bar = UiRect::new(
            area.x,
            area.y + area.height.saturating_sub(1),
            area.width,
            1,
        );
        f.render_widget(
            Paragraph::new(render_status(theme, info, area.width, opts.ascii)),
            bar,
        );
    }
}

const HELP_BINDINGS: &[(&str, &str)] = &[
    ("%", "Split pane horizontally (side by side)"),
    ("\"", "Split pane vertically (top / bottom)"),
    ("h / j / k / l", "Move focus (or Arrow keys)"),
    ("Ctrl + Arrows", "Resize focused pane"),
    ("z", "Toggle pane zoom [ZOOM]"),
    ("{ / }", "Swap focused pane"),
    ("x", "Close focused pane"),
    ("c", "New window"),
    ("n / p", "Next / previous window"),
    ("0 - 9", "Select window by number"),
    (",", "Rename current window"),
    ("&", "Close current window"),
    ("[ / PgUp", "Enter scrollback mode (q / Esc to exit)"),
    ("d", "Detach from session"),
    ("?", "Toggle this help overlay"),
];

/// Renders a centered multiplexer keybinding help overlay (`<prefix> ?`).
pub fn render_help_overlay(f: &mut Frame<'_>, prefix: &str, theme: &Theme, ascii: bool) {
    let area = f.area();
    let max_w = area.width.saturating_sub(4).clamp(24, 62).min(area.width);
    let want_h = u16::try_from(HELP_BINDINGS.len() + 2).unwrap_or(20);
    let max_h = want_h.min(area.height);
    if max_w < 4 || max_h < 3 {
        return;
    }
    let rect = UiRect::new(
        area.x + area.width.saturating_sub(max_w) / 2,
        area.y + area.height.saturating_sub(max_h) / 2,
        max_w,
        max_h,
    );
    f.render_widget(Clear, rect);
    let title = format!(" Mux keybindings (prefix: {prefix}) ");
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title_top(Line::from(title))
        .title_bottom(Line::from(Span::styled(
            " Press any key to close ",
            theme.muted(),
        )))
        .border_style(theme.focus())
        .style(theme.text());
    if ascii {
        block = block.border_set(ASCII_BORDER);
    }
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.is_empty() {
        return;
    }

    let key_style = if theme.plain {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        theme.style(theme.accent).add_modifier(Modifier::BOLD)
    };
    let desc_style = theme.text();
    let lines: Vec<Line<'static>> = HELP_BINDINGS
        .iter()
        .take(usize::from(inner.height))
        .map(|(key, desc)| {
            Line::from(vec![
                Span::styled(format!(" {key:<15}"), key_style),
                Span::styled((*desc).to_owned(), desc_style),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}
