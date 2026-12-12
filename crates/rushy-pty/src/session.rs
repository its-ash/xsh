//! Sessions, windows, and the manager that owns every pane.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;

use crate::layout::{Axis, Dir, Layout, Rect, neighbor};
use crate::pane::{Pane, PaneCommand, PaneEvent, PaneId};
use crate::{Error, Result};

const RESIZE_STEP: u16 = 5;
/// Largest pane area accepted from a client; bigger sizes are clamped so a
/// bogus `Resize` cannot make every pane allocate a giant screen.
const MAX_COLS: u16 = crate::pane::MAX_COLS;
const MAX_ROWS: u16 = crate::pane::MAX_ROWS;

/// Session identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub u32);

/// Summary of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Session id.
    pub id: SessionId,
    /// Session name.
    pub name: String,
    /// Number of windows.
    pub windows: usize,
    /// Number of panes across all windows.
    pub panes: usize,
    /// Whether a client is attached.
    pub attached: bool,
}

/// A window in the attached session, as shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WindowInfo {
    /// 0-based index.
    pub index: usize,
    /// Whether this is the visible window.
    pub active: bool,
    /// Pane count.
    pub panes: usize,
    /// Optional user-assigned window title.
    #[serde(default)]
    pub title: String,
    /// Whether the focused pane is zoomed to fill the window.
    #[serde(default)]
    pub zoomed: bool,
}

/// A visible pane and where to draw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneView {
    /// Pane id.
    pub id: PaneId,
    /// Outer rectangle, including the border.
    pub rect: Rect,
    /// Whether the pane has input focus.
    pub focused: bool,
    /// Terminal title reported by the pane via OSC 0/2, if non-empty.
    #[serde(default)]
    pub title: Option<String>,
    /// Working directory of the pane (initial or via OSC 7), if known.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Alias for [`PaneView`] with pane metadata (`title`, `cwd`).
pub type PaneInfo = PaneView;

/// Everything a client needs to draw the attached session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// Attached session.
    pub session: SessionInfo,
    /// Windows of the session.
    pub windows: Vec<WindowInfo>,
    /// Panes of the active window.
    pub panes: Vec<PaneView>,
}

/// A tmux-style command applied to the attached session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MuxCommand {
    /// Split the focused pane side by side (`%`).
    SplitHorizontal,
    /// Split the focused pane top and bottom (`"`).
    SplitVertical,
    /// Move focus (`h/j/k/l`, arrows).
    Focus(Dir),
    /// Move the focused pane's divider (`Ctrl+arrows`).
    Resize(Dir),
    /// Open a window (`c`).
    NewWindow,
    /// Next window (`n`).
    NextWindow,
    /// Previous window (`p`).
    PrevWindow,
    /// Select a window by 0-based index (`0`-`9`).
    SelectWindow(usize),
    /// Rename the active window (`,`).
    RenameWindow(String),
    /// Toggle zoom on the focused pane (`z`).
    ZoomPane,
    /// Swap the focused pane with the adjacent pane in `Dir`.
    SwapPane(Dir),
    /// Kill the focused pane (`x`).
    KillPane,
    /// Kill the active window and all its panes (`&`).
    KillWindow,
    /// Request scrollback history lines for a pane.
    GetScrollback(PaneId),
    /// Detach the client (`d`).
    Detach,
}

#[derive(Debug)]
struct Window {
    layout: Layout,
    focused: PaneId,
    title: String,
    zoomed: bool,
}

impl Window {
    fn new(pane: PaneId) -> Self {
        Self {
            layout: Layout::Pane(pane),
            focused: pane,
            title: String::new(),
            zoomed: false,
        }
    }

    fn pane_rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        if self.zoomed {
            vec![(self.focused, area)]
        } else {
            self.layout.rects(area)
        }
    }
}

#[derive(Debug)]
struct Session {
    id: SessionId,
    name: String,
    windows: Vec<Window>,
    active: usize,
}

impl Session {
    fn window(&self) -> Option<&Window> {
        self.windows.get(self.active)
    }

    fn window_mut(&mut self) -> Option<&mut Window> {
        self.windows.get_mut(self.active)
    }
}

