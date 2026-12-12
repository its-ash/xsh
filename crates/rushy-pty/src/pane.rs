//! One PTY-backed pane: child process, reader, writer, and screen state.

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;

use crate::{Error, Result};

const SCROLLBACK: usize = 2_000;
const READ_CHUNK: usize = 8_192;
const INPUT_QUEUE: usize = 512;
const MAX_OSC7_LEN: usize = 4_096;
/// Widest pane; larger requests are clamped to keep the emulator's screen small.
pub(crate) const MAX_COLS: u16 = 2_000;
/// Tallest pane; larger requests are clamped to keep the emulator's screen small.
pub(crate) const MAX_ROWS: u16 = 1_000;

/// Smallest pane side. `vt100` 0.15 panics when a line wraps on a one-row
/// screen (or a wide character meets a one-column one), so every pane is at
/// least 2 x 2.
pub(crate) const MIN_SIDE: u16 = 2;

fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(MIN_SIDE, MAX_COLS),
        rows.clamp(MIN_SIDE, MAX_ROWS),
    )
}

/// Pane identifier, unique per server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneId(pub u32);

impl std::fmt::Display for PaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// Something that happened in a pane, delivered on the manager's event channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEvent {
    /// Bytes the child wrote to the terminal.
    Output(PaneId, Vec<u8>),
    /// The child exited or the PTY closed.
    Exited(PaneId),
}

/// The program each new pane runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCommand {
    /// Executable path.
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<String>,
    /// Working directory for new panes; `None` inherits the server's.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
}

impl PaneCommand {
    /// Runs `program` with no arguments.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
        }
    }
}

fn pty_err(e: impl std::fmt::Display) -> Error {
    Error::Pty(e.to_string())
}

/// Incremental parser for OSC 7 (`ESC ] 7 ; file://host/path BEL|ST`) sequences
/// so pane working directory stays current across `cd` without unsafe syscalls.
#[derive(Default)]
struct Osc7Scanner {
    state: Osc7State,
    buf: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Osc7State {
    #[default]
    Ground,
    Esc,
    Osc,
    Osc7,
    Payload,
    PayloadEsc,
}

impl Osc7Scanner {
    fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        let mut latest = None;
        for &b in bytes {
            match self.state {
                Osc7State::Ground => {
                    if b == 0x1b {
                        self.state = Osc7State::Esc;
                    }
                }
                Osc7State::Esc => {
                    self.state = match b {
                        b']' => Osc7State::Osc,
                        0x1b => Osc7State::Esc,
                        _ => Osc7State::Ground,
                    };
                }
                Osc7State::Osc => {
                    self.state = match b {
                        b'7' => Osc7State::Osc7,
                        0x1b => Osc7State::Esc,
                        _ => Osc7State::Ground,
                    };
                }
                Osc7State::Osc7 => {
                    if b == b';' {
                        self.buf.clear();
                        self.state = Osc7State::Payload;
                    } else if b == 0x1b {
                        self.state = Osc7State::Esc;
                    } else {
                        self.state = Osc7State::Ground;
                    }
                }
                Osc7State::Payload => match b {
                    0x07 => {
                        if let Some(dir) = parse_osc7_uri(&self.buf) {
                            latest = Some(dir);
                        }
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    }
                    0x1b => self.state = Osc7State::PayloadEsc,
                    _ if self.buf.len() < MAX_OSC7_LEN => self.buf.push(b),
                    _ => {
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    }
                },
                Osc7State::PayloadEsc => {
                    if b == b'\\' {
                        if let Some(dir) = parse_osc7_uri(&self.buf) {
                            latest = Some(dir);
                        }
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    } else {
                        self.buf.clear();
                        self.state = if b == 0x1b {
                            Osc7State::Esc
                        } else {
                            Osc7State::Ground
                        };
                    }
                }
            }
        }
        latest
    }
}

