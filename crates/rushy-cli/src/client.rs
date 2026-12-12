//! The multiplexer client: `xsh new`, `attach`, `ls`, and `kill-session`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Stdout, Write as _};
use std::os::unix::process::CommandExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, size,
};
use ratatui::layout::Rect as UiRect;
use ratatui::text::Span;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use rushy_pty::proto::{ClientMsg, ServerMsg, read_frame, write_frame};
use rushy_pty::server::{self, Connection};
use rushy_pty::{Dir, MuxCommand, PaneCommand, PaneId, PaneView, Rect, View, neighbor};
use rushy_tui::mux::{self, Options, Screens};
use rushy_tui::{AiState, ConfigWatcher, StatusInfo, clock_now};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::app::App;
use crate::keys::{Action, Keymap, parse_prefix};

const INPUT_POLL: Duration = Duration::from_millis(20);
const COALESCE_WINDOW: Duration = Duration::from_millis(4);
const CLOCK_TICK: Duration = Duration::from_secs(1);
const MOUSE_SCROLL_LINES: usize = 3;
const MAX_OSC_PAYLOAD: usize = 4_096;

/// The program each pane runs: `[mux].shell`, or this very binary.
fn pane_command(app: &App) -> Result<PaneCommand> {
    let program = if app.cfg.mux.shell.is_empty() {
        std::env::current_exe().context("cannot find the xsh binary")?
    } else {
        app.cfg.mux.shell.clone().into()
    };
    let mut cmd = PaneCommand::new(program);
    cmd.cwd = Some(app.shell.state().cwd().to_path_buf());
    Ok(cmd)
}

/// Runs the multiplexer server in this process until the last session ends.
pub async fn serve(app: &App) -> Result<i32> {
    server::serve(&app.paths.mux_dir(), pane_command(app)?).await?;
    Ok(0)
}

fn spawn_server() -> Result<()> {
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("server")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Its own process group, so closing this terminal does not end the sessions.
    cmd.process_group(0);
    cmd.spawn().context("cannot start the multiplexer server")?;
    Ok(())
}

async fn connect(app: &App, start: bool) -> Result<Connection> {
    let dir = app.paths.mux_dir();
    if let Ok(c) = server::connect(&dir).await {
        return Ok(c);
    }
    if !start {
        bail!("no multiplexer server is running; start one with `xsh new`");
    }
    spawn_server()?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(c) = server::connect(&dir).await {
            return Ok(c);
        }
    }
    bail!("the multiplexer server did not start")
}

async fn request(app: &App, msg: &ClientMsg) -> Result<ServerMsg> {
    let mut conn = connect(app, false).await?;
    write_frame(&mut conn, msg).await?;
    read_frame(&mut conn)
        .await?
        .context("the server closed the connection")
}

/// `ls`
pub async fn list(app: &App) -> Result<i32> {
    match request(app, &ClientMsg::List).await {
        Ok(ServerMsg::Sessions(s)) if s.is_empty() => {
            println!("no sessions");
            Ok(0)
        }
        Ok(ServerMsg::Sessions(s)) => {
            for i in s {
                println!(
                    "{}: {} windows, {} panes{}",
                    i.name,
                    i.windows,
                    i.panes,
                    if i.attached { " (attached)" } else { "" }
                );
            }
            Ok(0)
        }
        Ok(ServerMsg::Error(e)) => bail!("{e}"),
        Ok(_) => bail!("unexpected reply from the server"),
        Err(_) => {
            println!("no sessions");
            Ok(0)
        }
    }
}

/// `kill-session`
pub async fn kill(app: &App, name: &str) -> Result<i32> {
    match request(app, &ClientMsg::Kill(name.to_owned())).await? {
        ServerMsg::Ok => {
            println!("killed session {name}");
            Ok(0)
        }
        ServerMsg::Error(e) => bail!("{e}"),
        _ => bail!("unexpected reply from the server"),
    }
}

struct TermGuard;

impl TermGuard {
    fn enter() -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        let term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok((guard, term))
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
    }
}

#[derive(Clone, Copy)]
enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Resize(u16, u16),
}

