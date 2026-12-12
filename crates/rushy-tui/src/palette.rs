//! `Ctrl-K` command palette and `Ctrl-R` history picker: fuzzy-searchable list
//! with full query line editing, match highlighting, and smooth scrolling.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::MoveUp;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, size,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use rushy_history::fuzzy::{self, RankedMatch};

use crate::prompt::{display_width, truncate};
use crate::theme::Theme;

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A shell built-in.
    Builtin,
    /// An installed bundle.
    Bundle,
    /// An alias.
    Alias,
    /// A theme.
    Theme,
    /// An AI action.
    Ai,
    /// A recent command.
    History,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Bundle => "bundle",
            Self::Alias => "alias",
            Self::Theme => "theme",
            Self::Ai => "ai",
            Self::History => "history",
        }
    }
}

/// One palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Category.
    pub kind: Kind,
    /// Text shown and searched.
    pub label: String,
    /// Secondary text, also searched.
    pub detail: String,
    /// Text to run or insert on selection.
    pub insert: String,
}

/// AI actions always offered by the palette.
pub const AI_ACTIONS: &[(&str, &str, &str)] = &[
    ("ai: command from description", "Ctrl-Space", "ai suggest "),
    ("ai: agent for a goal", "Ctrl-Shift-Space", "ai agent "),
    ("ai: agent on autopilot", "Alt-A", "ai agent --auto "),
    ("ai: explain a command", "xsh ai explain", "ai explain "),
    ("ai: fix the last failed command", "xsh ai fix", "ai fix"),
];

/// Builds the item list from the shell's current state.
#[must_use]
pub fn items(
    builtins: &[(&str, &str)],
    bundles: &[String],
    aliases: &BTreeMap<String, String>,
    themes: &[String],
    history: &[String],
) -> Vec<Item> {
    let mut out = Vec::new();
    out.extend(builtins.iter().map(|(n, d)| Item {
        kind: Kind::Builtin,
        label: (*n).to_owned(),
        detail: (*d).to_owned(),
        insert: (*n).to_owned(),
    }));
    out.extend(bundles.iter().map(|b| Item {
        kind: Kind::Bundle,
        label: b.clone(),
        detail: "bundle info".to_owned(),
        insert: format!("bundle info {b}"),
    }));
    out.extend(aliases.iter().map(|(k, v)| Item {
        kind: Kind::Alias,
        label: k.clone(),
        detail: v.clone(),
        insert: k.clone(),
    }));
    out.extend(themes.iter().map(|t| Item {
        kind: Kind::Theme,
        label: t.clone(),
        detail: "switch theme".to_owned(),
        insert: format!("theme {t}"),
    }));
    out.extend(AI_ACTIONS.iter().map(|(l, d, i)| Item {
        kind: Kind::Ai,
        label: (*l).to_owned(),
        detail: (*d).to_owned(),
        insert: (*i).to_owned(),
    }));
    out.extend(history.iter().rev().map(|h| Item {
        kind: Kind::History,
        label: h.clone(),
        detail: String::new(),
        insert: h.clone(),
    }));
    out
}

/// What a key press did to the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing to report.
    None,
    /// Close without choosing (`Esc`, `Ctrl-C`, `Ctrl-K`).
    Close,
    /// An item was chosen to run (`Enter` by default).
    Choose(Item),
    /// An item was chosen to insert into the editor (`Tab` by default).
    Edit(Item),
}

impl Action {
    /// Converts a terminal palette action into a [`PaletteOutcome`], returning
    /// `None` when the palette should remain open.
    #[must_use]
    pub fn into_outcome(self) -> Option<PaletteOutcome> {
        match self {
            Self::None => None,
            Self::Close => Some(PaletteOutcome::Cancelled),
            Self::Choose(item) => Some(PaletteOutcome::Run(item.insert)),
            Self::Edit(item) => Some(PaletteOutcome::Edit(item.insert)),
        }
    }
}