fn parse_osc7_uri(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim();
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

/// Terminal emulator plus a bounded plain-text scrollback ring buffer.
///
/// `vt100` 0.15 panics in `Grid::visible_rows` whenever `scrollback_offset`
/// exceeds the screen height (`rows_len - scrollback_offset`), so we capture
/// scrolled-off lines incrementally while keeping `scrollback_offset <= rows`.
struct ScreenBuffer {
    parser: vt100::Parser,
    scrollback: VecDeque<String>,
}

impl ScreenBuffer {
    fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, SCROLLBACK),
            scrollback: VecDeque::new(),
        }
    }

    fn set_size(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(rows, cols);
    }

    fn process(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let (rows, cols) = self.parser.screen().size();
        let rows_usize = usize::from(rows);
        let cols_usize = usize::from(cols);
        let max_lines = (rows_usize / 2).max(1);
        let max_bytes = (rows_usize.saturating_mul(cols_usize) / 2).max(1);

        let mut offset = 0;
        while offset < bytes.len() {
            let end = next_chunk_end(bytes, offset, max_lines, max_bytes);
            self.process_piece(&bytes[offset..end], rows_usize, cols);
            offset = end;
        }
    }

    fn process_piece(&mut self, piece: &[u8], rows_usize: usize, cols: u16) {
        if self.parser.screen().alternate_screen() {
            self.parser.process(piece);
            return;
        }
        self.parser.set_scrollback(1);
        let prev_off = self.parser.screen().scrollback();
        self.parser.process(piece);
        let scrolled = if prev_off > 0 {
            self.parser.screen().scrollback().saturating_sub(prev_off)
        } else {
            self.parser.set_scrollback(rows_usize);
            self.parser.screen().scrollback()
        };
        let take = scrolled.min(rows_usize);
        if take > 0 {
            self.parser.set_scrollback(take);
            for line in self.parser.screen().rows(0, cols).take(take) {
                if self.scrollback.len() == SCROLLBACK {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(line);
            }
        }
        self.parser.set_scrollback(0);
    }

    fn scrollback_lines(&self) -> Vec<String> {
        let (rows, cols) = self.parser.screen().size();
        let mut lines = Vec::with_capacity(self.scrollback.len() + usize::from(rows));
        lines.extend(self.scrollback.iter().cloned());
        lines.extend(self.parser.screen().rows(0, cols));
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines
    }
}

fn next_chunk_end(bytes: &[u8], start: usize, max_lines: usize, max_bytes: usize) -> usize {
    let limit = bytes.len().min(start.saturating_add(max_bytes));
    let mut lines = 0usize;
    for (i, &b) in bytes[start..limit].iter().enumerate() {
        if b == b'\n' {
            lines += 1;
            if lines >= max_lines {
                return start + i + 1;
            }
        }
    }
    limit
}

/// A pane: the PTY master, its child, and a terminal emulator tracking the screen.
///
/// A reader thread copies child output into the emulator and onto the bounded
/// event channel; a writer thread drains input into the PTY so a slow child
/// never blocks the async runtime.
pub struct Pane {
    /// Pane id.
    pub id: PaneId,
    /// PTY master, used for resizing.
    pub pty: Box<dyn MasterPty + Send>,
    input: mpsc::SyncSender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    screen: Arc<Mutex<ScreenBuffer>>,
    cwd: Arc<Mutex<Option<String>>>,
    size: (u16, u16),
}