fn spawn_input(tx: mpsc::Sender<Input>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match event::poll(INPUT_POLL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            let msg = match event::read() {
                Ok(Event::Key(k))
                    if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    Input::Key(k)
                }
                Ok(Event::Mouse(m)) => Input::Mouse(m),
                Ok(Event::Resize(c, r)) => Input::Resize(c, r),
                Ok(_) => continue,
                Err(_) => break,
            };
            if tx.blocking_send(msg).is_err() {
                break;
            }
        }
    })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Lightweight per-pane scanner tracking live OSC 0/2 (title) and OSC 7 (cwd)
/// updates emitted between server `View` snapshots.
#[derive(Default)]
struct OscMetaScanner {
    state: OscMetaState,
    buf: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum OscMetaState {
    #[default]
    Ground,
    Esc,
    Osc,
    OscEsc,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct OscMetaUpdate {
    title: Option<String>,
    cwd: Option<String>,
}

impl OscMetaScanner {
    fn feed(&mut self, bytes: &[u8]) -> OscMetaUpdate {
        let mut out = OscMetaUpdate::default();
        for &b in bytes {
            match self.state {
                OscMetaState::Ground => {
                    if b == 0x1b {
                        self.state = OscMetaState::Esc;
                    }
                }
                OscMetaState::Esc => {
                    self.state = match b {
                        b']' => {
                            self.buf.clear();
                            OscMetaState::Osc
                        }
                        0x1b => OscMetaState::Esc,
                        _ => OscMetaState::Ground,
                    };
                }
                OscMetaState::Osc => match b {
                    0x07 => {
                        self.finish_osc(&mut out);
                        self.buf.clear();
                        self.state = OscMetaState::Ground;
                    }
                    0x1b => self.state = OscMetaState::OscEsc,
                    _ if self.buf.len() < MAX_OSC_PAYLOAD => self.buf.push(b),
                    _ => {
                        self.buf.clear();
                        self.state = OscMetaState::Ground;
                    }
                },
                OscMetaState::OscEsc => {
                    if b == b'\\' {
                        self.finish_osc(&mut out);
                        self.buf.clear();
                        self.state = OscMetaState::Ground;
                    } else {
                        self.buf.clear();
                        self.state = if b == b']' {
                            OscMetaState::Osc
                        } else if b == 0x1b {
                            OscMetaState::Esc
                        } else {
                            OscMetaState::Ground
                        };
                    }
                }
            }
        }
        out
    }

    fn finish_osc(&self, out: &mut OscMetaUpdate) {
        let Ok(text) = std::str::from_utf8(&self.buf) else {
            return;
        };
        let Some((code, body)) = text.split_once(';') else {
            return;
        };
        match code {
            "0" | "2" => {
                let clean: String = body.chars().filter(|c| !c.is_control()).collect();
                out.title = Some(clean);
            }
            "7" => {
                if let Some(dir) = parse_osc7_uri(body) {
                    out.cwd = Some(dir);
                }
            }
            _ => {}
        }
    }
}

fn parse_osc7_uri(raw: &str) -> Option<String> {
    let text = raw.trim();
    let head = text.get(..7)?;
    if !head.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = text.get(7..)?;
    let slash = rest.find('/')?;
    let encoded = rest.get(slash..)?;
    percent_decode(encoded)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(&hi) = bytes.get(i + 1)
            && let Some(&lo) = bytes.get(i + 2)
            && let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn load_ai_state(app: &App) -> AiState {
    match rushy_ai::AiConfig::load(&app.paths.ai_file()) {
        Ok(c) if app.paths.ai_file().exists() => AiState::Ready(c.default.provider),
        _ => AiState::Off,
    }
}

fn status_info(app: &App, view: &View, ai: &AiState, prefix_armed: bool) -> StatusInfo {
    let focused = view
        .panes
        .iter()
        .find(|p| p.focused)
        .map_or_else(String::new, |p| p.id.to_string());
    let windows = view
        .windows
        .iter()
        .map(|w| (w.index, w.title.clone(), w.active))
        .collect();
    StatusInfo {
        session: view.session.name.clone(),
        window: view
            .windows
            .iter()
            .position(|w| w.active)
            .map_or(1, |i| i + 1),
        windows,
        pane: focused,
        bundles: app.effects.active.len(),
        ai: ai.clone(),
        prefix_armed,
        clock: clock_now(),
    }
}

fn sanitize_title(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn format_osc0_title(view: &View) -> String {
    let session = sanitize_title(&view.session.name);
    let win_title = view
        .windows
        .iter()
        .find(|w| w.active)
        .map(|w| sanitize_title(w.title.trim()))
        .filter(|t| !t.is_empty());
    match win_title {
        Some(t) => format!("xsh mux: {session} ({t})"),
        None => format!("xsh mux: {session}"),
    }
}

fn maybe_set_osc_title(last_title: &mut String, view: &View) {
    let next = format_osc0_title(view);
    if *last_title != next {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b]0;{next}\x07");
        let _ = out.flush();
        *last_title = next;
    }
}

/// Computes the shortest sequence of directional `Focus` moves from `from` to
/// `target` using the pane layout's adjacency graph.
fn focus_path(panes: &[PaneView], from: PaneId, target: PaneId) -> Vec<Dir> {
    if from == target {
        return Vec::new();
    }
    let rects: Vec<(PaneId, Rect)> = panes.iter().map(|p| (p.id, p.rect)).collect();
    let mut visited: HashSet<PaneId> = HashSet::from([from]);
    let mut queue: VecDeque<(PaneId, Vec<Dir>)> = VecDeque::from([(from, Vec::new())]);
    while let Some((cur, path)) = queue.pop_front() {
        for dir in [Dir::Left, Dir::Right, Dir::Up, Dir::Down] {
            if let Some(next) = neighbor(&rects, cur, dir)
                && visited.insert(next)
            {
                let mut next_path = path.clone();
                next_path.push(dir);
                if next == target {
                    return next_path;
                }
                queue.push_back((next, next_path));
            }
        }
    }
    Vec::new()
}

fn pane_at(panes: &[PaneView], col: u16, row: u16) -> Option<&PaneView> {
    panes.iter().find(|p| {
        col >= p.rect.x
            && col < p.rect.x.saturating_add(p.rect.width)
            && row >= p.rect.y
            && row < p.rect.y.saturating_add(p.rect.height)
    })
}

/// Resolves a swap direction when the requested side has no neighbor (for
/// example `C-b o` / `C-b }` in a top/bottom vertical split).
fn resolve_swap_dir(view: &View, preferred: Dir) -> Dir {
    let Some(focused) = view.panes.iter().find(|p| p.focused).map(|p| p.id) else {
        return preferred;
    };
    let rects: Vec<(PaneId, Rect)> = view.panes.iter().map(|p| (p.id, p.rect)).collect();
    let order = match preferred {
        Dir::Right => [Dir::Right, Dir::Down, Dir::Left, Dir::Up],
        Dir::Left => [Dir::Left, Dir::Up, Dir::Right, Dir::Down],
        Dir::Down => [Dir::Down, Dir::Right, Dir::Up, Dir::Left],
        Dir::Up => [Dir::Up, Dir::Left, Dir::Down, Dir::Right],
    };
    order
        .into_iter()
        .find(|&d| neighbor(&rects, focused, d).is_some())
        .unwrap_or(preferred)
}

fn pad_bar_text(text: &str, width: u16) -> String {
    let target = usize::from(width);
    let w = Span::raw(text).width();
    if w >= target {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + (target - w));
    out.push_str(text);
    for _ in 0..(target - w) {
        out.push(' ');
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientMode {
    Normal,
    Scrollback { pane: PaneId, remote_offset: usize },
    Rename(String),
}

fn draw_synced<F>(term: &mut Terminal<CrosstermBackend<Stdout>>, f: F) -> io::Result<()>
where
    F: FnOnce(&mut ratatui::Frame<'_>),
{
    {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?2026h");
        let _ = out.flush();
    }
    let res = term.draw(f);
    {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?2026l");
        let _ = out.flush();
    }
    res.map(|_| ())
}

fn render_remote_scrollback(
    f: &mut ratatui::Frame<'_>,
    pane: &PaneView,
    lines: &[String],
    offset: usize,
    theme: &rushy_tui::Theme,
    ascii: bool,
) {
    let area = UiRect::new(pane.rect.x, pane.rect.y, pane.rect.width, pane.rect.height)
        .intersection(f.area());
    if area.width < 3 || area.height < 3 {
        return;
    }
    let title = format!(" {} [SCROLL +{offset}] ", pane.id);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(theme.text())
        .border_style(theme.focus());
    if ascii {
        block = block.border_set(ratatui::symbols::border::Set {
            top_left: "+",
            top_right: "+",
            bottom_left: "+",
            bottom_right: "+",
            vertical_left: "|",
            vertical_right: "|",
            horizontal_top: "-",
            horizontal_bottom: "-",
        });
    }
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    if inner.is_empty() {
        return;
    }
    let height = usize::from(inner.height);
    let total = lines.len();
    let end = total.saturating_sub(offset);
    let start = end.saturating_sub(height);
    let slice: Vec<&str> = lines
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .collect();
    f.render_widget(Paragraph::new(slice.join("\n")).style(theme.text()), inner);
}

struct AttachState {
    screens: Screens,
    osc_scanners: HashMap<PaneId, OscMetaScanner>,
    remote_scrollback: HashMap<PaneId, Vec<String>>,
    view: Option<View>,
    mode: ClientMode,
    show_help: bool,
    last_osc_title: String,
    notice: Option<(String, Instant)>,
    failure: Option<String>,
}

impl AttachState {
    fn new() -> Self {
        Self {
            screens: Screens::new(),
            osc_scanners: HashMap::new(),
            remote_scrollback: HashMap::new(),
            view: None,
            mode: ClientMode::Normal,
            show_help: false,
            last_osc_title: String::new(),
            notice: None,
            failure: None,
        }
    }

    fn apply_server_msg(&mut self, msg: ServerMsg) -> (Option<&'static str>, bool) {
        match msg {
            ServerMsg::View(v) => {
                self.screens.sync(&v);
                self.osc_scanners
                    .retain(|id, _| v.panes.iter().any(|p| p.id == *id));
                self.remote_scrollback
                    .retain(|id, _| v.panes.iter().any(|p| p.id == *id));
                maybe_set_osc_title(&mut self.last_osc_title, &v);
                self.view = Some(v);
                (None, true)
            }
            ServerMsg::Snapshot(id, b) => {
                self.screens.snapshot(id, &b);
                (None, false)
            }
            ServerMsg::Output(id, b) => {
                self.screens.output(id, &b);
                let meta = self.osc_scanners.entry(id).or_default().feed(&b);
                if let Some(v) = self.view.as_mut()
                    && let Some(p) = v.panes.iter_mut().find(|p| p.id == id)
                {
                    if let Some(title) = meta.title {
                        p.title = (!title.is_empty()).then_some(title);
                    }
                    if let Some(cwd) = meta.cwd {
                        p.cwd = Some(cwd);
                    }
                }
                (None, false)
            }
            ServerMsg::Scrollback(id, lines) => {
                self.remote_scrollback.insert(id, lines);
                (None, true)
            }
            ServerMsg::Detached => (Some("detached"), false),
            ServerMsg::Exited => (Some("exited"), false),
            ServerMsg::Error(e) => {
                if self.view.is_none() {
                    self.failure = Some(e);
                    return (Some("failed"), false);
                }
                self.notice = Some((e, Instant::now() + Duration::from_secs(4)));
                (None, true)
            }
            ServerMsg::Ok | ServerMsg::Sessions(_) => (None, false),
        }
    }

    fn render(
        &self,
        term: &mut Terminal<CrosstermBackend<Stdout>>,
        app: &App,
        ai: &AiState,
        opts: Options,
        prefix_armed: bool,
    ) -> io::Result<()> {
        let Some(view) = &self.view else {
            return Ok(());
        };
        let info = status_info(app, view, ai, prefix_armed);
        let notice = self.notice.as_ref().map(|(m, _)| m.as_str());
        draw_synced(term, |f| {
            mux::draw(f, view, &self.screens, &app.theme, Some(&info), opts);

            if let ClientMode::Scrollback {
                pane,
                remote_offset,
            } = &self.mode
                && self.screens.scroll_offset(*pane) == 0
                && *remote_offset > 0
                && let Some(lines) = self.remote_scrollback.get(pane)
                && let Some(pv) = view.panes.iter().find(|p| p.id == *pane)
            {
                render_remote_scrollback(f, pv, lines, *remote_offset, &app.theme, opts.ascii);
            }

            let area = f.area();
            let bar = UiRect::new(
                area.x,
                area.y + area.height.saturating_sub(1),
                area.width,
                1,
            );

            if let ClientMode::Rename(buf) = &self.mode {
                let prompt = format!(" rename-window: {buf}");
                let padded = pad_bar_text(&prompt, bar.width);
                f.render_widget(Clear, bar);
                f.render_widget(Paragraph::new(padded).style(app.theme.focus()), bar);
                let cur_x = u16::try_from(Span::raw(&prompt).width())
                    .unwrap_or(bar.width)
                    .min(bar.width.saturating_sub(1));
                f.set_cursor_position((bar.x + cur_x, bar.y));
            } else if let Some(msg) = notice {
                let clean: String = msg.chars().filter(|c| !c.is_control()).collect();
                let text = pad_bar_text(&format!(" xsh: {clean}"), bar.width);
                f.render_widget(Clear, bar);
                f.render_widget(
                    Paragraph::new(text).style(app.theme.style(app.theme.error)),
                    bar,
                );
            } else if let ClientMode::Scrollback {
                pane,
                remote_offset,
            } = &self.mode
            {
                let off = self.screens.scroll_offset(*pane).max(*remote_offset);
                let hint = pad_bar_text(
                    &format!(" [SCROLL +{off}] Up/Down/PgUp/PgDn/g/G  q/Esc to exit"),
                    bar.width,
                );
                f.render_widget(Clear, bar);
                f.render_widget(Paragraph::new(hint).style(app.theme.focus()), bar);
            }

            if self.show_help {
                mux::render_help_overlay(f, &app.cfg.mux.prefix, &app.theme, opts.ascii);
            }
        })
    }
}

/// `attach` and `new`: draws the session and forwards keys until detached.
#[allow(
    clippy::too_many_lines,
    reason = "single event-driven attach loop sharing terminal, view, and mode state"
)]
pub async fn attach(app: &mut App, session: &str, create: bool) -> Result<i32> {
    let prefix = parse_prefix(&app.cfg.mux.prefix).with_context(|| {
        format!(
            "invalid mux.prefix `{}`; use a form like C-b",
            app.cfg.mux.prefix
        )
    })?;
    app.refresh_effects();
    let (mut rx, mut tx) = connect(app, create).await?.into_split();
    let mut ai = load_ai_state(app);
    let mut opts = Options {
        ascii: app.cfg.ui.screen_reader,
        status_bar: app.cfg.ui.status_bar,
    };
    let (cols, rows) = size().context("a terminal is required to attach")?;
    let (pc, pr) = mux::pane_area((cols, rows), opts.status_bar);

    let (srv_tx, mut srv_rx) = mpsc::channel::<ServerMsg>(256);
    let _srv_reader = AbortOnDrop(tokio::spawn(async move {
        while let Ok(Some(msg)) = read_frame::<_, ServerMsg>(&mut rx).await {
            if srv_tx.send(msg).await.is_err() {
                return;
            }
        }
    }));
    write_frame(
        &mut tx,
        &ClientMsg::Attach {
            session: session.to_owned(),
            create,
            cols: pc,
            rows: pr,
            cwd: Some(app.shell.state().cwd().display().to_string()),
        },
    )
    .await?;

    let (guard, mut term) = TermGuard::enter()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (in_tx, mut in_rx) = mpsc::channel(256);
    let input_thread = spawn_input(in_tx, Arc::clone(&stop));
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;

    let mut watcher = app
        .cfg
        .ui
        .hot_reload
        .then(|| ConfigWatcher::new(app.paths.config_dir()).ok())
        .flatten();

    let mut keymap = Keymap::new(prefix);
    let mut state = AttachState::new();
    let mut clock = clock_now();
    let mut clock_tick = tokio::time::interval(CLOCK_TICK);
    clock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut redraw_at: Option<tokio::time::Instant> = None;
    let (mut dirty, mut draw_now) = (false, false);

    let outcome = 'event: loop {
        if dirty && draw_now && state.view.is_some() {
            state.render(&mut term, app, &ai, opts, keymap.is_pending())?;
            dirty = false;
            draw_now = false;
            redraw_at = None;
        }

        tokio::select! {
            _ = sigterm.recv() => break "terminated",
            _ = sighup.recv() => break "hangup",
            () = async {
                match redraw_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                redraw_at = None;
                if dirty {
                    draw_now = true;
                }
            }
            _ = clock_tick.tick(), if opts.status_bar || state.notice.is_some() => {
                let now = clock_now();
                if opts.status_bar && now != clock {
                    clock = now;
                    dirty = true;
                    draw_now = true;
                }
                if state.notice.as_ref().is_some_and(|(_, exp)| Instant::now() >= *exp) {
                    state.notice = None;
                    dirty = true;
                    draw_now = true;
                }
            }
            changed = async {
                match watcher.as_mut() {
                    Some(w) => w.changed().await,
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if changed {
                    let prev_status = opts.status_bar;
                    app.reload();
                    ai = load_ai_state(app);
                    opts.ascii = app.cfg.ui.screen_reader;
                    opts.status_bar = app.cfg.ui.status_bar;
                    if let Some(new_prefix) = parse_prefix(&app.cfg.mux.prefix) {
                        keymap = Keymap::new(new_prefix);
                    }
                    if opts.status_bar != prev_status
                        && let Ok((c, r)) = size()
                    {
                        let (pc, pr) = mux::pane_area((c, r), opts.status_bar);
                        if write_frame(&mut tx, &ClientMsg::Resize { cols: pc, rows: pr })
                            .await
                            .is_err()
                        {
                            break "lost";
                        }
                    }
                    dirty = true;
                    draw_now = true;
                } else {
                    watcher = None;
                }
            }
            Some(msg) = srv_rx.recv() => {
                let (end, immediate) = state.apply_server_msg(msg);
                if let Some(reason) = end {
                    break reason;
                }
                dirty = true;
                if immediate {
                    draw_now = true;
                } else {
                    // Coalesce burst output frames up to 4 ms.
                    for _ in 0..64 {
                        let Ok(queued) = srv_rx.try_recv() else { break };
                        let (queued_end, queued_imm) = state.apply_server_msg(queued);
                        if let Some(reason) = queued_end {
                            break 'event reason;
                        }
                        if queued_imm {
                            draw_now = true;
                        }
                    }
                    if !draw_now && redraw_at.is_none() {
                        redraw_at = Some(tokio::time::Instant::now() + COALESCE_WINDOW);
                    }
                }
            }
            Some(input) = in_rx.recv() => {
                let outgoing = handle_input(&mut state, &mut keymap, input, opts.status_bar);
                for m in outgoing {
                    // A detach is answered with `Detached`, which ends the loop.
                    if write_frame(&mut tx, &m).await.is_err() {
                        break 'event "lost";
                    }
                }
                dirty = true;
                draw_now = true;
            }
            else => break "lost",
        }
    };
    stop.store(true, Ordering::Relaxed);
    drop(in_rx);
    let _ = input_thread.join();
    drop(guard);
    drop(term);
    match outcome {
        "detached" => println!("[detached from session {session}]"),
        "exited" => println!("[session {session} ended]"),
        "lost" => println!("[lost connection to the multiplexer server]"),
        "terminated" | "hangup" => println!("[detached from session {session} ({outcome})]"),
        _ => {
            if let Some(e) = state.failure {
                bail!("{e}");
            }
        }
    }
    Ok(0)
}

fn pane_page_rows(view: Option<&View>, pane: PaneId) -> usize {
    view.and_then(|v| v.panes.iter().find(|p| p.id == pane))
        .map_or(20, |p| usize::from(p.rect.inner().height.max(1)))
}

fn max_remote_offset(
    view: Option<&View>,
    pane: PaneId,
    remote_scrollback: &HashMap<PaneId, Vec<String>>,
) -> usize {
    let height = pane_page_rows(view, pane);
    remote_scrollback
        .get(&pane)
        .map_or(0, |lines| lines.len().saturating_sub(height))
}

fn handle_input(
    state: &mut AttachState,
    keymap: &mut Keymap,
    input: Input,
    status_bar: bool,
) -> Vec<ClientMsg> {
    let mut outgoing = Vec::new();
    match input {
        Input::Resize(c, r) => {
            let (pc, pr) = mux::pane_area((c, r), status_bar);
            outgoing.push(ClientMsg::Resize { cols: pc, rows: pr });
        }
        Input::Mouse(m) => {
            if state.show_help {
                if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
                    state.show_help = false;
                }
            } else if let Some(v) = &state.view {
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(target) = pane_at(&v.panes, m.column, m.row)
                            && !target.focused
                            && let Some(cur) = v.panes.iter().find(|p| p.focused)
                        {
                            for dir in focus_path(&v.panes, cur.id, target.id) {
                                outgoing.push(ClientMsg::Command(MuxCommand::Focus(dir)));
                            }
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        if let Some(target) = pane_at(&v.panes, m.column, m.row)
                            .or_else(|| v.panes.iter().find(|p| p.focused))
                        {
                            state.screens.scroll_up(target.id, MOUSE_SCROLL_LINES);
                        }
                    }
                    MouseEventKind::ScrollDown => {
                        if let Some(target) = pane_at(&v.panes, m.column, m.row)
                            .or_else(|| v.panes.iter().find(|p| p.focused))
                        {
                            state.screens.scroll_down(target.id, MOUSE_SCROLL_LINES);
                        }
                    }
                    _ => {}
                }
            }
        }
        Input::Key(k) => handle_key(state, keymap, k, &mut outgoing),
    }
    outgoing
}

fn handle_rename_key(buf: &mut String, k: KeyEvent, outgoing: &mut Vec<ClientMsg>) -> bool {
    match k.code {
        KeyCode::Enter => {
            let name = std::mem::take(buf);
            outgoing.push(ClientMsg::Command(MuxCommand::RenameWindow(name)));
            true
        }
        KeyCode::Esc => true,
        KeyCode::Char('c' | 'g') if k.modifiers.contains(KeyModifiers::CONTROL) => true,
        KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            buf.clear();
            false
        }
        KeyCode::Backspace => {
            buf.pop();
            false
        }
        KeyCode::Char(c)
            if !k
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !c.is_control() =>
        {
            buf.push(c);
            false
        }
        _ => false,
    }
}

fn handle_scrollback_key(
    screens: &mut Screens,
    view: Option<&View>,
    remote_scrollback: &HashMap<PaneId, Vec<String>>,
    pid: PaneId,
    remote_offset: &mut usize,
    k: KeyEvent,
) -> bool {
    let page = pane_page_rows(view, pid);
    let max_rem = max_remote_offset(view, pid, remote_scrollback);
    let scroll_up = |screens: &mut Screens, rem: &mut usize, n: usize| {
        if screens.scroll_up(pid, n) == 0 && max_rem > 0 {
            *rem = rem.saturating_add(n).min(max_rem);
        }
    };
    let scroll_down = |screens: &mut Screens, rem: &mut usize, n: usize| {
        if screens.is_scrolled(pid) {
            screens.scroll_down(pid, n);
        } else {
            *rem = rem.saturating_sub(n);
        }
    };
    match k.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            screens.reset_scroll(pid);
            return true;
        }
        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            screens.reset_scroll(pid);
            return true;
        }
        KeyCode::Up | KeyCode::Char('k') => scroll_up(screens, remote_offset, 1),
        KeyCode::Down | KeyCode::Char('j') => scroll_down(screens, remote_offset, 1),
        KeyCode::PageUp => scroll_up(screens, remote_offset, page),
        KeyCode::PageDown => scroll_down(screens, remote_offset, page),
        KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            scroll_up(screens, remote_offset, (page / 2).max(1));
        }
        KeyCode::Char('d') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            scroll_down(screens, remote_offset, (page / 2).max(1));
        }
        KeyCode::Char('g') | KeyCode::Home => scroll_up(screens, remote_offset, 100_000),
        KeyCode::Char('G') | KeyCode::End => {
            screens.reset_scroll(pid);
            *remote_offset = 0;
        }
        _ => {}
    }
    false
}

