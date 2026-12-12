//! The bottom status bar.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::prompt::{display_width, truncate};
use crate::theme::Theme;

/// State of the AI layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AiState {
    /// No provider is configured.
    #[default]
    Off,
    /// A provider is configured.
    Ready(String),
    /// A request is running.
    Busy(String),
    /// The last request failed.
    Failed(String),
}

impl AiState {
    fn text(&self) -> String {
        match self {
            Self::Off => "ai: off".into(),
            Self::Ready(p) => format!("ai: {p}"),
            Self::Busy(p) => format!("ai: {p} ..."),
            Self::Failed(p) => format!("ai: {p} error"),
        }
    }
}

/// Everything the status bar shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusInfo {
    /// Session name.
    pub session: String,
    /// 1-based active window (fallback when `windows` is empty).
    pub window: usize,
    /// Window list as `(index, title, active)` entries (e.g. `1:main 2:logs`).
    pub windows: Vec<(usize, String, bool)>,
    /// Focused pane label, such as `%3`.
    pub pane: String,
    /// Number of active bundles.
    pub bundles: usize,
    /// AI state.
    pub ai: AiState,
    /// Whether the multiplexer prefix key is armed (`[PREFIX]` pill).
    pub prefix_armed: bool,
    /// Clock text such as `14:05`.
    pub clock: String,
}

/// The local time as `HH:MM`.
#[must_use]
pub fn clock_now() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

fn take_prefix(text: &str, max_cols: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|&c| {
            let w = display_width(c.encode_utf8(&mut [0u8; 4]));
            used += w;
            used <= max_cols
        })
        .collect()
}

struct BarStyles {
    base: Style,
    badge: Style,
    prefix: Style,
    active_win: Style,
    dim: Style,
    clock: Style,
}

impl BarStyles {
    fn new(theme: &Theme) -> Self {
        let base = if theme.plain {
            theme.focus()
        } else {
            Style::default().fg(theme.foreground).bg(theme.background)
        };
        let badge = if theme.plain {
            base.add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(theme.background)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        };
        let prefix = if theme.plain {
            base.add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        };
        let active_win = if theme.plain {
            base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default()
                .fg(theme.accent)
                .bg(theme.background)
                .add_modifier(Modifier::BOLD)
        };
        let dim = if theme.plain {
            base.add_modifier(Modifier::DIM)
        } else {
            theme.muted()
        };
        let clock = if theme.plain {
            base
        } else {
            theme.style(theme.foreground).add_modifier(Modifier::BOLD)
        };
        Self {
            base,
            badge,
            prefix,
            active_win,
            dim,
            clock,
        }
    }

    fn ai(&self, theme: &Theme, ai: &AiState) -> Style {
        match ai {
            AiState::Off => self.dim,
            AiState::Ready(_) if theme.plain => self.base,
            AiState::Ready(_) => theme.style(theme.success),
            AiState::Busy(_) | AiState::Failed(_) if theme.plain => {
                self.base.add_modifier(Modifier::BOLD)
            }
            AiState::Busy(_) => theme.style(theme.accent).add_modifier(Modifier::BOLD),
            AiState::Failed(_) => theme.style(theme.error).add_modifier(Modifier::BOLD),
        }
    }
}

fn fit_left_spans(
    left: Vec<(String, Style)>,
    room: usize,
    ascii: bool,
    bar_base: Style,
) -> Vec<Span<'static>> {
    let left_w: usize = left.iter().map(|(t, _)| display_width(t)).sum();
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(left.len() + 2);
    if left_w <= room {
        for (text, style) in left {
            spans.push(Span::styled(text, style));
        }
        let pad = room - left_w;
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bar_base));
        }
        return spans;
    }

    let mark = if ascii { "~" } else { "…" };
    let limit = room.saturating_sub(1);
    let mut used = 0;
    for (text, style) in left {
        let w = display_width(&text);
        if used + w <= limit {
            spans.push(Span::styled(text, style));
            used += w;
        } else {
            let prefix = take_prefix(&text, limit.saturating_sub(used));
            let pw = display_width(&prefix);
            if pw > 0 {
                spans.push(Span::styled(prefix, style));
                used += pw;
            }
            if room > 0 {
                spans.push(Span::styled(mark.to_owned(), style));
                used += 1;
            }
            break;
        }
    }
    let pad = room.saturating_sub(used);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bar_base));
    }
    spans
}

/// Renders the bar into one line of exactly `width` columns with per-segment
/// styling.
///
/// The clock is right-pinned and always kept when it fits; left-hand segments
/// are truncated first.
#[must_use]
pub fn render_status(theme: &Theme, info: &StatusInfo, width: u16, ascii: bool) -> Line<'static> {
    let width = usize::from(width);
    if width == 0 {
        return Line::default();
    }

    let styles = BarStyles::new(theme);
    let sep = if ascii { " | " } else { " │ " };
    let mut left: Vec<(String, Style)> = vec![(format!("[{}]", info.session), styles.badge)];
    if info.prefix_armed {
        left.push((" ".to_owned(), styles.base));
        left.push(("[PREFIX]".to_owned(), styles.prefix));
    }
    if !info.windows.is_empty() {
        left.push((" ".to_owned(), styles.base));
        for (i, (idx, title, active)) in info.windows.iter().enumerate() {
            if i > 0 {
                left.push((" ".to_owned(), styles.base));
            }
            let label = if title.is_empty() {
                format!("{idx}")
            } else {
                format!("{idx}:{title}")
            };
            let style = if *active {
                styles.active_win
            } else {
                styles.dim
            };
            left.push((label, style));
        }
    } else if info.window > 0 {
        left.push((" ".to_owned(), styles.base));
        left.push((format!("win {}", info.window), styles.active_win));
    }
    if !info.pane.is_empty() {
        left.push((" ".to_owned(), styles.base));
        left.push((format!("pane {}", info.pane), styles.dim));
    }
    left.push((sep.to_owned(), styles.dim));
    left.push((format!("bundles {}", info.bundles), styles.dim));
    left.push((sep.to_owned(), styles.dim));
    left.push((info.ai.text(), styles.ai(theme, &info.ai)));

    let right_text = format!(" {} ", info.clock);
    let right_w = display_width(&right_text);
    if width <= right_w {
        let mut clipped = truncate(&right_text, width, ascii);
        let pad = width.saturating_sub(display_width(&clipped));
        if pad > 0 {
            clipped.push_str(&" ".repeat(pad));
        }
        return Line::from(vec![Span::styled(clipped, styles.clock)]);
    }

    let mut spans = fit_left_spans(left, width - right_w, ascii, styles.base);
    spans.push(Span::styled(right_text, styles.clock));
    Line::from(spans)
}