impl std::fmt::Debug for Pane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pane")
            .field("id", &self.id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Pane {
    /// Spawns `cmd` on a new PTY of `cols` x `rows`.
    ///
    /// # Errors
    ///
    /// Fails if the PTY cannot be opened or the program cannot start.
    pub fn spawn(
        id: PaneId,
        cmd: &PaneCommand,
        cols: u16,
        rows: u16,
        events: Sender<PaneEvent>,
    ) -> Result<Self> {
        let (cols, rows) = clamp_size(cols, rows);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(pty_err)?;
        let mut builder = CommandBuilder::new(&cmd.program);
        builder.args(&cmd.args);
        if let Some(cwd) = &cmd.cwd {
            builder.cwd(cwd);
        }
        builder.env("TERM", "xterm-256color");
        for (k, v) in &cmd.env {
            builder.env(k, v);
        }
        let mut child = pair.slave.spawn_command(builder).map_err(pty_err)?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(pty_err(e));
            }
        };
        let mut writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(pty_err(e));
            }
        };
        let screen = Arc::new(Mutex::new(ScreenBuffer::new(rows, cols)));
        let cwd = Arc::new(Mutex::new(
            cmd.cwd.as_ref().map(|p| p.display().to_string()),
        ));

        let (input, input_rx) = mpsc::sync_channel::<Vec<u8>>(INPUT_QUEUE);
        std::thread::spawn(move || {
            while let Ok(bytes) = input_rx.recv() {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        });

        let parser = Arc::clone(&screen);
        let cwd_track = Arc::clone(&cwd);
        let out = events.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; READ_CHUNK];
            let mut osc7 = Osc7Scanner::default();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = buf.get(..n).unwrap_or_default().to_vec();
                        if let Some(dir) = osc7.feed(&chunk)
                            && let Ok(mut guard) = cwd_track.lock()
                        {
                            *guard = Some(dir);
                        }
                        if let Ok(mut p) = parser.lock() {
                            p.process(&chunk);
                        }
                        if out.blocking_send(PaneEvent::Output(id, chunk)).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = out.blocking_send(PaneEvent::Exited(id));
        });

        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = events.blocking_send(PaneEvent::Exited(id));
        });

        Ok(Self {
            id,
            pty: pair.master,
            input,
            killer,
            screen,
            cwd,
            size: (cols, rows),
        })
    }

    /// Queues bytes for the child's input.
    pub fn write(&self, bytes: &[u8]) {
        let _ = self.input.try_send(bytes.to_vec());
    }

    /// Resizes the PTY and the emulator; the child receives `SIGWINCH`.
    ///
    /// # Errors
    ///
    /// Fails if the PTY rejects the new size.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = clamp_size(cols, rows);
        if self.size == (cols, rows) {
            return Ok(());
        }
        let prev = self.size;
        if let Ok(mut p) = self.screen.lock() {
            p.set_size(rows, cols);
        }
        if let Err(e) = self.pty.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            if let Ok(mut p) = self.screen.lock() {
                p.set_size(prev.1, prev.0);
            }
            return Err(pty_err(e));
        }
        self.size = (cols, rows);
        Ok(())
    }

    /// Current size as `(cols, rows)`.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Escape sequences that redraw the current screen on a fresh terminal.
    #[must_use]
    pub fn snapshot(&self) -> Vec<u8> {
        self.screen
            .lock()
            .map(|p| p.parser.screen().state_formatted())
            .unwrap_or_default()
    }

    /// Plain-text screen contents.
    #[must_use]
    pub fn contents(&self) -> String {
        self.screen
            .lock()
            .map(|p| p.parser.screen().contents())
            .unwrap_or_default()
    }

    /// Current terminal title reported via OSC 0/2, if non-empty.
    #[must_use]
    pub fn title(&self) -> Option<String> {
        self.screen
            .lock()
            .ok()
            .map(|p| p.parser.screen().title().to_owned())
            .filter(|t| !t.is_empty())
    }

    /// Current working directory of the pane (initial or reported via OSC 7).
    #[must_use]
    pub fn cwd(&self) -> Option<String> {
        self.cwd.lock().ok().and_then(|g| g.clone())
    }

    /// Scrollback history followed by visible screen lines, oldest first.
    #[must_use]
    pub fn scrollback(&self) -> Vec<String> {
        self.screen
            .lock()
            .map(|p| p.scrollback_lines())
            .unwrap_or_default()
    }

    /// Kills the child process.
    pub fn kill(&mut self) {
        let _ = self.killer.kill();
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smallest_screen_survives_wrapping_output() {
        let (cols, rows) = clamp_size(1, 1);
        let mut p = vt100::Parser::new(rows, cols, 0);
        p.process("wrapping text 日本語\r\nmore\r\n".repeat(20).as_bytes());
        assert_eq!(p.screen().size(), (2, 2));
    }

    #[test]
    fn sizes_are_clamped() {
        assert_eq!(clamp_size(0, 0), (2, 2));
        assert_eq!(clamp_size(1, 1), (2, 2));
        assert_eq!(clamp_size(80, 24), (80, 24));
        assert_eq!(clamp_size(u16::MAX, u16::MAX), (MAX_COLS, MAX_ROWS));
    }

    #[test]
    fn osc7_scanner_parses_bel_st_chunks_and_percent_encoding() {
        let mut s = Osc7Scanner::default();
        assert_eq!(
            s.feed(b"\x1b]7;file://mac.local/Users/ash/my%20app\x07"),
            Some("/Users/ash/my app".to_owned())
        );
        // Split across multiple chunks with ST terminator.
        assert_eq!(s.feed(b"prefix\x1b]7;file://"), None);
        assert_eq!(s.feed(b"/tmp/proj"), None);
        assert_eq!(s.feed(b"\x1b\\tail"), Some("/tmp/proj".to_owned()));
        // Invalid URI does not panic or emit garbage.
        assert_eq!(s.feed(b"\x1b]7;https://example.com\x07"), None);
    }

    #[test]
    fn extract_scrollback_returns_all_lines_in_order() {
        let mut buf = ScreenBuffer::new(4, 20);
        for i in 0..10 {
            buf.process(format!("line-{i}\r\n").as_bytes());
        }
        let expected: Vec<String> = (0..10).map(|i| format!("line-{i}")).collect();
        assert_eq!(buf.scrollback_lines(), expected);
        assert_eq!(buf.parser.screen().scrollback(), 0);

        // Large single burst beyond SCROLLBACK stays bounded without panicking.
        let mut burst = String::new();
        for i in 0..2_100 {
            use std::fmt::Write as _;
            let _ = write!(burst, "row-{i}\r\n");
        }
        let mut big = ScreenBuffer::new(4, 20);
        big.process(burst.as_bytes());
        let lines = big.scrollback_lines();
        assert!(lines.len() <= SCROLLBACK + 4);
        assert_eq!(lines.last().map(String::as_str), Some("row-2099"));
        assert!(lines.iter().any(|l| l == "row-500"));
    }
}