fn handle_key(
    state: &mut AttachState,
    keymap: &mut Keymap,
    k: KeyEvent,
    outgoing: &mut Vec<ClientMsg>,
) {
    if state.show_help {
        state.show_help = false;
        return;
    }
    match &mut state.mode {
        ClientMode::Rename(buf) => {
            if handle_rename_key(buf, k, outgoing) {
                state.mode = ClientMode::Normal;
            }
        }
        ClientMode::Scrollback {
            pane,
            remote_offset,
        } => {
            let pid = *pane;
            if handle_scrollback_key(
                &mut state.screens,
                state.view.as_ref(),
                &state.remote_scrollback,
                pid,
                remote_offset,
                k,
            ) {
                state.mode = ClientMode::Normal;
            }
        }
        ClientMode::Normal => match keymap.feed(k) {
            Action::Send(bytes) if !bytes.is_empty() => {
                if let Some(focused) = state
                    .view
                    .as_ref()
                    .and_then(|v| v.panes.iter().find(|p| p.focused))
                    && state.screens.is_scrolled(focused.id)
                {
                    state.screens.reset_scroll(focused.id);
                }
                outgoing.push(ClientMsg::Input(bytes));
            }
            Action::Command(MuxCommand::SwapPane(dir)) => {
                let resolved = state
                    .view
                    .as_ref()
                    .map_or(dir, |v| resolve_swap_dir(v, dir));
                outgoing.push(ClientMsg::Command(MuxCommand::SwapPane(resolved)));
            }
            Action::Command(c) => {
                outgoing.push(ClientMsg::Command(c));
            }
            Action::EnterScrollback => {
                if let Some(focused) = state
                    .view
                    .as_ref()
                    .and_then(|v| v.panes.iter().find(|p| p.focused))
                {
                    let pid = focused.id;
                    state.mode = ClientMode::Scrollback {
                        pane: pid,
                        remote_offset: 0,
                    };
                    outgoing.push(ClientMsg::Command(MuxCommand::GetScrollback(pid)));
                }
            }
            Action::StartRename => {
                let current = state
                    .view
                    .as_ref()
                    .and_then(|v| v.windows.iter().find(|w| w.active))
                    .map(|w| w.title.clone())
                    .unwrap_or_default();
                state.mode = ClientMode::Rename(current);
            }
            Action::ToggleHelp => {
                state.show_help = !state.show_help;
            }
            Action::Send(_) | Action::Ignore => {}
        },
    }
}