/// Owns every session, window, and pane on a server.
///
/// ```no_run
/// use rushy_pty::{PaneCommand, SessionManager};
/// # fn main() -> rushy_pty::Result<()> {
/// let (tx, _rx) = tokio::sync::mpsc::channel(1024);
/// let mut mgr = SessionManager::new(PaneCommand::new("/bin/sh"), tx, (80, 24));
/// let id = mgr.create_session("work")?;
/// mgr.attach(id)?;
/// assert_eq!(mgr.list_sessions().len(), 1);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct SessionManager {
    command: PaneCommand,
    events: Sender<PaneEvent>,
    sessions: BTreeMap<SessionId, Session>,
    panes: BTreeMap<PaneId, Pane>,
    attached: Option<SessionId>,
    size: (u16, u16),
    next_session: u32,
    next_pane: u32,
}

impl SessionManager {
    /// A manager whose panes run `command`, reporting output on bounded `events`.
    /// `size` is the pane area as `(cols, rows)`.
    #[must_use]
    pub fn new(command: PaneCommand, events: Sender<PaneEvent>, size: (u16, u16)) -> Self {
        Self {
            command,
            events,
            sessions: BTreeMap::new(),
            panes: BTreeMap::new(),
            attached: None,
            size,
            next_session: 0,
            next_pane: 0,
        }
    }

    /// Sets the program for new panes.
    pub fn set_command(&mut self, command: PaneCommand) {
        self.command = command;
    }

    fn area(&self) -> Rect {
        Rect::new(
            0,
            0,
            self.size.0.clamp(4, MAX_COLS),
            self.size.1.clamp(3, MAX_ROWS),
        )
    }

    fn spawn_pane(&mut self, rect: Rect) -> Result<PaneId> {
        let cmd = self.command.clone();
        self.spawn_pane_with(rect, &cmd)
    }

    fn spawn_pane_with(&mut self, rect: Rect, cmd: &PaneCommand) -> Result<PaneId> {
        self.next_pane += 1;
        let id = PaneId(self.next_pane);
        let inner = rect.inner();
        let pane = Pane::spawn(id, cmd, inner.width, inner.height, self.events.clone())?;
        self.panes.insert(id, pane);
        Ok(id)
    }

    /// Creates a session with one window and one pane.
    ///
    /// # Errors
    ///
    /// Fails if the name is taken or the pane cannot start.
    pub fn create_session(&mut self, name: &str) -> Result<SessionId> {
        self.create_session_in(name, None)
    }

    /// Creates a session with one window and one pane, optionally overriding
    /// the working directory without mutating the manager's default command.
    ///
    /// # Errors
    ///
    /// Fails if the name is taken or the pane cannot start.
    pub fn create_session_in(&mut self, name: &str, cwd: Option<PathBuf>) -> Result<SessionId> {
        if self.find(name).is_some() {
            return Err(Error::SessionExists(name.to_owned()));
        }
        let mut cmd = self.command.clone();
        if let Some(dir) = cwd {
            cmd.cwd = Some(dir);
        }
        let pane = self.spawn_pane_with(self.area(), &cmd)?;
        self.next_session += 1;
        let id = SessionId(self.next_session);
        let name = if name.is_empty() {
            self.next_session.to_string()
        } else {
            name.to_owned()
        };
        self.sessions.insert(
            id,
            Session {
                id,
                name,
                windows: vec![Window::new(pane)],
                active: 0,
            },
        );
        Ok(id)
    }