/// Outcome of running an interactive palette or history search session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteOutcome {
    /// Execute the selected command immediately.
    Run(String),
    /// Place the selected command into the line editor for further editing.
    Edit(String),
    /// The user dismissed the palette without selecting an item.
    Cancelled,
}

/// Runs `palette` interactively and returns a [`PaletteOutcome`].
///
/// With `inline` (and when the terminal has at least 14 rows), the picker
/// renders in a 12-row full-width inline viewport under the prompt; otherwise
/// it uses the alternate screen.
///
/// # Errors
///
/// Fails on terminal I/O errors.
pub fn run_palette_action(
    palette: Palette,
    theme: &Theme,
    inline: bool,
) -> io::Result<PaletteOutcome> {
    fn run(palette: Palette, theme: &Theme, inline: bool) -> io::Result<PaletteOutcome> {
        let mut term = if inline {
            println!();
            Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Inline(12),
                },
            )?
        } else {
            execute!(io::stdout(), EnterAlternateScreen)?;
            Terminal::new(CrosstermBackend::new(io::stdout()))?
        };
        let mut pal = palette.with_inline(inline);
        let outcome = loop {
            term.draw(|f| pal.render(f, f.area(), theme))?;
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                if let Some(done) = pal.on_key(k).into_outcome() {
                    break done;
                }
            }
        };
        if inline {
            term.clear()?;
        }
        Ok(outcome)
    }

    let rows = size().map_or(24, |(_, r)| r);
    let use_inline = inline && rows >= 14;
    enable_raw_mode()?;
    let result = run(palette, theme, use_inline);
    let restored = if use_inline {
        execute!(io::stdout(), MoveUp(1))
    } else {
        execute!(io::stdout(), LeaveAlternateScreen)
    };
    disable_raw_mode()?;
    restored?;
    result
}