#[cfg(test)]
mod tests {
    use rushy_pty::{SessionId, SessionInfo, WindowInfo};

    use super::*;

    fn pane(id: u32, rect: Rect, focused: bool) -> PaneView {
        PaneView {
            id: PaneId(id),
            rect,
            focused,
            title: None,
            cwd: None,
        }
    }

    #[test]
    fn focus_path_reaches_clicked_pane() {
        let panes = vec![
            pane(1, Rect::new(0, 0, 40, 24), true),
            pane(2, Rect::new(40, 0, 40, 12), false),
            pane(3, Rect::new(40, 12, 40, 12), false),
        ];
        assert_eq!(
            focus_path(&panes, PaneId(1), PaneId(3)),
            vec![Dir::Right, Dir::Down]
        );
        assert_eq!(focus_path(&panes, PaneId(1), PaneId(1)), Vec::<Dir>::new());
    }

    #[test]
    fn osc_meta_scanner_tracks_title_and_percent_encoded_cwd() {
        let mut sc = OscMetaScanner::default();
        let u = sc.feed(b"\x1b]0;vim main.rs\x07\x1b]7;file://host/Users/me/my%20proj\x1b\\");
        assert_eq!(u.title.as_deref(), Some("vim main.rs"));
        assert_eq!(u.cwd.as_deref(), Some("/Users/me/my proj"));
    }

    #[test]
    fn formats_outer_osc_title_for_session_and_window() {
        let mut v = View {
            session: SessionInfo {
                id: SessionId(1),
                name: "dev".into(),
                windows: 1,
                panes: 1,
                attached: true,
            },
            windows: vec![WindowInfo {
                index: 0,
                active: true,
                panes: 1,
                title: String::new(),
                zoomed: false,
            }],
            panes: vec![pane(1, Rect::new(0, 0, 80, 23), true)],
        };
        assert_eq!(format_osc0_title(&v), "xsh mux: dev");
        v.windows[0].title = "logs\x07".into();
        assert_eq!(format_osc0_title(&v), "xsh mux: dev (logs)");
    }

    #[test]
    fn pad_bar_text_fills_full_width() {
        let s = pad_bar_text(" xsh: err", 20);
        assert_eq!(Span::raw(&s).width(), 20);
    }
}