    /// Finds a session by name or numeric id.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<SessionId> {
        self.sessions
            .values()
            .find(|s| s.name == name || s.id.0.to_string() == name)
            .map(|s| s.id)
    }

    fn info(&self, s: &Session) -> SessionInfo {
        SessionInfo {
            id: s.id,
            name: s.name.clone(),
            windows: s.windows.len(),
            panes: s.windows.iter().map(|w| w.layout.panes().len()).sum(),
            attached: self.attached == Some(s.id),
        }
    }

    /// All sessions, oldest first.
    #[must_use]
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.sessions.values().map(|s| self.info(s)).collect()
    }

    /// Attaches to a session and fits its panes to the current size.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoSession`] for an unknown id.
    pub fn attach(&mut self, id: SessionId) -> Result<()> {
        if !self.sessions.contains_key(&id) {
            return Err(Error::NoSession(id.0.to_string()));
        }
        self.attached = Some(id);
        self.relayout()
    }

    /// Detaches; the session keeps running.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAttached`] when nothing is attached.
    pub fn detach(&mut self) -> Result<()> {
        self.attached.take().map(|_| ()).ok_or(Error::NotAttached)
    }

    /// The attached session, if any.
    #[must_use]
    pub fn attached(&self) -> Option<SessionId> {
        self.attached
    }

    /// Kills a session and all of its panes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoSession`] for an unknown id.
    pub fn kill_session(&mut self, id: SessionId) -> Result<()> {
        let s = self
            .sessions
            .remove(&id)
            .ok_or_else(|| Error::NoSession(id.0.to_string()))?;
        for w in &s.windows {
            for p in w.layout.panes() {
                self.panes.remove(&p);
            }
        }
        if self.attached == Some(id) {
            self.attached = None;
        }
        Ok(())
    }

    /// Whether no sessions remain.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Sets the pane area and resizes visible panes.
    ///
    /// # Errors
    ///
    /// Fails if a PTY rejects its new size.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.size = (cols, rows);
        self.relayout()
    }

    fn relayout(&mut self) -> Result<()> {
        let area = self.area();
        let Some(w) = self
            .attached
            .and_then(|id| self.sessions.get(&id))
            .and_then(Session::window)
        else {
            return Ok(());
        };
        for (id, rect) in w.pane_rects(area) {
            if let Some(p) = self.panes.get_mut(&id) {
                let inner = rect.inner();
                p.resize(inner.width, inner.height)?;
            }
        }
        Ok(())
    }

    /// Sends input to the focused pane of the attached session.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAttached`] when nothing is attached.
    pub fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let focused = self.focused().ok_or(Error::NotAttached)?;
        if let Some(p) = self.panes.get(&focused) {
            p.write(bytes);
        }
        Ok(())
    }

    /// Focused pane of the attached session.
    #[must_use]
    pub fn focused(&self) -> Option<PaneId> {
        self.attached
            .and_then(|id| self.sessions.get(&id))
            .and_then(Session::window)
            .map(|w| w.focused)
    }

    /// A pane by id.
    #[must_use]
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(&id)
    }

    /// Scrollback history lines (oldest first) for `id`, if it exists.
    #[must_use]
    pub fn scrollback(&self, id: PaneId) -> Option<Vec<String>> {
        self.panes.get(&id).map(Pane::scrollback)
    }

    /// Session that owns `pane`.
    #[must_use]
    pub fn session_of(&self, pane: PaneId) -> Option<SessionId> {
        self.sessions
            .values()
            .find(|s| s.windows.iter().any(|w| w.layout.contains(pane)))
            .map(|s| s.id)
    }

    /// What the attached client should draw.
    #[must_use]
    pub fn view(&self) -> Option<View> {
        let s = self.sessions.get(&self.attached?)?;
        let w = s.window()?;
        Some(View {
            session: self.info(s),
            windows: s
                .windows
                .iter()
                .enumerate()
                .map(|(index, win)| WindowInfo {
                    index,
                    active: index == s.active,
                    panes: win.layout.panes().len(),
                    title: win.title.clone(),
                    zoomed: win.zoomed,
                })
                .collect(),
            panes: w
                .pane_rects(self.area())
                .into_iter()
                .map(|(id, rect)| {
                    let pane = self.panes.get(&id);
                    PaneView {
                        id,
                        rect,
                        focused: id == w.focused,
                        title: pane.and_then(Pane::title),
                        cwd: pane.and_then(Pane::cwd),
                    }
                })
                .collect(),
        })
    }

    /// Applies a multiplexer command to the attached session.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAttached`] when nothing is attached, or a PTY error
    /// when a new pane cannot start.
    pub fn apply(&mut self, cmd: MuxCommand) -> Result<()> {
        let sid = self.attached.ok_or(Error::NotAttached)?;
        let area = self.area();
        match cmd {
            MuxCommand::SplitHorizontal => self.split_focused(sid, area, Axis::Horizontal)?,
            MuxCommand::SplitVertical => self.split_focused(sid, area, Axis::Vertical)?,
            MuxCommand::Focus(dir) => {
                if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut)
                    && let Some(next) = neighbor(&w.pane_rects(area), w.focused, dir)
                {
                    w.focused = next;
                }
            }
            MuxCommand::Resize(dir) => {
                if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut) {
                    let focused = w.focused;
                    w.layout.resize(focused, dir, RESIZE_STEP);
                }
            }
            MuxCommand::NewWindow => {
                let pane = self.spawn_pane(area)?;
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.windows.push(Window::new(pane));
                    s.active = s.windows.len() - 1;
                }
            }
            MuxCommand::NextWindow | MuxCommand::PrevWindow => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    let n = s.windows.len().max(1);
                    s.active = if cmd == MuxCommand::NextWindow {
                        (s.active + 1) % n
                    } else {
                        (s.active + n - 1) % n
                    };
                }
            }
            MuxCommand::SelectWindow(idx) => {
                if let Some(s) = self.sessions.get_mut(&sid)
                    && idx < s.windows.len()
                {
                    s.active = idx;
                }
            }
            MuxCommand::RenameWindow(title) => {
                if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut) {
                    w.title = title;
                }
            }
            MuxCommand::ZoomPane => {
                if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut) {
                    w.zoomed = !w.zoomed;
                }
            }
            MuxCommand::SwapPane(dir) => {
                if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut) {
                    w.zoomed = false;
                    if let Some(target) = neighbor(&w.layout.rects(area), w.focused, dir) {
                        w.layout.swap(w.focused, target);
                    }
                }
            }
            MuxCommand::KillPane => {
                if let Some(id) = self.focused() {
                    self.remove_pane(id);
                }
            }
            MuxCommand::KillWindow => self.kill_active_window(sid),
            MuxCommand::GetScrollback(_) => return Ok(()),
            MuxCommand::Detach => return self.detach(),
        }
        self.relayout()
    }

    fn split_focused(&mut self, sid: SessionId, area: Rect, axis: Axis) -> Result<()> {
        let rect = self
            .sessions
            .get(&sid)
            .and_then(Session::window)
            .and_then(|w| {
                w.layout
                    .rects(area)
                    .into_iter()
                    .find(|(id, _)| *id == w.focused)
            })
            .map_or(area, |(_, r)| r);
        let half = match axis {
            Axis::Horizontal => Rect::new(0, 0, rect.width / 2, rect.height),
            Axis::Vertical => Rect::new(0, 0, rect.width, rect.height / 2),
        };
        let new = self.spawn_pane(half)?;
        if let Some(w) = self.sessions.get_mut(&sid).and_then(Session::window_mut) {
            w.zoomed = false;
            w.layout.split(w.focused, axis, new);
            w.focused = new;
        }
        Ok(())
    }

    fn kill_active_window(&mut self, sid: SessionId) {
        let Some(s) = self.sessions.get_mut(&sid) else {
            return;
        };
        if s.active >= s.windows.len() {
            return;
        }
        let removed = s.windows.remove(s.active);
        for p in removed.layout.panes() {
            self.panes.remove(&p);
        }
        if s.windows.is_empty() {
            self.sessions.remove(&sid);
            if self.attached == Some(sid) {
                self.attached = None;
            }
        } else {
            s.active = s.active.min(s.windows.len() - 1);
        }
    }

    /// Removes a pane (after its process exits or on `kill-pane`). Empty
    /// windows close, and a session with no windows ends.
    pub fn remove_pane(&mut self, id: PaneId) {
        self.panes.remove(&id);
        let Some(sid) = self.session_of(id) else {
            return;
        };
        let Some(s) = self.sessions.get_mut(&sid) else {
            return;
        };
        let mut windows = Vec::with_capacity(s.windows.len());
        let mut active = s.active;
        for (index, w) in std::mem::take(&mut s.windows).into_iter().enumerate() {
            if !w.layout.contains(id) {
                windows.push(w);
                continue;
            }
            if let Some(layout) = w.layout.remove(id) {
                let focused = if w.focused == id {
                    layout.panes().first().copied().unwrap_or(w.focused)
                } else {
                    w.focused
                };
                let zoomed = w.zoomed && w.focused != id && layout.panes().len() > 1;
                windows.push(Window {
                    layout,
                    focused,
                    title: w.title,
                    zoomed,
                });
            } else if index < s.active {
                // A window before the active one closed: keep showing the
                // same window, now one index lower.
                active -= 1;
            }
        }
        s.windows = windows;
        s.active = active.min(s.windows.len().saturating_sub(1));
        if s.windows.is_empty() {
            self.sessions.remove(&sid);
            if self.attached == Some(sid) {
                self.attached = None;
            }
        }
        let _ = self.relayout();
    }

    /// Whether `pane` is currently visible in the active window of the attached
    /// session.
    #[must_use]
    pub fn is_visible(&self, pane: PaneId) -> bool {
        self.attached
            .and_then(|id| self.sessions.get(&id))
            .and_then(Session::window)
            .is_some_and(|w| {
                if w.zoomed {
                    w.focused == pane
                } else {
                    w.layout.contains(pane)
                }
            })
    }

    /// Panes currently visible in the active window of the attached session.
    #[must_use]
    pub fn visible_panes(&self) -> Vec<PaneId> {
        self.attached
            .and_then(|id| self.sessions.get(&id))
            .and_then(Session::window)
            .map(|w| {
                if w.zoomed {
                    vec![w.focused]
                } else {
                    w.layout.panes()
                }
            })
            .unwrap_or_default()
    }
}