/// Runs `palette` interactively and returns the chosen string for either
/// [`PaletteOutcome::Run`] or [`PaletteOutcome::Edit`], or `None` if cancelled.
///
/// # Errors
///
/// Fails on terminal I/O errors.
pub fn run_palette(palette: Palette, theme: &Theme, inline: bool) -> io::Result<Option<String>> {
    match run_palette_action(palette, theme, inline)? {
        PaletteOutcome::Run(s) | PaletteOutcome::Edit(s) => Ok(Some(s)),
        PaletteOutcome::Cancelled => Ok(None),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteMode {
    Command,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnterBehavior {
    Run,
    Edit,
}

/// Palette state.
#[derive(Debug, Clone)]
pub struct Palette {
    items: Vec<Item>,
    haystack: Vec<String>,
    query: String,
    cursor: usize,
    matches: Vec<RankedMatch>,
    selected: usize,
    scroll_offset: Cell<usize>,
    viewport_height: Cell<usize>,
    title: String,
    show_kind_col: bool,
    mode: PaletteMode,
    inline: bool,
    enter_behavior: EnterBehavior,
}

impl Palette {
    /// A palette over `items`.
    #[must_use]
    pub fn new(items: Vec<Item>) -> Self {
        let haystack = items
            .iter()
            .map(|i| {
                if i.detail.is_empty() {
                    i.label.clone()
                } else {
                    format!("{} {}", i.label, i.detail)
                }
            })
            .collect();
        let mut p = Self {
            items,
            haystack,
            query: String::new(),
            cursor: 0,
            matches: Vec::new(),
            selected: 0,
            scroll_offset: Cell::new(0),
            viewport_height: Cell::new(8),
            title: " Command palette ".to_owned(),
            show_kind_col: true,
            mode: PaletteMode::Command,
            inline: false,
            enter_behavior: EnterBehavior::Run,
        };
        p.refresh();
        p
    }

    /// Sets the title shown on the frame.
    #[must_use]
    pub fn with_title(mut self, title: &str) -> Self {
        self.title = format!(" {title} ");
        self
    }

    /// Seeds the query box with initial text and places the cursor at the end.
    #[must_use]
    pub fn with_initial_query(mut self, query: &str) -> Self {
        query.clone_into(&mut self.query);
        self.cursor = self.query.len();
        self.refresh();
        self
    }

    /// Controls whether the 8-column category tag (`builtin`, `history`, …) is
    /// rendered on each row.
    #[must_use]
    pub fn with_kind_col(mut self, show: bool) -> Self {
        self.show_kind_col = show;
        self
    }

    /// Configures `Ctrl-R` history search mode: hides the redundant kind column
    /// and updates footer hints for history cycling.
    #[must_use]
    pub fn with_history_mode(mut self, enabled: bool) -> Self {
        self.mode = if enabled {
            PaletteMode::History
        } else {
            PaletteMode::Command
        };
        self.show_kind_col = !enabled;
        self
    }

    /// Hints that the palette is rendered inside a compact inline viewport
    /// (uses full width and height without centering margins).
    #[must_use]
    pub fn with_inline(mut self, inline: bool) -> Self {
        self.inline = inline;
        self
    }

    /// Swaps `Enter` and `Tab` actions: when `true`, `Enter` returns
    /// [`Action::Edit`] and `Tab` returns [`Action::Choose`].
    #[must_use]
    pub fn with_enter_edits(mut self, enter_edits: bool) -> Self {
        self.enter_behavior = if enter_edits {
            EnterBehavior::Edit
        } else {
            EnterBehavior::Run
        };
        self
    }

    fn refresh(&mut self) {
        self.matches = fuzzy::rank_with_indices(&self.query, &self.haystack);
        self.selected = 0;
        self.scroll_offset.set(0);
    }

    fn sync_scroll(&self, height: usize) -> usize {
        let height = height.max(1);
        self.viewport_height.set(height);
        let mut offset = self.scroll_offset.get();
        if self.selected < offset {
            offset = self.selected;
        } else if self.selected >= offset + height {
            offset = self.selected + 1 - height;
        }
        let max_offset = self.matches.len().saturating_sub(height);
        offset = offset.min(max_offset);
        self.scroll_offset.set(offset);
        offset
    }

    fn prev_char_boundary(&self, pos: usize) -> usize {
        self.query
            .get(..pos)
            .and_then(|s| s.char_indices().next_back())
            .map_or(0, |(i, _)| i)
    }

    fn next_char_boundary(&self, pos: usize) -> usize {
        self.query
            .get(pos..)
            .and_then(|s| s.chars().next())
            .map_or(self.query.len(), |c| pos + c.len_utf8())
    }

    /// Current query text.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Current UTF-8 byte offset of the edit cursor within [`Palette::query`].
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Zero-based index of the currently highlighted match.
    #[must_use]
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Zero-based index of the first visible match row in the viewport.
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset.get()
    }

    /// Number of currently matching items.
    #[must_use]
    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Total number of items in the palette.
    #[must_use]
    pub fn total_count(&self) -> usize {
        self.items.len()
    }

    /// Matching items, best first.
    #[must_use]
    pub fn visible(&self) -> Vec<&Item> {
        self.matches
            .iter()
            .filter_map(|m| self.items.get(m.index))
            .collect()
    }

    /// The highlighted item.
    #[must_use]
    pub fn current(&self) -> Option<&Item> {
        self.matches
            .get(self.selected)
            .and_then(|m| self.items.get(m.index))
    }

    fn select_item(&self, primary: bool) -> Option<Action> {
        let item = self.current()?.clone();
        let enter_edits = self.enter_behavior == EnterBehavior::Edit;
        let edit = if primary { enter_edits } else { !enter_edits };
        Some(if edit {
            Action::Edit(item)
        } else {
            Action::Choose(item)
        })
    }

    fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prefix = &self.query[..self.cursor];
        let trimmed = prefix.trim_end_matches(char::is_whitespace);
        let word_start = trimmed.rfind(char::is_whitespace).map_or(0, |idx| {
            idx + trimmed[idx..].chars().next().map_or(1, char::len_utf8)
        });
        self.query.drain(word_start..self.cursor);
        self.cursor = word_start;
        self.refresh();
    }

    fn handle_edit_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Left => self.cursor = self.prev_char_boundary(self.cursor),
            KeyCode::Right => self.cursor = self.next_char_boundary(self.cursor),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.query.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.query.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                let prev = self.prev_char_boundary(self.cursor);
                self.query.drain(prev..self.cursor);
                self.cursor = prev;
                self.refresh();
            }
            KeyCode::Delete if self.cursor < self.query.len() => {
                let next = self.next_char_boundary(self.cursor);
                self.query.drain(self.cursor..next);
                self.refresh();
            }
            KeyCode::Char('d') if ctrl && self.cursor < self.query.len() => {
                let next = self.next_char_boundary(self.cursor);
                self.query.drain(self.cursor..next);
                self.refresh();
            }
            KeyCode::Char('w') if ctrl => self.delete_word_backward(),
            KeyCode::Char('u') if ctrl && self.cursor > 0 => {
                self.query.drain(..self.cursor);
                self.cursor = 0;
                self.refresh();
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.query.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                self.refresh();
            }
            _ => {}
        }
    }

    /// Handles one key press.
    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => Action::Close,
            KeyCode::Char('c' | 'k') if ctrl => Action::Close,
            KeyCode::Enter => self.select_item(true).unwrap_or(Action::Close),
            KeyCode::Tab => self.select_item(false).unwrap_or(Action::None),
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.sync_scroll(self.viewport_height.get());
                Action::None
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.matches.len().saturating_sub(1));
                self.sync_scroll(self.viewport_height.get());
                Action::None
            }
            KeyCode::PageUp => {
                let step = self.viewport_height.get().max(1);
                self.selected = self.selected.saturating_sub(step);
                self.sync_scroll(step);
                Action::None
            }
            KeyCode::PageDown => {
                let step = self.viewport_height.get().max(1);
                self.selected = self
                    .selected
                    .saturating_add(step)
                    .min(self.matches.len().saturating_sub(1));
                self.sync_scroll(step);
                Action::None
            }
            KeyCode::Char('p') if ctrl => self.on_key(KeyEvent::from(KeyCode::Up)),
            KeyCode::Char('n') if ctrl => self.on_key(KeyEvent::from(KeyCode::Down)),
            KeyCode::Char('r') if ctrl => {
                if !self.matches.is_empty() {
                    self.selected = (self.selected + 1) % self.matches.len();
                    self.sync_scroll(self.viewport_height.get());
                }
                Action::None
            }
            _ => {
                self.handle_edit_key(key);
                Action::None
            }
        }
    }

    fn footer_hints(&self) -> &'static str {
        match (self.mode, self.enter_behavior) {
            (PaletteMode::History, EnterBehavior::Run) => {
                " Enter: run  Tab: edit  Ctrl-R: next  Esc: cancel "
            }
            (PaletteMode::History, EnterBehavior::Edit) => {
                " Enter: edit  Tab: run  Ctrl-R: next  Esc: cancel "
            }
            (PaletteMode::Command, EnterBehavior::Run) => " Enter: run  Tab: edit  Esc: cancel ",
            (PaletteMode::Command, EnterBehavior::Edit) => " Enter: edit  Tab: run  Esc: cancel ",
        }
    }

    fn selected_needs_preview(&self, inner_width: u16) -> Option<String> {
        let item = self.current()?;
        let kind_w = if self.show_kind_col { 8 } else { 0 };
        let detail_w = if item.detail.is_empty() {
            0
        } else {
            2 + display_width(&item.detail)
        };
        let row_w = 2 + kind_w + display_width(&item.label) + detail_w;
        if row_w > usize::from(inner_width) {
            let full = if item.detail.is_empty() {
                item.label.clone()
            } else {
                format!("{}  {}", item.label, item.detail)
            };
            Some(full)
        } else {
            None
        }
    }

    fn render_query(&self, f: &mut Frame<'_>, prompt: Rect, theme: &Theme) {
        let avail = usize::from(prompt.width.saturating_sub(2));
        let before = &self.query[..self.cursor];
        let after = &self.query[self.cursor..];
        let mut after_chars = after.chars();
        let cursor_char = after_chars.next();
        let tail = after_chars.as_str();

        // Keep the cursor visible when the query exceeds the prompt width.
        let before_w = display_width(before);
        let visible_before: String = if avail > 1 && before_w >= avail {
            let keep = avail - 1;
            let mut used = 0;
            let mut chars: Vec<char> = before
                .chars()
                .rev()
                .take_while(|&c| {
                    used += display_width(c.encode_utf8(&mut [0u8; 4]));
                    used <= keep
                })
                .collect();
            chars.reverse();
            chars.into_iter().collect()
        } else {
            before.to_owned()
        };

        let cursor_style = theme.text().add_modifier(Modifier::REVERSED);
        let cursor_text = cursor_char.map_or_else(|| " ".to_owned(), |c| c.to_string());
        let cursor_col = u16::try_from(display_width(&visible_before)).unwrap_or(0);

        let spans = vec![
            Span::styled("> ", theme.focus()),
            Span::styled(visible_before, theme.text()),
            Span::styled(cursor_text, cursor_style),
            Span::styled(tail.to_owned(), theme.text()),
        ];
        f.render_widget(Paragraph::new(Line::from(spans)), prompt);
        let cx = prompt.x.saturating_add(2).saturating_add(cursor_col);
        if cx < prompt.x.saturating_add(prompt.width) {
            f.set_cursor_position((cx, prompt.y));
        }
    }

    fn render_list(&self, f: &mut Frame<'_>, list_area: Rect, theme: &Theme) {
        if self.matches.is_empty() {
            self.viewport_height
                .set(usize::from(list_area.height).max(1));
            f.render_widget(
                Paragraph::new(Line::from(Span::styled("  No matches", theme.muted()))),
                list_area,
            );
            return;
        }
        let height = usize::from(list_area.height).max(1);
        let start = self.sync_scroll(height);
        let sel_bg = (!theme.plain && theme.selection != Color::Reset).then_some(theme.selection);
        let rows: Vec<ListItem<'_>> = self
            .matches
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .filter_map(|(vis_idx, m)| self.items.get(m.index).map(|i| (vis_idx, m, i)))
            .map(|(vis_idx, m, item)| {
                let is_selected = vis_idx == self.selected;
                let apply_bg = |mut s: Style| {
                    if is_selected && let Some(bg) = sel_bg {
                        s = s.bg(bg);
                    }
                    s
                };
                let mut spans = Vec::new();
                if self.show_kind_col {
                    spans.push(Span::styled(
                        format!("{:<8}", item.kind.tag()),
                        apply_bg(theme.style(theme.accent)),
                    ));
                }
                let label_base = apply_bg(if is_selected && sel_bg.is_some() {
                    theme.text().add_modifier(Modifier::BOLD)
                } else {
                    theme.text()
                });
                let match_style = if theme.plain {
                    label_base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    apply_bg(theme.style(theme.accent).add_modifier(Modifier::BOLD))
                };
                let label_chars = item.label.chars().count();
                spans.extend(styled_with_matches(
                    &item.label,
                    &m.positions,
                    0,
                    label_base,
                    match_style,
                ));
                if !item.detail.is_empty() {
                    let detail_base = apply_bg(theme.muted());
                    let detail_match = if theme.plain {
                        detail_base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                    } else {
                        apply_bg(theme.style(theme.accent).add_modifier(Modifier::BOLD))
                    };
                    spans.push(Span::styled("  ", detail_base));
                    spans.extend(styled_with_matches(
                        &item.detail,
                        &m.positions,
                        label_chars + 1,
                        detail_base,
                        detail_match,
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let highlight_style = sel_bg.map_or_else(|| theme.focus(), |bg| Style::default().bg(bg));
        let mut state = ListState::default().with_selected(Some(self.selected - start));
        f.render_stateful_widget(
            List::new(rows)
                .highlight_style(highlight_style)
                .highlight_symbol("> "),
            list_area,
            &mut state,
        );
    }

    /// Draws the palette inside `area`.
    ///
    /// Uses the full area when [`Palette::with_inline`] is active or when
    /// `area.height <= 14`, and a centered modal overlay on taller screens.
    pub fn render(&self, f: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let rect = if self.inline || area.height <= 14 {
            area
        } else {
            let w = area.width.saturating_sub(4).clamp(24, 96).min(area.width);
            let h = area.height.saturating_sub(2).clamp(6, 20).min(area.height);
            Rect::new(
                area.x + area.width.saturating_sub(w) / 2,
                area.y + area.height.saturating_sub(h) / 3,
                w,
                h,
            )
        };
        if rect.is_empty() {
            return;
        }
        f.render_widget(Clear, rect);
        let counter = format!(" {} / {} ", self.matches.len(), self.items.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .title_top(Line::from(self.title.as_str()))
            .title_top(Line::from(Span::styled(counter, theme.muted())).right_aligned())
            .title_bottom(Line::from(Span::styled(self.footer_hints(), theme.muted())))
            .border_style(theme.focus())
            .style(theme.text());
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        if inner.height == 0 || inner.width == 0 {
            return;
        }

        let prompt = Rect::new(inner.x, inner.y, inner.width, 1);
        self.render_query(f, prompt, theme);

        let body_height = inner.height.saturating_sub(1);
        if body_height == 0 {
            return;
        }

        let preview = if body_height >= 3 {
            self.selected_needs_preview(inner.width)
        } else {
            None
        };
        let list_height = body_height.saturating_sub(u16::from(preview.is_some()));
        let list_area = Rect::new(inner.x, inner.y + 1, inner.width, list_height);
        self.render_list(f, list_area, theme);

        if let Some(full) = preview {
            let preview_area = Rect::new(inner.x, inner.y + 1 + list_height, inner.width, 1);
            let max_w = usize::from(inner.width.saturating_sub(2));
            let text = truncate(&full, max_w, theme.plain);
            let line = Line::from(vec![
                Span::styled(
                    if theme.plain { "> " } else { "↳ " },
                    theme.style(theme.accent),
                ),
                Span::styled(text, theme.muted()),
            ]);
            f.render_widget(Paragraph::new(line), preview_area);
        }
    }
}

/// Splits `text` into minimal styled spans where characters whose `(offset + i)`
/// appears in sorted `positions` receive `highlight` and others receive `base`.
fn styled_with_matches(
    text: &str,
    positions: &[u32],
    offset: usize,
    base: Style,
    highlight: Style,
) -> Vec<Span<'static>> {
    if positions.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let mut out = Vec::new();
    let mut run = String::new();
    let mut run_hi: Option<bool> = None;
    let mut pos_idx = positions.partition_point(|&p| (p as usize) < offset);
    for (i, ch) in text.chars().enumerate() {
        let target = offset + i;
        while pos_idx < positions.len() && (positions[pos_idx] as usize) < target {
            pos_idx += 1;
        }
        let is_hi = pos_idx < positions.len() && (positions[pos_idx] as usize) == target;
        if run_hi == Some(is_hi) {
            run.push(ch);
        } else {
            if let Some(prev_hi) = run_hi {
                out.push(Span::styled(
                    std::mem::take(&mut run),
                    if prev_hi { highlight } else { base },
                ));
            }
            run.push(ch);
            run_hi = Some(is_hi);
        }
    }
    if let Some(prev_hi) = run_hi {
        out.push(Span::styled(run, if prev_hi { highlight } else { base }));
    }
    out
}
