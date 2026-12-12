//! Execution of syntax trees: lists, pipelines, compound commands,
//! functions, built-ins, external processes, and redirection.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, ErrorKind, IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::io::{FdFlags, fcntl_setfd};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command as Proc};
use tokio::signal::unix::{SignalKind, signal as unix_signal};
use tokio::task::JoinHandle;

use crate::ast::{
    AndOr, Assign, CaseEnd, Command, Compound, Connector, List, Param, ParamOp, Pipe, Redir,
    RedirOp, Seg, Simple,
};
use crate::builtins::{self, Output};
use crate::expand::{Exp, split_fields};
use crate::glob::Compiled;
use crate::jobs::{BgTask, JobTable, STOPPED_STATUS, TerminalGuard, child_stopped};
use crate::state::{ArrayKind, ShellState};
use crate::test::{self, Tok};
use crate::{Result, arith, glob, parser};

const ARITH_CACHE_CAP: usize = 32;
const GLOB_CACHE_CAP: usize = 32;

const TEE_KEEP: usize = 32 * 1024;
/// How long to wait for a tee to drain after its command has exited. A
/// helper the command left running (an SSH control master, a credential
/// daemon) can hold the output open; the shell must not wait for it.
const TEE_GRACE: Duration = Duration::from_millis(300);
const PROC_SUBST_GRACE: Duration = Duration::from_secs(2);
const MAX_NESTING: u32 = 1000;

/// A boxed future, for recursion.
pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// How control leaves a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ctl {
    Normal,
    Break(u32),
    Continue(u32),
    Return,
    Exit(i32),
    Abort,
}

#[derive(Debug, Default)]
pub(crate) struct InBuf {
    data: Vec<u8>,
    pos: usize,
}

/// Buffered reader for seekable input files; rewinds before handing the raw fd
/// to an external process so child processes see the exact kernel offset.
#[derive(Debug)]
pub(crate) struct FileInput {
    file: Arc<std::fs::File>,
    buf: Vec<u8>,
    pos: usize,
    seekable: Option<bool>,
}

impl FileInput {
    fn new(file: Arc<std::fs::File>) -> Self {
        Self {
            file,
            buf: Vec::new(),
            pos: 0,
            seekable: None,
        }
    }

    fn is_seekable(&mut self) -> bool {
        if let Some(s) = self.seekable {
            return s;
        }
        let s = (&*self.file).stream_position().is_ok();
        self.seekable = Some(s);
        s
    }

    fn rewind_and_clone(&mut self) -> io::Result<std::fs::File> {
        let unread = self.buf.len().saturating_sub(self.pos);
        if unread > 0 {
            if let Ok(back) = i64::try_from(unread) {
                let _ = (&*self.file).seek(SeekFrom::Current(-back));
            }
            self.buf.clear();
            self.pos = 0;
        }
        self.file.try_clone()
    }

    fn read_record(&mut self, delim: u8, max_chars: Option<usize>) -> io::Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        if let Some(limit) = max_chars {
            if limit == 0 {
                return Ok((out, false));
            }
            return self.read_n_chars(limit);
        }
        if !self.is_seekable() {
            let mut r: &std::fs::File = &self.file;
            let mut byte = [0u8; 1];
            loop {
                match r.read(&mut byte)? {
                    0 => return Ok((out, true)),
                    _ if byte[0] == delim => return Ok((out, false)),
                    _ => out.push(byte[0]),
                }
            }
        }
        loop {
            if self.pos < self.buf.len() {
                let rest = &self.buf[self.pos..];
                if let Some(i) = rest.iter().position(|&b| b == delim) {
                    out.extend_from_slice(&rest[..i]);
                    self.pos += i + 1;
                    return Ok((out, false));
                }
                out.extend_from_slice(rest);
                self.pos = self.buf.len();
            }
            self.buf.resize(8192, 0);
            let n = (&*self.file).read(&mut self.buf)?;
            self.buf.truncate(n);
            self.pos = 0;
            if n == 0 {
                return Ok((out, true));
            }
        }
    }

    fn read_n_chars(&mut self, limit: usize) -> io::Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        let mut count = 0usize;
        let mut byte = [0u8; 1];
        while count < limit {
            let b = if self.pos < self.buf.len() {
                let v = self.buf[self.pos];
                self.pos += 1;
                v
            } else {
                let mut r: &std::fs::File = &self.file;
                if r.read(&mut byte)? == 0 {
                    return Ok((out, true));
                }
                byte[0]
            };
            out.push(b);
            // Count UTF-8 leading bytes (not continuation bytes 0b10xxxxxx).
            if (b & 0xc0) != 0x80 {
                count += 1;
            }
        }
        Ok((out, false))
    }
}

/// Where a command reads standard input from.
#[derive(Debug, Clone)]
pub(crate) enum Input {
    Inherit,
    Null,
    File(Arc<Mutex<FileInput>>),
    Buf(Arc<Mutex<InBuf>>),
}

impl Input {
    pub(crate) fn file(file: Arc<std::fs::File>) -> Self {
        Self::File(Arc::new(Mutex::new(FileInput::new(file))))
    }
}

/// Where a command writes an output stream.
#[derive(Debug, Clone)]
pub(crate) enum Sink {
    Stdout,
    Stderr,
    Null,
    File(Arc<std::fs::File>),
    Buf(Arc<Mutex<Vec<u8>>>),
}

/// An extra redirected file descriptor (`3>`, `3<`, `3<>`, ...).
#[derive(Debug, Clone)]
pub(crate) enum ExtraFd {
    In(Input),
    Out(Sink),
    ReadWrite(Arc<std::fs::File>),
}

/// Standard and extra streams of a command.
#[derive(Debug, Clone)]
pub(crate) struct Io {
    pub(crate) input: Input,
    pub(crate) out: Sink,
    pub(crate) err: Sink,
    pub(crate) extra: BTreeMap<u32, ExtraFd>,
}

impl Default for Io {
    fn default() -> Self {
        Self {
            input: Input::Inherit,
            out: Sink::Stdout,
            err: Sink::Stderr,
            extra: BTreeMap::new(),
        }
    }
}

fn buf_input(data: Vec<u8>) -> Input {
    Input::Buf(Arc::new(Mutex::new(InBuf { data, pos: 0 })))
}

#[derive(Debug)]
pub(crate) enum Reader {
    OutTee(JoinHandle<Vec<u8>>),
    ErrTee(JoinHandle<Vec<u8>>),
    Fill(JoinHandle<()>),
}

impl Reader {
    fn abort(&self) {
        match self {
            Self::OutTee(h) | Self::ErrTee(h) => h.abort(),
            Self::Fill(h) => h.abort(),
        }
    }
}

/// Drains finished output/error tee tasks into shell state within `TEE_GRACE`.
pub(crate) async fn drain_readers(readers: Vec<Reader>, state: &mut ShellState) {
    for r in readers {
        match r {
            Reader::OutTee(mut h) => match tokio::time::timeout(TEE_GRACE, &mut h).await {
                Ok(Ok(b)) => state.push_stdout(&b),
                Ok(Err(_)) => {}
                Err(_) => h.abort(),
            },
            Reader::ErrTee(mut h) => match tokio::time::timeout(TEE_GRACE, &mut h).await {
                Ok(Ok(b)) => state.push_stderr(&b),
                Ok(Err(_)) => {}
                Err(_) => h.abort(),
            },
            Reader::Fill(h) => {
                let _ = h.await;
            }
        }
    }
}

pub(crate) struct Spawned {
    child: Child,
    readers: Vec<Reader>,
}

pub(crate) enum SimpleRes {
    Done(Ctl),
    Spawned(Spawned),
}

enum Plan {
    Direct,
    OutTee,
    ErrTee,
    Fill(Arc<Mutex<Vec<u8>>>),
    /// Standard error goes to a pseudo-terminal; this reads its other end.
    ErrPty(PtyReader),
}

/// The reading end of a pseudo-terminal. It is non-blocking and read
/// through the reactor like a pipe, so a helper that the command leaves
/// running (and that keeps the terminal open) ties up no thread.
type PtyReader = tokio::net::unix::pipe::Receiver;

/// Opens a pseudo-terminal for a child's standard error, so programs that
/// show progress only on a terminal (`git clone`, `curl`, `cargo`) behave
/// as they do in any other terminal while xsh keeps a copy of the text.
/// Returns the reading end and the child's end, or `None` when our own
/// standard error is not a terminal or no pseudo-terminal is available.
fn err_pty() -> Option<(PtyReader, OwnedFd)> {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::ioctl_fionbio;
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{
        OptionalActions, OutputModes, tcgetattr, tcgetwinsize, tcsetattr, tcsetwinsize,
    };
    let stderr = io::stderr();
    if !stderr.is_terminal() {
        return None;
    }
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).ok()?;
    fcntl_setfd(&master, FdFlags::CLOEXEC).ok()?;
    ioctl_fionbio(&master, true).ok()?;
    grantpt(&master).ok()?;
    unlockpt(&master).ok()?;
    let name = ptsname(&master, Vec::new()).ok()?;
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let slave = open(name.as_c_str(), flags, Mode::empty()).ok()?;
    if let Ok(mut t) = tcgetattr(&slave) {
        t.output_modes.remove(OutputModes::OPOST);
        let _ = tcsetattr(&slave, OptionalActions::Now, &t);
    }
    if let Ok(size) = tcgetwinsize(&stderr) {
        let _ = tcsetwinsize(&slave, size);
    }
    let reader = PtyReader::from_owned_fd_unchecked(master).ok()?;
    Some((reader, slave))
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    status.signal().map_or(1, |sig| 128 + sig)
}

/// Creates a close-on-exec OS pipe pair `(read_end, write_end)`.
fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (r, w) = rustix::pipe::pipe().map_err(io::Error::from)?;
    fcntl_setfd(&r, FdFlags::CLOEXEC).map_err(io::Error::from)?;
    fcntl_setfd(&w, FdFlags::CLOEXEC).map_err(io::Error::from)?;
    Ok((r, w))
}

/// Copies a child's output to our stdout or stderr while keeping the last
/// 32 KiB.
fn tee(mut src: impl AsyncRead + Unpin + Send + 'static, to_stdout: bool) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut out: Box<dyn AsyncWrite + Unpin + Send> = if to_stdout {
            Box::new(tokio::io::stdout())
        } else {
            Box::new(tokio::io::stderr())
        };
        let mut buf = vec![0u8; 4096];
        let mut keep: Vec<u8> = Vec::new();
        loop {
            match src.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = buf.get(..n).unwrap_or_default();
                    let _ = out.write_all(chunk).await;
                    let _ = out.flush().await;
                    keep.extend_from_slice(chunk);
                    if keep.len() > TEE_KEEP * 2 {
                        let cut = keep.len() - TEE_KEEP;
                        keep.drain(..cut);
                    }
                }
            }
        }
        keep
    })
}

fn fill(
    mut src: impl AsyncRead + Unpin + Send + 'static,
    buf: Arc<Mutex<Vec<u8>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = vec![0u8; 8192];
        loop {
            match src.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut g) = buf.lock() {
                        g.extend_from_slice(chunk.get(..n).unwrap_or_default());
                    }
                }
            }
        }
    })
}

/// Writes `bytes` to stdout, returning `Ok(true)` if `BrokenPipe` occurred.
fn write_stdout(bytes: &[u8]) -> io::Result<bool> {
    if bytes.is_empty() {
        return Ok(false);
    }
    let mut out = io::stdout().lock();
    match out.write_all(bytes) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(true),
        other => other?,
    }
    if !bytes.ends_with(b"\n") {
        match out.flush() {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(true),
            other => other?,
        }
    }
    Ok(false)
}

/// Writes `bytes` to stderr, returning `Ok(true)` if `BrokenPipe` occurred.
fn write_stderr(bytes: &[u8]) -> io::Result<bool> {
    if bytes.is_empty() {
        return Ok(false);
    }
    let mut err = io::stderr().lock();
    match err.write_all(bytes) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(true),
        other => other?,
    }
    if !bytes.ends_with(b"\n") {
        match err.flush() {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(true),
            other => other?,
        }
    }
    Ok(false)
}

fn is_external_stage(cmd: &Command, state: &ShellState) -> bool {
    let Command::Simple(s) = cmd else {
        return false;
    };
    if !s.decl_arrays.is_empty() {
        return false;
    }
    let Some(name) = s.words.first().and_then(crate::ast::Word::plain) else {
        return false;
    };
    if state.functions().contains_key(name) || builtins::is_builtin(name) {
        return false;
    }
    if s.words.len() == 1
        && s.assigns.is_empty()
        && state.options().autocd
        && state.resolve(name).is_dir()
        && !builtins::has_program(name, state)
    {
        return false;
    }
    true
}

fn format_time(elapsed: Duration, posix: bool) -> String {
    let secs = elapsed.as_secs_f64();
    if posix {
        format!("real {secs:.2}\nuser 0.00\nsys 0.00\n")
    } else {
        let mins = elapsed.as_secs() / 60;
        let rem = secs % 60.0;
        format!("\nreal\t{mins}m{rem:.3}s\nuser\t0m0.000s\nsys\t0m0.000s\n")
    }
}

/// Runs an async subshell pipeline/substitution task on a blocking pool thread
/// with its own single-threaded Tokio runtime so synchronous pipe I/O never
/// stalls a single-threaded caller runtime.
fn spawn_isolated<F, Fut, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = T>,
    T: Default + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(|_| T::default(), |rt| rt.block_on(f()))
    })
}

enum SyncAndOr {
    Done(Result<Ctl>),
    Resume { from: usize, eligible: bool },
}

/// Runs commands against shell state.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Ctx<'a> {
    pub(crate) state: &'a mut ShellState,
    pub(crate) jobs: &'a mut JobTable,
    pub(crate) text: String,
    pub(crate) temps: Vec<tempfile::NamedTempFile>,
    proc_fds: Vec<OwnedFd>,
    proc_out_fds: Vec<OwnedFd>,
    pending_proc_outs: Vec<(List, OwnedFd)>,
    proc_tasks: Vec<JoinHandle<()>>,
    pub(crate) top: bool,
    root_io: bool,
    cond: u32,
    loops: u32,
    funcs: u32,
    sources: u32,
    depth: u32,
    background: bool,
    pipe_pgid: Option<u32>,
    in_trap: bool,
    in_hook: bool,
    subst_status: Option<i32>,
    arith_cache: Vec<(String, arith::Expr)>,
    glob_cache: Vec<(String, Compiled)>,
}

impl<'a> Ctx<'a> {
    pub(crate) fn new(state: &'a mut ShellState, jobs: &'a mut JobTable, text: String) -> Self {
        Self {
            state,
            jobs,
            text,
            temps: Vec::new(),
            proc_fds: Vec::new(),
            proc_out_fds: Vec::new(),
            pending_proc_outs: Vec::new(),
            proc_tasks: Vec::new(),
            top: true,
            root_io: false,
            cond: 0,
            loops: 0,
            funcs: 0,
            sources: 0,
            depth: 0,
            background: false,
            pipe_pgid: None,
            in_trap: false,
            in_hook: false,
            subst_status: None,
            arith_cache: Vec::new(),
            glob_cache: Vec::new(),
        }
    }

    pub(crate) fn with_root_io(mut self) -> Self {
        self.root_io = true;
        self
    }

    fn sub<'b>(&'b mut self, state: &'b mut ShellState) -> Ctx<'b> {
        Ctx {
            state,
            jobs: &mut *self.jobs,
            text: self.text.clone(),
            temps: Vec::new(),
            proc_fds: Vec::new(),
            proc_out_fds: Vec::new(),
            pending_proc_outs: Vec::new(),
            proc_tasks: Vec::new(),
            top: false,
            root_io: false,
            cond: 0,
            loops: 0,
            funcs: self.funcs,
            sources: self.sources,
            depth: self.depth + 1,
            background: false,
            pipe_pgid: None,
            in_trap: self.in_trap,
            in_hook: self.in_hook,
            subst_status: None,
            arith_cache: Vec::new(),
            glob_cache: Vec::new(),
        }
    }

    pub(crate) fn eval_arith_cached(&mut self, text: &str) -> Exp<i64> {
        if let Some(idx) = self.arith_cache.iter().position(|(s, _)| s == text) {
            let expr = &self.arith_cache[idx].1;
            return arith::eval_expr(expr, self.state)
                .map_err(|e| format!("xsh: {}: {e}", text.trim()));
        }
        let expr = arith::parse(text).map_err(|e| format!("xsh: {}: {e}", text.trim()))?;
        let res =
            arith::eval_expr(&expr, self.state).map_err(|e| format!("xsh: {}: {e}", text.trim()));
        if self.arith_cache.len() < ARITH_CACHE_CAP {
            self.arith_cache.push((text.to_owned(), expr));
        }
        res
    }

    pub(crate) fn compiled_glob(&mut self, pat: &str) -> Compiled {
        if let Some(idx) = self.glob_cache.iter().position(|(s, _)| s == pat) {
            return self.glob_cache[idx].1.clone();
        }
        let c = Compiled::new(pat);
        if self.glob_cache.len() < GLOB_CACHE_CAP {
            self.glob_cache.push((pat.to_owned(), c.clone()));
        }
        c
    }

    /// Spawns `<(body)` backed by a real OS pipe exposed via `/dev/fd/N`.
    pub(crate) fn spawn_proc_in(&mut self, body: &List) -> Result<String> {
        let (read_fd, write_fd) = rustix::pipe::pipe().map_err(io::Error::from)?;
        // Keep `read_fd` inheritable by the target command; hide `write_fd`
        // from unrelated children so EOF is delivered as soon as the task ends.
        fcntl_setfd(&write_fd, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        let fd_num = read_fd.as_raw_fd();
        let w_file = Arc::new(std::fs::File::from(write_fd));
        let mut st = self.state.bg_subshell_clone();
        let body = body.clone();
        let text = self.text.clone();
        let handle = spawn_isolated(move || async move {
            let mut jobs = JobTable::default();
            let io = Io {
                out: Sink::File(w_file),
                ..st.persistent_io().clone()
            };
            let mut ctx = Ctx::new(&mut st, &mut jobs, text);
            ctx.top = false;
            ctx.background = true;
            let _ = ctx.run_list(&body, &io).await;
        });
        self.proc_fds.push(read_fd);
        self.proc_tasks.push(handle);
        Ok(format!("/dev/fd/{fd_num}"))
    }

    /// Prepares `>(body)` backed by a real OS pipe exposed via `/dev/fd/N`.
    /// The consumer task starts once the main command spawns or opens its
    /// redirections, preventing the consumer from inheriting the write end.
    pub(crate) fn prepare_proc_out(&mut self, body: &List) -> Result<String> {
        let (read_fd, write_fd) = rustix::pipe::pipe().map_err(io::Error::from)?;
        fcntl_setfd(&read_fd, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        let fd_num = write_fd.as_raw_fd();
        self.proc_out_fds.push(write_fd);
        self.pending_proc_outs.push((body.clone(), read_fd));
        Ok(format!("/dev/fd/{fd_num}"))
    }

    /// Drops shell-owned write ends of `>(body)` and launches their consumer
    /// tasks concurrently with the main command.
    fn activate_proc_outs(&mut self) {
        self.proc_out_fds.clear();
        let pending = std::mem::take(&mut self.pending_proc_outs);
        for (body, read_fd) in pending {
            let r_file = Arc::new(std::fs::File::from(read_fd));
            let mut st = self.state.bg_subshell_clone();
            let text = self.text.clone();
            let handle = spawn_isolated(move || async move {
                let mut jobs = JobTable::default();
                let io = Io {
                    input: Input::file(r_file),
                    ..st.persistent_io().clone()
                };
                let mut ctx = Ctx::new(&mut st, &mut jobs, text);
                ctx.top = false;
                ctx.background = true;
                let _ = ctx.run_list(&body, &io).await;
            });
            self.proc_tasks.push(handle);
        }
    }

    async fn cleanup_proc_subst(&mut self, fd_mark: usize, task_mark: usize) {
        self.activate_proc_outs();
        self.proc_fds.truncate(fd_mark);
        let tasks: Vec<JoinHandle<()>> = self.proc_tasks.drain(task_mark..).collect();
        for mut h in tasks {
            if tokio::time::timeout(PROC_SUBST_GRACE, &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
    }

    /// Writes to a sink, recording terminal output for the logs. Returns
    /// `Ok(true)` if the write hit `BrokenPipe` (caller should exit quietly
    /// with status 141).
    pub(crate) fn write_sink(&mut self, sink: &Sink, bytes: &[u8]) -> Result<bool> {
        if bytes.is_empty() {
            return Ok(false);
        }
        match sink {
            Sink::Stdout => {
                let broken = write_stdout(bytes)?;
                if !broken {
                    self.state.push_stdout(bytes);
                }
                return Ok(broken);
            }
            Sink::Stderr => {
                self.state.push_stderr(bytes);
                let broken = write_stderr(bytes)?;
                return Ok(broken);
            }
            Sink::Null => {}
            Sink::File(f) => {
                let mut w: &std::fs::File = f;
                match w.write_all(bytes) {
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(true),
                    other => other?,
                }
            }
            Sink::Buf(b) => {
                if let Ok(mut g) = b.lock() {
                    g.extend_from_slice(bytes);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn write_err(&mut self, io: &Io, msg: &str) -> Result<()> {
        let mut text = msg.to_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let _ = self.write_sink(&io.err, text.as_bytes())?;
        Ok(())
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "each builtin result is used once"
    )]
    fn emit(&mut self, out: Output, io: &Io) -> Result<Ctl> {
        let broken_out = self.write_sink(&io.out, out.stdout.as_bytes())?;
        let _ = self.write_sink(&io.err, out.stderr.as_bytes())?;
        if broken_out {
            self.state.set_last_status(141);
            return Ok(if self.background {
                Ctl::Exit(141)
            } else {
                Ctl::Abort
            });
        }
        self.state.set_last_status(out.status);
        Ok(out.exit.map_or(Ctl::Normal, Ctl::Exit))
    }

    fn abort(&mut self, io: &Io, msg: &str) -> Result<SimpleRes> {
        self.write_err(io, msg)?;
        self.state.set_last_status(1);
        Ok(SimpleRes::Done(Ctl::Abort))
    }

    fn item_io<'b>(&self, io: &'b Io) -> Cow<'b, Io> {
        if self.root_io {
            Cow::Owned(self.state.persistent_io().clone())
        } else if !self.state.persistent_io().extra.is_empty() {
            let mut merged = io.clone();
            for (fd, entry) in &self.state.persistent_io().extra {
                merged.extra.entry(*fd).or_insert_with(|| entry.clone());
            }
            Cow::Owned(merged)
        } else {
            Cow::Borrowed(io)
        }
    }

    pub(crate) fn run_list<'s>(&'s mut self, list: &'s List, io: &'s Io) -> BoxFut<'s, Ctl> {
        self.run_list_from(list, 0, io)
    }

    fn run_list_from<'s>(
        &'s mut self,
        list: &'s List,
        start: usize,
        io: &'s Io,
    ) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            for item in &list.0[start..] {
                if self.top {
                    self.state.begin_capture(&self.text);
                }
                self.state.set_lineno(item.line);
                let cur_io = self.item_io(io);
                let ctl = if item.background {
                    self.background_item(&item.and_or, &cur_io).await?
                } else {
                    match self.try_run_and_or_sync(&item.and_or, &cur_io) {
                        SyncAndOr::Done(res) => res?,
                        SyncAndOr::Resume { from, eligible } => {
                            self.run_and_or_from(&item.and_or, from, eligible, &cur_io)
                                .await?
                        }
                    }
                };
                if ctl != Ctl::Normal {
                    return Ok(ctl);
                }
            }
            Ok(Ctl::Normal)
        })
    }

    /// Runs as many leading items of `list` synchronously as possible without
    /// allocating a boxed future. Returns `Ok(res)` if the list finished or
    /// `Err((idx, from, eligible))` with the first item index and `and_or`
    /// stage that requires async execution.
    fn try_run_list_sync(
        &mut self,
        list: &List,
        io: &Io,
    ) -> std::result::Result<Result<Ctl>, (usize, usize, bool)> {
        for (i, item) in list.0.iter().enumerate() {
            if item.background
                || (self.root_io && self.state.persistent_io_gen() != 0)
                || !self.state.persistent_io().extra.is_empty()
            {
                return Err((i, 0, false));
            }
            if self.top {
                self.state.begin_capture(&self.text);
            }
            self.state.set_lineno(item.line);
            match self.try_run_and_or_sync(&item.and_or, io) {
                SyncAndOr::Done(Ok(Ctl::Normal)) => {}
                SyncAndOr::Done(other) => return Ok(other),
                SyncAndOr::Resume { from, eligible } => return Err((i, from, eligible)),
            }
        }
        Ok(Ok(Ctl::Normal))
    }

    async fn run_list_fast(&mut self, list: &List, io: &Io) -> Result<Ctl> {
        match self.try_run_list_sync(list, io) {
            Ok(res) => res,
            Err((idx, 0, _)) => self.run_list_from(list, idx, io).await,
            Err((idx, from, eligible)) => {
                let item = &list.0[idx];
                let cur_io = self.item_io(io);
                let ctl = self
                    .run_and_or_from(&item.and_or, from, eligible, &cur_io)
                    .await?;
                if ctl != Ctl::Normal {
                    return Ok(ctl);
                }
                self.run_list_from(list, idx + 1, io).await
            }
        }
    }

    fn try_run_pipe_sync(&mut self, pipe: &Pipe, io: &Io, in_cond: bool) -> Option<Result<Ctl>> {
        if pipe.timed || pipe.commands.len() != 1 {
            return None;
        }
        let inc = in_cond || pipe.negated;
        if inc {
            self.cond += 1;
        }
        let res = self.try_run_command_sync(&pipe.commands[0], io);
        if inc {
            self.cond -= 1;
        }
        let ctl = match res? {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        if pipe.negated && ctl == Ctl::Normal {
            let s = self.state.last_status();
            self.state.set_last_status(i32::from(s == 0));
        }
        Some(Ok(ctl))
    }

    fn try_run_and_or_sync(&mut self, ao: &AndOr, io: &Io) -> SyncAndOr {
        let n = ao.rest.len();
        if self.cond == 0 && self.state.trap("ERR").is_some() {
            return SyncAndOr::Resume {
                from: 0,
                eligible: false,
            };
        }
        let Some(first_res) = self.try_run_pipe_sync(&ao.first, io, n > 0) else {
            return SyncAndOr::Resume {
                from: 0,
                eligible: false,
            };
        };
        let mut ctl = match first_res {
            Ok(c) => c,
            Err(e) => return SyncAndOr::Done(Err(e)),
        };
        let mut eligible = n == 0 && !ao.first.negated;
        for (i, (conn, pipe)) in ao.rest.iter().enumerate() {
            if ctl != Ctl::Normal {
                return SyncAndOr::Done(Ok(self.apply_abort_errexit(ctl)));
            }
            let ok = self.state.last_status() == 0;
            if (*conn == Connector::And) != ok {
                eligible = false;
                continue;
            }
            let last = i + 1 == n;
            let Some(res) = self.try_run_pipe_sync(pipe, io, !last) else {
                return SyncAndOr::Resume {
                    from: i + 1,
                    eligible: last && !pipe.negated,
                };
            };
            ctl = match res {
                Ok(c) => c,
                Err(e) => return SyncAndOr::Done(Err(e)),
            };
            eligible = last && !pipe.negated;
        }
        if ctl == Ctl::Abort {
            return SyncAndOr::Done(Ok(self.apply_abort_errexit(ctl)));
        }
        if ctl == Ctl::Normal
            && eligible
            && self.cond == 0
            && self.state.last_status() != 0
            && self.state.options().errexit
        {
            return SyncAndOr::Done(Ok(Ctl::Exit(self.state.last_status())));
        }
        SyncAndOr::Done(Ok(ctl))
    }

    fn apply_abort_errexit(&self, ctl: Ctl) -> Ctl {
        if ctl == Ctl::Abort && self.state.options().errexit {
            let code = self.state.last_status();
            Ctl::Exit(if code == 0 { 1 } else { code })
        } else {
            ctl
        }
    }

    fn try_run_command_sync(&mut self, cmd: &Command, io: &Io) -> Option<Result<Ctl>> {
        if !self.pending_proc_outs.is_empty()
            || !self.proc_fds.is_empty()
            || (!self.in_trap && self.state.trap("DEBUG").is_some())
        {
            return None;
        }
        match cmd {
            Command::Simple(s) => self.try_exec_simple_sync(s, io),
            Command::Compound(Compound::Arith(expr), redirs) if redirs.is_empty() => {
                let res = self.try_arith_word_sync(expr)?;
                Some(match res {
                    Ok(v) => {
                        if self.state.options().xtrace
                            && let Err(e) = self.write_err(io, &format!("+ (( {v} ))"))
                        {
                            return Some(Err(e));
                        }
                        self.state.set_last_status(i32::from(v == 0));
                        Ok(Ctl::Normal)
                    }
                    Err(msg) => self.arith_fail(io, &msg),
                })
            }
            Command::Compound(Compound::Cond(words), redirs) if redirs.is_empty() => {
                self.try_cond_expr_sync(words, io)
            }
            Command::Function(name, body) => {
                self.state.set_function(name.clone(), Arc::clone(body));
                self.state.set_last_status(0);
                Some(Ok(Ctl::Normal))
            }
            Command::Compound(..) => None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn try_single_assign_sync(&mut self, s: &Simple, io: &Io) -> Option<Result<Ctl>> {
        let a = &s.assigns[0];
        if a.array.is_some() || a.index.is_some() || self.state.is_integer(&a.name) {
            return None;
        }
        if self.state.is_readonly(&a.name) {
            return Some(
                self.write_err(io, &format!("xsh: {}: readonly variable", a.name))
                    .map(|()| {
                        self.state.set_last_status(1);
                        Ctl::Abort
                    }),
            );
        }
        if !a.append
            && let [Seg::Arith { expr, .. }] = a.value.segs.as_slice()
        {
            let res = self.try_arith_word_sync(expr)?;
            return Some(match res {
                Ok(v) => {
                    self.state.set_var_i64(&a.name, v);
                    self.state.set_last_status(0);
                    Ok(Ctl::Normal)
                }
                Err(msg) => self.write_err(io, &msg).map(|()| {
                    self.state.set_last_status(1);
                    Ctl::Abort
                }),
            });
        }
        if !a.append
            && a.value.segs.len() >= 2
            && let Some(Seg::Param {
                param:
                    Param {
                        name: head_name,
                        op: ParamOp::Plain,
                        subscript: None,
                        keys: false,
                    },
                ..
            }) = a.value.segs.first()
            && head_name == &a.name
            && (!self.state.options().nounset || self.state.var(&a.name).is_some())
        {
            let tail_pure = a.value.segs[1..].iter().all(|seg| match seg {
                Seg::Lit { .. } => true,
                Seg::Param {
                    param:
                        Param {
                            name,
                            op: ParamOp::Plain,
                            subscript: None,
                            keys: false,
                        },
                    ..
                } => name != &a.name && name != "@" && name != "*",
                _ => false,
            });
            if tail_pure {
                let mut suffix = String::new();
                for seg in &a.value.segs[1..] {
                    match seg {
                        Seg::Lit { text, .. } => suffix.push_str(text),
                        Seg::Param {
                            param: Param { name, .. },
                            ..
                        } => {
                            let val = self.state.lookup_cow(name);
                            if val.is_none() && self.state.options().nounset {
                                return Some(
                                    self.write_err(io, &format!("xsh: {name}: unbound variable"))
                                        .map(|()| {
                                            self.state.set_last_status(1);
                                            Ctl::Abort
                                        }),
                                );
                            }
                            if let Some(v) = val {
                                suffix.push_str(&v);
                            }
                        }
                        _ => {}
                    }
                }
                self.state.append_var_str(&a.name, &suffix);
                self.state.set_last_status(0);
                return Some(Ok(Ctl::Normal));
            }
        }
        let v = match self.try_expand_single_sync(&a.value)? {
            Ok(v) => v,
            Err(msg) => {
                return Some(self.write_err(io, &msg).map(|()| {
                    self.state.set_last_status(1);
                    Ctl::Abort
                }));
            }
        };
        if a.append {
            self.state.append_var_str(&a.name, &v);
        } else {
            self.state.set_var_str(&a.name, &v);
        }
        self.state.set_last_status(0);
        Some(Ok(Ctl::Normal))
    }

    #[allow(clippy::too_many_lines)]
    fn try_exec_simple_sync(&mut self, s: &Simple, io: &Io) -> Option<Result<Ctl>> {
        if self.state.options().xtrace || !s.decl_arrays.is_empty() {
            return None;
        }
        if s.words.is_empty() && s.redirects.is_empty() && s.assigns.len() == 1 {
            return self.try_single_assign_sync(s, io);
        }
        let cmd_name = s.words.first()?.plain()?;
        if !self.state.functions().is_empty() && self.state.functions().contains_key(cmd_name) {
            return None;
        }
        let is_sync_builtin = matches!(
            cmd_name,
            ":" | "true"
                | "false"
                | "["
                | "test"
                | "echo"
                | "printf"
                | "break"
                | "continue"
                | "return"
                | "local"
                | "declare"
                | "typeset"
                | "hash"
                | "umask"
                | "shift"
                | "unset"
                | "export"
                | "readonly"
                | "let"
                | "set"
                | "shopt"
                | "read"
        );
        if !is_sync_builtin {
            return None;
        }
        if cmd_name == "read" {
            if !matches!(io.input, Input::Buf(_) | Input::Null) {
                if let Input::File(f) = &io.input {
                    if !f.lock().ok().is_some_and(|mut g| g.is_seekable()) {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            if s.words.iter().skip(1).any(|w| {
                w.plain()
                    .is_some_and(|p| p.starts_with('-') && (p.contains('t') || p.contains('s')))
            }) {
                return None;
            }
        }
        let mut argv = Vec::with_capacity(s.words.len());
        for w in &s.words {
            match self.try_expand_fields_into_sync(w, &mut argv)? {
                Ok(()) => {}
                Err(msg) => {
                    return Some(self.write_err(io, &msg).map(|()| {
                        self.state.set_last_status(1);
                        Ctl::Abort
                    }));
                }
            }
        }
        let mut assigns = Vec::with_capacity(s.assigns.len());
        for a in &s.assigns {
            if a.array.is_some() || a.index.is_some() {
                return None;
            }
            let v = match self.try_expand_single_sync(&a.value)? {
                Ok(v) => v,
                Err(msg) => {
                    return Some(self.write_err(io, &msg).map(|()| {
                        self.state.set_last_status(1);
                        Ctl::Abort
                    }));
                }
            };
            let v = if a.append {
                format!("{}{v}", self.state.var(&a.name).unwrap_or_default())
            } else {
                v
            };
            if self.state.is_readonly(&a.name) {
                return Some(
                    self.write_err(io, &format!("xsh: {}: readonly variable", a.name))
                        .map(|()| {
                            self.state.set_last_status(1);
                            Ctl::Abort
                        }),
                );
            }
            assigns.push((a.name.clone(), v));
        }
        let owned_io;
        let io2 = if s.redirects.is_empty() {
            io
        } else {
            owned_io = match self.try_open_redirs_sync(&s.redirects, io)? {
                Ok(io2) => io2,
                Err(msg) => {
                    return Some(self.write_err(io, &msg).map(|()| {
                        self.state.set_last_status(1);
                        Ctl::Normal
                    }));
                }
            };
            &owned_io
        };
        if let Some(last_arg) = argv.last() {
            self.state.set_last_arg(last_arg);
        }
        let (name, rest) = (&argv[0], &argv[1..]);
        let saved = (!assigns.is_empty()).then(|| self.apply_temp(&assigns));
        let ctl = self.run_builtin_sync_inner(name, rest, io2);
        if let Some(saved) = saved {
            self.restore_temp(saved);
        }
        Some(ctl)
    }

    fn run_builtin_sync_inner(&mut self, name: &str, args: &[String], io: &Io) -> Result<Ctl> {
        match name {
            "break" | "continue" => self.break_continue(name, args, io),
            "return" => self.return_builtin(args, io),
            "local" => self.local_builtin(args, io),
            "declare" | "typeset" => {
                let out = builtins::declare_cmd(args, self.state, self.funcs > 0);
                self.emit(out, io)
            }
            "read" => self.read_builtin_sync(args, io),
            _ => {
                let out = builtins::run_sync(name, args, self.state, self.jobs)
                    .unwrap_or_else(|| Output::fail(127, format!("xsh: {name}: not a built-in")));
                self.emit(out, io)
            }
        }
    }

    fn try_cond_expr_sync(&mut self, words: &[crate::ast::Word], io: &Io) -> Option<Result<Ctl>> {
        const OPS: &[&str] = &["&&", "||", "!", "(", ")", "==", "=", "!=", "<", ">", "=~"];
        let mut toks = Vec::with_capacity(words.len());
        let mut pattern_next = false;
        for w in words {
            let op = w
                .plain()
                .is_some_and(|p| OPS.contains(&p) || p.starts_with('-'));
            if pattern_next && (w.is_quoted() || w.segs.iter().any(|s| matches!(s, Seg::Tilde(_))))
            {
                return None;
            }
            let text = match self.try_expand_single_sync(w)? {
                Ok(t) => t,
                Err(msg) => return Some(self.arith_fail(io, &msg)),
            };
            pattern_next = op && matches!(text.as_str(), "==" | "=" | "!=");
            toks.push(Tok {
                text: Cow::Owned(text),
                op,
                pattern: None,
            });
        }
        if self.state.options().xtrace {
            let line: Vec<&str> = toks.iter().map(|t| t.text.as_ref()).collect();
            if let Err(e) = self.write_err(io, &format!("+ [[ {} ]]", line.join(" "))) {
                return Some(Err(e));
            }
        }
        let res = {
            let state = &*self.state;
            test::eval_with_rematch(&toks, true, state.cwd(), state.options(), &|n| {
                state.is_set_spec(n)
            })
        };
        match res {
            Ok(out) => {
                if let Some(caps) = out.rematch {
                    self.state.set_indexed_array("BASH_REMATCH", caps);
                }
                self.state.set_last_status(i32::from(!out.matched));
            }
            Err(e) => {
                if let Err(err) = self.write_err(io, &format!("xsh: [[: {e}")) {
                    return Some(Err(err));
                }
                self.state.set_last_status(2);
            }
        }
        Some(Ok(Ctl::Normal))
    }

    fn try_open_redirs_sync(&mut self, redirs: &[Redir], io: &Io) -> Option<Exp<Io>> {
        let mut io = io.clone();
        for r in redirs {
            let target = match &r.op {
                RedirOp::HereDoc(w) | RedirOp::HereString(w) => {
                    match self.try_expand_single_sync(w)? {
                        Ok(t) => t,
                        Err(e) => return Some(Err(e)),
                    }
                }
                RedirOp::In(w)
                | RedirOp::Out { target: w, .. }
                | RedirOp::Append(w)
                | RedirOp::ReadWrite(w)
                | RedirOp::DupOut(w)
                | RedirOp::DupIn(w)
                | RedirOp::Both { target: w, .. } => match self.try_expand_single_sync(w)? {
                    Ok(t) if t.is_empty() => return Some(Err("xsh: ambiguous redirect".into())),
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                },
            };
            if let Err(e) = self.apply_redir_target(r, target, &mut io) {
                return Some(Err(e));
            }
        }
        Some(Ok(io))
    }

    fn run_and_or<'s>(&'s mut self, ao: &'s AndOr, io: &'s Io) -> BoxFut<'s, Ctl> {
        self.run_and_or_from(ao, 0, false, io)
    }

    fn run_and_or_from<'s>(
        &'s mut self,
        ao: &'s AndOr,
        from: usize,
        init_eligible: bool,
        io: &'s Io,
    ) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let n = ao.rest.len();
            let (mut ctl, mut eligible) = if from == 0 {
                let c = self.run_pipe_in(&ao.first, io, n > 0).await?;
                (c, n == 0 && !ao.first.negated)
            } else {
                (Ctl::Normal, init_eligible)
            };
            let rest_start = from.saturating_sub(1);
            for (offset, (conn, pipe)) in ao.rest[rest_start..].iter().enumerate() {
                let i = rest_start + offset;
                if ctl != Ctl::Normal {
                    return Ok(self.apply_abort_errexit(ctl));
                }
                if !(from > 0 && i == rest_start) {
                    let ok = self.state.last_status() == 0;
                    if (*conn == Connector::And) != ok {
                        eligible = false;
                        continue;
                    }
                }
                let last = i + 1 == n;
                ctl = self.run_pipe_in(pipe, io, !last).await?;
                eligible = last && !pipe.negated;
            }
            if ctl == Ctl::Abort {
                return Ok(self.apply_abort_errexit(ctl));
            }
            if ctl == Ctl::Normal && eligible && self.cond == 0 && self.state.last_status() != 0 {
                let status = self.state.last_status();
                if !self.in_trap
                    && let Some(cmd) = self.state.trap("ERR").map(str::to_owned)
                    && !cmd.is_empty()
                {
                    let prev = self.in_trap;
                    self.in_trap = true;
                    let trap_ctl = self.run_text(&cmd, io).await?;
                    self.in_trap = prev;
                    if trap_ctl == Ctl::Abort {
                        return Ok(self.apply_abort_errexit(Ctl::Abort));
                    }
                    self.state.set_last_status(status);
                }
                if self.state.options().errexit {
                    return Ok(Ctl::Exit(status));
                }
            }
            Ok(ctl)
        })
    }

    async fn run_pipe_in(&mut self, pipe: &Pipe, io: &Io, in_cond: bool) -> Result<Ctl> {
        let inc = in_cond || pipe.negated;
        if inc {
            self.cond += 1;
        }
        let res = self.run_pipe(pipe, io, false).await;
        if inc {
            self.cond -= 1;
        }
        let ctl = res?;
        if pipe.negated && ctl == Ctl::Normal {
            let s = self.state.last_status();
            self.state.set_last_status(i32::from(s == 0));
        }
        Ok(ctl)
    }

    #[allow(clippy::too_many_lines)]
    fn run_pipe<'s>(&'s mut self, pipe: &'s Pipe, io: &'s Io, background: bool) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let t0 = pipe.timed.then(Instant::now);
            if pipe.commands.is_empty() {
                self.state.set_last_status(0);
                if let Some(start) = t0 {
                    let msg = format_time(start.elapsed(), pipe.posix_time);
                    let _ = self.write_sink(&io.err, msg.as_bytes())?;
                }
                return Ok(Ctl::Normal);
            }
            if !background && pipe.commands.len() == 1 {
                let ctl = self.run_command(&pipe.commands[0], io).await?;
                if let Some(start) = t0 {
                    let msg = format_time(start.elapsed(), pipe.posix_time);
                    let _ = self.write_sink(&io.err, msg.as_bytes())?;
                }
                return Ok(ctl);
            }
            let n = pipe.commands.len();
            let mut input = if background && matches!(io.input, Input::Inherit) {
                Input::Null
            } else {
                io.input.clone()
            };
            let temp_mark = self.temps.len();
            let fd_mark = self.proc_fds.len();
            let task_mark = self.proc_tasks.len();
            let mut procs: Vec<(usize, Spawned)> = Vec::new();
            let mut stage_tasks: Vec<(usize, BgTask)> = Vec::new();
            let mut statuses = vec![0; n];
            let mut last_ctl = Ctl::Normal;
            let saved_bg = self.background;
            let saved_pgid = self.pipe_pgid;
            let saved_root = self.root_io;
            self.background = background;
            self.pipe_pgid = None;
            self.root_io = false;
            let mut job_pgid: Option<u32> = None;

            for (i, cmd) in pipe.commands.iter().enumerate() {
                let last = i + 1 == n;
                let (stage_out, next_input) = if last {
                    (io.out.clone(), Input::Null)
                } else {
                    let (r, w) = cloexec_pipe()?;
                    let w_arc = Arc::new(std::fs::File::from(w));
                    let r_arc = Arc::new(std::fs::File::from(r));
                    (Sink::File(w_arc), Input::file(r_arc))
                };
                let stage_input = std::mem::replace(&mut input, next_input);
                let stage = Io {
                    input: stage_input,
                    out: stage_out,
                    err: io.err.clone(),
                    extra: io.extra.clone(),
                };
                self.pipe_pgid = job_pgid;
                let res = if !last && !is_external_stage(cmd, self.state) {
                    if let Command::Simple(s) = cmd
                        && i > 0
                        && s.is_pipe_filter()
                    {
                        self.exec_pipe_filter(s, &stage).await
                    } else {
                        // Run non-last builtin/compound/function stage concurrently
                        // in a subshell task writing directly to the OS pipe so it
                        // streams live without deadlocking on >64 KiB output.
                        let mut st = self.state.bg_subshell_clone();
                        let cmd_owned = cmd.clone();
                        let text = self.text.clone();
                        let cell = Arc::new(Mutex::new(None));
                        let cell_clone = Arc::clone(&cell);
                        let handle = spawn_isolated(move || async move {
                            let mut jobs = JobTable::default();
                            let code = {
                                let mut ctx = Ctx::new(&mut st, &mut jobs, text);
                                ctx.top = false;
                                ctx.background = true;
                                match ctx.run_command(&cmd_owned, &stage).await {
                                    Ok(Ctl::Exit(c)) => c,
                                    Ok(_) => ctx.state.last_status(),
                                    Err(_) => 1,
                                }
                            };
                            if let Ok(mut g) = cell_clone.lock() {
                                *g = Some(code);
                            }
                            code
                        });
                        stage_tasks.push((i, (handle, cell)));
                        Ok(SimpleRes::Done(Ctl::Normal))
                    }
                } else {
                    match cmd {
                        Command::Simple(s) if i > 0 && s.is_pipe_filter() => {
                            self.exec_pipe_filter(s, &stage).await
                        }
                        Command::Simple(s) => self.exec_simple(s, &stage).await,
                        other => self.run_command(other, &stage).await.map(SimpleRes::Done),
                    }
                };
                // `stage` drops here, closing parent's copy of pipe read/write ends!
                match res {
                    Ok(SimpleRes::Spawned(sp)) => {
                        if job_pgid.is_none()
                            && (background
                                || (self.state.job_control()
                                    && self.state.interactive()
                                    && io::stdin().is_terminal()))
                        {
                            job_pgid = sp.child.id();
                        }
                        procs.push((i, sp));
                    }
                    Ok(SimpleRes::Done(c)) => {
                        if let Some(s) = statuses.get_mut(i) {
                            *s = self.state.last_status();
                        }
                        if last {
                            last_ctl = c;
                        }
                    }
                    Err(e) => {
                        self.background = saved_bg;
                        self.pipe_pgid = saved_pgid;
                        self.root_io = saved_root;
                        drop(input);
                        for (_, mut sp) in procs {
                            for r in &sp.readers {
                                r.abort();
                            }
                            let _ = sp.child.start_kill();
                            let _ = sp.child.wait().await;
                        }
                        for (_, (h, _)) in stage_tasks {
                            h.abort();
                        }
                        if !background {
                            self.cleanup_proc_subst(fd_mark, task_mark).await;
                            self.temps.truncate(temp_mark);
                        }
                        return Err(e);
                    }
                }
            }
            drop(input);
            self.background = saved_bg;
            self.pipe_pgid = saved_pgid;
            self.root_io = saved_root;

            if background {
                let mut children = Vec::with_capacity(procs.len());
                let mut readers = Vec::new();
                for (_, sp) in procs {
                    children.push(sp.child);
                    readers.extend(sp.readers);
                }
                let tasks: Vec<BgTask> = stage_tasks.into_iter().map(|(_, t)| t).collect();
                if !children.is_empty() || !tasks.is_empty() {
                    let (id, pids) = self
                        .jobs
                        .add(&self.text, job_pgid, children, tasks, readers);
                    self.state.set_last_bg(pids.last().copied());
                    if self.state.interactive() {
                        let pid = pids.last().map_or_else(String::new, u32::to_string);
                        let msg = if pid.is_empty() {
                            format!("[{id}]\n")
                        } else {
                            format!("[{id}] {pid}\n")
                        };
                        let _ = self.write_sink(&Sink::Stderr, msg.as_bytes())?;
                    }
                }
                self.state.set_last_status(0);
                return Ok(Ctl::Normal);
            }

            let fg = self.state.foreground();
            fg.clear_stop();
            self.jobs.end_stop_group();
            let pids: Vec<u32> = procs.iter().filter_map(|(_, sp)| sp.child.id()).collect();
            fg.set_group(job_pgid, pids);
            let tty_guard = TerminalGuard::transfer(
                self.state.job_control(),
                self.state.interactive(),
                job_pgid,
            );
            for (i, sp) in procs {
                let code = match self.finish(sp, job_pgid).await {
                    Ok(c) => c,
                    Err(e) => {
                        drop(tty_guard);
                        fg.set(Vec::new());
                        self.cleanup_proc_subst(fd_mark, task_mark).await;
                        self.temps.truncate(temp_mark);
                        return Err(e);
                    }
                };
                if let Some(s) = statuses.get_mut(i) {
                    *s = code;
                }
            }
            drop(tty_guard);
            fg.set(Vec::new());
            for (i, (h, _)) in stage_tasks {
                let code = h.await.unwrap_or(1);
                if let Some(s) = statuses.get_mut(i) {
                    *s = code;
                }
            }
            let status = if self.state.options().pipefail {
                statuses
                    .iter()
                    .rev()
                    .find(|s| **s != 0)
                    .copied()
                    .unwrap_or(0)
            } else {
                statuses.last().copied().unwrap_or(0)
            };
            self.state.set_last_status(status);
            self.state.set_pipe_statuses(statuses);
            self.cleanup_proc_subst(fd_mark, task_mark).await;
            self.temps.truncate(temp_mark);
            if let Some(start) = t0 {
                let msg = format_time(start.elapsed(), pipe.posix_time);
                let _ = self.write_sink(&io.err, msg.as_bytes())?;
            }
            Ok(last_ctl)
        })
    }

    fn background_item<'s>(&'s mut self, ao: &'s AndOr, io: &'s Io) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let direct_external = ao.rest.is_empty()
                && !ao.first.negated
                && !ao.first.timed
                && !ao.first.commands.is_empty()
                && ao.first.commands.iter().enumerate().all(|(i, c)| match c {
                    Command::Simple(s) if i > 0 && s.is_pipe_filter() => true,
                    other => is_external_stage(other, self.state),
                });
            if direct_external {
                return self.run_pipe(&ao.first, io, true).await;
            }
            let mut st = self.state.bg_subshell_clone();
            let ao = ao.clone();
            let mut io = io.clone();
            if matches!(io.input, Input::Inherit) {
                io.input = Input::Null;
            }
            let text = self.text.clone();
            let result = Arc::new(Mutex::new(None));
            let cell = Arc::clone(&result);
            let handle = tokio::spawn(async move {
                let mut jobs = JobTable::default();
                let code = {
                    let mut ctx = Ctx::new(&mut st, &mut jobs, text);
                    ctx.top = false;
                    // `Ctrl-Z` belongs to the foreground command, not to this job.
                    ctx.background = true;
                    match ctx.run_and_or(&ao, &io).await {
                        Ok(Ctl::Exit(c)) => c,
                        Ok(_) => ctx.state.last_status(),
                        Err(_) => 1,
                    }
                };
                if let Ok(mut g) = cell.lock() {
                    *g = Some(code);
                }
                code
            });
            let id = self.jobs.add_task(&self.text, handle, result);
            self.state.set_last_bg(None);
            if self.state.interactive() {
                let _ = self.write_sink(&Sink::Stderr, format!("[{id}]\n").as_bytes())?;
            }
            self.state.set_last_status(0);
            Ok(Ctl::Normal)
        })
    }

    async fn run_foreground_spawned(&mut self, sp: Spawned) -> Result<i32> {
        let fg = self.state.foreground();
        fg.clear_stop();
        self.jobs.end_stop_group();
        let pids: Vec<u32> = sp.child.id().into_iter().collect();
        let pgid =
            (self.state.job_control() && self.state.interactive() && io::stdin().is_terminal())
                .then(|| pids.first().copied())
                .flatten();
        fg.set_group(pgid, pids);
        let tty_guard =
            TerminalGuard::transfer(self.state.job_control(), self.state.interactive(), pgid);
        let code = self.finish(sp, pgid).await;
        drop(tty_guard);
        fg.set(Vec::new());
        code
    }

    async fn run_debug_trap(&mut self, io: &Io) -> Result<()> {
        if self.in_trap {
            return Ok(());
        }
        let Some(cmd) = self.state.trap("DEBUG").map(str::to_owned) else {
            return Ok(());
        };
        if cmd.is_empty() {
            return Ok(());
        }
        let status = self.state.last_status();
        self.in_trap = true;
        let res = self.run_text(&cmd, io).await;
        self.in_trap = false;
        self.state.set_last_status(status);
        res.map(|_| ())
    }

    async fn run_return_trap(&mut self, io: &Io) -> Result<()> {
        if self.in_trap {
            return Ok(());
        }
        let Some(cmd) = self.state.trap("RETURN").map(str::to_owned) else {
            return Ok(());
        };
        if cmd.is_empty() {
            return Ok(());
        }
        let status = self.state.last_status();
        self.in_trap = true;
        let res = self.run_text(&cmd, io).await;
        self.in_trap = false;
        self.state.set_last_status(status);
        res.map(|_| ())
    }

    /// Runs a shell hook (e.g. `precmd`, `preexec`, `chpwd`): invokes the
    /// function named `name` (if defined) and every function listed in the
    /// `{name}_functions` array or variable, preserving `$?`.
    pub(crate) async fn run_hook(&mut self, name: &str, args: &[&str], io: &Io) -> Result<()> {
        if self.in_hook {
            return Ok(());
        }
        let mut names = Vec::new();
        if self.state.functions().contains_key(name) {
            names.push(name.to_owned());
        }
        let list_var = format!("{name}_functions");
        if let Some(arr) = self.state.array(&list_var) {
            names.extend(arr.values());
        } else if let Some(raw) = self.state.var(&list_var) {
            names.extend(raw.split_whitespace().map(str::to_owned));
        }
        if names.is_empty() {
            return Ok(());
        }
        let saved_status = self.state.last_status();
        self.in_hook = true;
        let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        for fn_name in names {
            if let Some(body) = self.state.functions().get(&fn_name).cloned() {
                let _ = self
                    .call_function(&fn_name, &body, arg_vec.clone(), io)
                    .await?;
            }
        }
        self.in_hook = false;
        self.state.set_last_status(saved_status);
        Ok(())
    }

    pub(crate) fn run_command<'s>(&'s mut self, cmd: &'s Command, io: &'s Io) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let temp_mark = self.temps.len();
            let fd_mark = self.proc_fds.len();
            let task_mark = self.proc_tasks.len();
            let res: Result<Ctl> = async {
                let ctl = match cmd {
                    Command::Simple(s) => {
                        self.run_debug_trap(io).await?;
                        match self.exec_simple(s, io).await? {
                            SimpleRes::Done(c) => c,
                            SimpleRes::Spawned(sp) => {
                                let code = self.run_foreground_spawned(sp).await?;
                                self.state.set_last_status(code);
                                Ctl::Normal
                            }
                        }
                    }
                    Command::Compound(c, redirs) => {
                        if matches!(c, Compound::Arith(_) | Compound::Cond(_)) {
                            self.run_debug_trap(io).await?;
                        }
                        if redirs.is_empty() {
                            self.run_compound(c, io).await?
                        } else {
                            match self.open_redirs(redirs, io).await? {
                                Ok(io2) => {
                                    self.activate_proc_outs();
                                    let saved_root = self.root_io;
                                    self.root_io = false;
                                    let r = self.run_compound(c, &io2).await;
                                    self.root_io = saved_root;
                                    r?
                                }
                                Err(msg) => {
                                    self.write_err(io, &msg)?;
                                    self.state.set_last_status(1);
                                    Ctl::Normal
                                }
                            }
                        }
                    }
                    Command::Function(name, body) => {
                        self.state.set_function(name.clone(), Arc::clone(body));
                        self.state.set_last_status(0);
                        Ctl::Normal
                    }
                };
                Ok(ctl)
            }
            .await;
            self.cleanup_proc_subst(fd_mark, task_mark).await;
            self.temps.truncate(temp_mark);
            res
        })
    }

    /// Waits for a spawned process. In the foreground, `Ctrl-Z` or a real
    /// `SIGTSTP`/`SIGSTOP` ends the wait: the process (together with its
    /// active output/PTY readers) is kept as a stopped job and the status is
    /// `128 + signal` (`146` for `SIGTSTP` on macOS).
    async fn finish(&mut self, sp: Spawned, pgid: Option<u32>) -> Result<i32> {
        let Spawned { mut child, readers } = sp;
        let fg = self.state.foreground();
        let child_pid = child.id();
        let waited: std::result::Result<ExitStatus, i32> =
            if self.background || (fg.pids().is_empty() && fg.pgid().is_none()) {
                Ok(child.wait().await?)
            } else if fg.is_stopped() {
                Err(STOPPED_STATUS)
            } else {
                let mut sigchld = unix_signal(SignalKind::child()).ok();
                loop {
                    let event = tokio::select! {
                        s = child.wait() => Some(Ok(s?)),
                        () = fg.stopped() => Some(Err(STOPPED_STATUS)),
                        _ = async {
                            if let Some(s) = sigchld.as_mut() {
                                s.recv().await
                            } else {
                                std::future::pending::<Option<()>>().await
                            }
                        } => child_pid.and_then(child_stopped).map(Err),
                    };
                    if let Some(res) = event {
                        break res;
                    }
                }
            };
        let status = match waited {
            Ok(st) => st,
            Err(stop_code) => {
                // Keep `readers` alive on the stopped job so PTY stderr capture
                // never drops the PTY master while the job is suspended.
                let (id, new) = self.jobs.add_stopped(&self.text, pgid, child, readers);
                if new {
                    let msg = format!("\n[{id}]+  Stopped    {}\n", self.text);
                    let _ = self.write_sink(&Sink::Stderr, msg.as_bytes())?;
                }
                return Ok(stop_code);
            }
        };
        let code = exit_code(status);
        drain_readers(readers, self.state).await;
        Ok(code)
    }

    fn trace(&mut self, assigns: &[(String, String)], argv: &[String], io: &Io) -> Result<()> {
        let mut parts: Vec<String> = assigns
            .iter()
            .map(|(k, v)| format!("{k}={}", builtins::quote_if_needed(v)))
            .collect();
        parts.extend(argv.iter().map(|a| builtins::quote_if_needed(a)));
        self.write_err(io, &format!("+ {}", parts.join(" ")))
    }

    fn apply_temp(&mut self, assigns: &[(String, String)]) -> Vec<(String, Option<String>)> {
        assigns
            .iter()
            .map(|(k, v)| {
                let old = self.state.var(k).map(str::to_owned);
                self.state.set_var(k.clone(), v.clone());
                (k.clone(), old)
            })
            .collect()
    }

    fn restore_temp(&mut self, saved: Vec<(String, Option<String>)>) {
        for (k, old) in saved.into_iter().rev() {
            match old {
                Some(v) => self.state.set_var(k, v),
                None => self.state.unset_var(&k),
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn apply_assign(&mut self, a: &Assign, io: &Io) -> Result<std::result::Result<(), Ctl>> {
        if self.state.is_readonly(&a.name) {
            self.write_err(io, &format!("xsh: {}: readonly variable", a.name))?;
            self.state.set_last_status(1);
            return Ok(Err(Ctl::Abort));
        }
        if let Some(items) = &a.array {
            if matches!(self.state.array(&a.name), Some(ArrayKind::Assoc(_))) {
                let mut map = if a.append {
                    match self.state.array(&a.name) {
                        Some(ArrayKind::Assoc(m)) => m.clone(),
                        _ => BTreeMap::new(),
                    }
                } else {
                    BTreeMap::new()
                };
                for item in items {
                    let Some(k_word) = &item.key else {
                        self.write_err(
                            io,
                            &format!(
                                "xsh: {}: associative array assignment requires [key]=value",
                                a.name
                            ),
                        )?;
                        self.state.set_last_status(1);
                        return Ok(Err(Ctl::Abort));
                    };
                    let key = match self.expand_single(k_word).await? {
                        Ok(k) => k,
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    let val = match self.expand_single(&item.value).await? {
                        Ok(v) => v,
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    map.insert(key, val);
                }
                self.state.set_assoc_array(&a.name, map);
                return Ok(Ok(()));
            }
            let mut map = if a.append {
                match self.state.array(&a.name) {
                    Some(ArrayKind::Indexed(m)) => m.clone(),
                    _ => BTreeMap::new(),
                }
            } else {
                BTreeMap::new()
            };
            let mut next_idx = map.keys().next_back().map_or(0, |k| k + 1);
            for item in items {
                if let Some(k_word) = &item.key {
                    let idx_i64 = match self.arith_word(k_word).await? {
                        Ok(n) => n,
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    let Ok(idx) = usize::try_from(idx_i64) else {
                        self.write_err(io, &format!("xsh: {}: bad array subscript", a.name))?;
                        self.state.set_last_status(1);
                        return Ok(Err(Ctl::Abort));
                    };
                    let val = match self.expand_single(&item.value).await? {
                        Ok(v) => v,
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    map.insert(idx, val);
                    next_idx = idx + 1;
                } else {
                    let fields = match self.expand_fields(&item.value).await? {
                        Ok(f) => f,
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    for field in fields {
                        map.insert(next_idx, field);
                        next_idx += 1;
                    }
                }
            }
            self.state.set_indexed_map(&a.name, map);
            return Ok(Ok(()));
        }
        let raw_val = match self.expand_single(&a.value).await? {
            Ok(v) => v,
            Err(msg) => {
                self.write_err(io, &msg)?;
                self.state.set_last_status(1);
                return Ok(Err(Ctl::Abort));
            }
        };
        if let Some(idx_word) = &a.index {
            if matches!(self.state.array(&a.name), Some(ArrayKind::Assoc(_))) {
                let key = match self.expand_single(idx_word).await? {
                    Ok(k) => k,
                    Err(msg) => {
                        self.write_err(io, &msg)?;
                        self.state.set_last_status(1);
                        return Ok(Err(Ctl::Abort));
                    }
                };
                let val = if self.state.is_integer(&a.name) {
                    let rhs = match arith::eval(&raw_val, self.state) {
                        Ok(n) => n,
                        Err(e) => {
                            self.write_err(io, &format!("xsh: {raw_val}: {e}"))?;
                            self.state.set_last_status(1);
                            return Ok(Err(Ctl::Abort));
                        }
                    };
                    if a.append {
                        let cur = self
                            .state
                            .get_assoc_elem(&a.name, &key)
                            .and_then(|s| arith::eval(&s, self.state).ok())
                            .unwrap_or(0);
                        cur.wrapping_add(rhs).to_string()
                    } else {
                        rhs.to_string()
                    }
                } else if a.append {
                    format!(
                        "{}{raw_val}",
                        self.state.get_assoc_elem(&a.name, &key).unwrap_or_default()
                    )
                } else {
                    raw_val
                };
                self.state.set_assoc_elem(&a.name, key, val);
                return Ok(Ok(()));
            }
            let idx_i64 = match self.arith_word(idx_word).await? {
                Ok(n) => n,
                Err(msg) => {
                    self.write_err(io, &msg)?;
                    self.state.set_last_status(1);
                    return Ok(Err(Ctl::Abort));
                }
            };
            let idx = if idx_i64 < 0 {
                let max_plus_one = match self.state.array(&a.name) {
                    Some(ArrayKind::Indexed(m)) => m.keys().next_back().map_or(0, |k| k + 1),
                    _ => 0,
                };
                let Some(pos) = i64::try_from(max_plus_one)
                    .ok()
                    .and_then(|b| b.checked_add(idx_i64))
                    .and_then(|v| usize::try_from(v).ok())
                else {
                    self.write_err(io, &format!("xsh: {}: bad array subscript", a.name))?;
                    self.state.set_last_status(1);
                    return Ok(Err(Ctl::Abort));
                };
                pos
            } else {
                let Ok(pos) = usize::try_from(idx_i64) else {
                    self.write_err(io, &format!("xsh: {}: bad array subscript", a.name))?;
                    self.state.set_last_status(1);
                    return Ok(Err(Ctl::Abort));
                };
                pos
            };
            let val = if self.state.is_integer(&a.name) {
                let rhs = match arith::eval(&raw_val, self.state) {
                    Ok(n) => n,
                    Err(e) => {
                        self.write_err(io, &format!("xsh: {raw_val}: {e}"))?;
                        self.state.set_last_status(1);
                        return Ok(Err(Ctl::Abort));
                    }
                };
                if a.append {
                    let cur = self
                        .state
                        .get_indexed_elem(&a.name, idx_i64)
                        .and_then(|s| arith::eval(&s, self.state).ok())
                        .unwrap_or(0);
                    cur.wrapping_add(rhs).to_string()
                } else {
                    rhs.to_string()
                }
            } else if a.append {
                format!(
                    "{}{raw_val}",
                    self.state
                        .get_indexed_elem(&a.name, idx_i64)
                        .unwrap_or_default()
                )
            } else {
                raw_val
            };
            self.state.set_indexed_elem(&a.name, idx, val);
            return Ok(Ok(()));
        }
        if self.state.is_integer(&a.name) {
            let rhs = match arith::eval(&raw_val, self.state) {
                Ok(n) => n,
                Err(e) => {
                    self.write_err(io, &format!("xsh: {raw_val}: {e}"))?;
                    self.state.set_last_status(1);
                    return Ok(Err(Ctl::Abort));
                }
            };
            let val = if a.append {
                let cur = arith::eval(&a.name, self.state).unwrap_or(0);
                cur.wrapping_add(rhs)
            } else {
                rhs
            };
            self.state.set_var_i64(&a.name, val);
        } else if a.append {
            self.state.append_var_str(&a.name, &raw_val);
        } else {
            self.state.set_var_str(&a.name, &raw_val);
        }
        Ok(Ok(()))
    }

    async fn run_decl_with_arrays(
        &mut self,
        cmd_name: &str,
        args: &[String],
        decl_arrays: &[(usize, Assign)],
        io: &Io,
    ) -> Result<Ctl> {
        let is_local = cmd_name == "local";
        if is_local && self.funcs == 0 {
            let out = Output::fail(1, "local: can only be used in a function");
            return self.emit(out, io);
        }
        let (mut indexed, mut assoc, mut global) = (false, false, false);
        let (mut int_opt, mut exp_opt, mut ro) = (None, None, false);
        for a in args {
            if a == "--" {
                break;
            }
            if (a.starts_with('-') || a.starts_with('+')) && a.len() >= 2 {
                let on = a.starts_with('-');
                for c in a.chars().skip(1) {
                    match c {
                        'a' if on => indexed = true,
                        'A' if on => assoc = true,
                        'i' => int_opt = Some(on),
                        'r' if on => ro = true,
                        'x' => exp_opt = Some(on),
                        'g' if on => global = true,
                        _ => {}
                    }
                }
            }
        }
        // Run regular arguments through declare/local first (if any non-flag args exist).
        let has_non_flags = args
            .iter()
            .any(|a| !a.starts_with('-') && !a.starts_with('+'));
        let mut status = 0;
        if has_non_flags {
            let out = builtins::declare_cmd(args, self.state, is_local || self.funcs > 0);
            status = out.status;
            self.emit(out, io)?;
        }
        for (_, assign) in decl_arrays {
            if (is_local || self.funcs > 0) && !global {
                self.state.make_local(&assign.name);
            }
            if assoc {
                self.state.ensure_assoc_array(&assign.name);
            } else if indexed || assign.array.is_some() {
                self.state.ensure_indexed_array(&assign.name);
            }
            if let Some(on) = int_opt {
                self.state.set_integer(&assign.name, on);
            }
            if let Some(on) = exp_opt {
                self.state.set_exported(&assign.name, on);
            }
            if let Err(ctl) = self.apply_assign(assign, io).await? {
                return Ok(ctl);
            }
            if ro || cmd_name == "readonly" {
                self.state.set_readonly(&assign.name);
            }
            if cmd_name == "export" {
                self.state.set_exported(&assign.name, true);
            }
        }
        self.state.set_last_status(status);
        Ok(Ctl::Normal)
    }

    #[allow(
        clippy::too_many_lines,
        clippy::similar_names,
        reason = "argv is split into name and args"
    )]
    pub(crate) fn exec_simple<'s>(
        &'s mut self,
        s: &'s Simple,
        io: &'s Io,
    ) -> BoxFut<'s, SimpleRes> {
        Box::pin(async move {
            self.subst_status = None;
            // Fast path for a single bare scalar assignment with no redirections or xtrace.
            if s.words.is_empty()
                && s.redirects.is_empty()
                && s.assigns.len() == 1
                && s.decl_arrays.is_empty()
                && !self.state.options().xtrace
            {
                let a = &s.assigns[0];
                if a.array.is_none() && a.index.is_none() && !self.state.is_integer(&a.name) {
                    if self.state.is_readonly(&a.name) {
                        return self.abort(io, &format!("xsh: {}: readonly variable", a.name));
                    }
                    if !a.append
                        && let [Seg::Arith { expr, .. }] = a.value.segs.as_slice()
                    {
                        match self.arith_word(expr).await? {
                            Ok(v) => {
                                self.state.set_var_i64(&a.name, v);
                                self.state.set_last_status(self.subst_status.unwrap_or(0));
                                return Ok(SimpleRes::Done(Ctl::Normal));
                            }
                            Err(msg) => return self.abort(io, &msg),
                        }
                    }
                    if !a.append
                        && a.value.segs.len() >= 2
                        && let Some(Seg::Param {
                            param:
                                Param {
                                    name: head_name,
                                    op: ParamOp::Plain,
                                    subscript: None,
                                    keys: false,
                                },
                            ..
                        }) = a.value.segs.first()
                        && head_name == &a.name
                        && (!self.state.options().nounset || self.state.var(&a.name).is_some())
                    {
                        let tail_pure = a.value.segs[1..].iter().all(|seg| match seg {
                            Seg::Lit { .. } => true,
                            Seg::Param {
                                param:
                                    Param {
                                        name,
                                        op: ParamOp::Plain,
                                        subscript: None,
                                        keys: false,
                                    },
                                ..
                            } => name != &a.name && name != "@" && name != "*",
                            _ => false,
                        });
                        if tail_pure {
                            let mut suffix = String::new();
                            for seg in &a.value.segs[1..] {
                                match seg {
                                    Seg::Lit { text, .. } => suffix.push_str(text),
                                    Seg::Param {
                                        param: Param { name, .. },
                                        ..
                                    } => {
                                        let val = self.state.lookup_cow(name);
                                        if val.is_none() && self.state.options().nounset {
                                            return self.abort(
                                                io,
                                                &format!("xsh: {name}: unbound variable"),
                                            );
                                        }
                                        if let Some(v) = val {
                                            suffix.push_str(&v);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            self.state.append_var_str(&a.name, &suffix);
                            self.state.set_last_status(0);
                            return Ok(SimpleRes::Done(Ctl::Normal));
                        }
                    }
                    let v = match self.expand_single(&a.value).await? {
                        Ok(v) => v,
                        Err(msg) => return self.abort(io, &msg),
                    };
                    if a.append {
                        self.state.append_var_str(&a.name, &v);
                    } else {
                        self.state.set_var_str(&a.name, &v);
                    }
                    self.state.set_last_status(self.subst_status.unwrap_or(0));
                    return Ok(SimpleRes::Done(Ctl::Normal));
                }
            }
            let mut argv = Vec::with_capacity(s.words.len());
            for w in &s.words {
                if let Err(msg) = self.expand_fields_into(w, &mut argv).await? {
                    return self.abort(io, &msg);
                }
            }
            if argv.is_empty() && s.decl_arrays.is_empty() {
                if !s.redirects.is_empty() {
                    if let Err(msg) = self.open_redirs(&s.redirects, io).await? {
                        self.write_err(io, &msg)?;
                        self.state.set_last_status(1);
                        return Ok(SimpleRes::Done(Ctl::Normal));
                    }
                    self.activate_proc_outs();
                }
                for a in &s.assigns {
                    if let Err(ctl) = self.apply_assign(a, io).await? {
                        return Ok(SimpleRes::Done(ctl));
                    }
                }
                let status = self.subst_status.unwrap_or(0);
                self.state.set_last_status(status);
                return Ok(SimpleRes::Done(Ctl::Normal));
            }
            let mut assigns = Vec::with_capacity(s.assigns.len());
            for a in &s.assigns {
                let v = match self.expand_single(&a.value).await? {
                    Ok(v) => v,
                    Err(msg) => return self.abort(io, &msg),
                };
                let v = if a.append {
                    format!("{}{v}", self.state.var(&a.name).unwrap_or_default())
                } else {
                    v
                };
                if self.state.is_readonly(&a.name) {
                    return self.abort(io, &format!("xsh: {}: readonly variable", a.name));
                }
                assigns.push((a.name.clone(), v));
            }
            if self.state.options().xtrace {
                self.trace(&assigns, &argv, io)?;
            }
            // Special handling for `exec` with no program: apply redirections
            // persistently to the shell's default I/O streams and extra fds.
            if argv[0] == "exec" && (argv.len() == 1 || (argv.len() == 2 && argv[1] == "--")) {
                if !s.redirects.is_empty() {
                    let base = self.state.persistent_io().clone();
                    match self.open_redirs(&s.redirects, &base).await? {
                        Ok(new_io) => {
                            self.state.set_persistent_io(new_io);
                            self.activate_proc_outs();
                        }
                        Err(msg) => {
                            self.write_err(io, &msg)?;
                            self.state.set_last_status(1);
                            return Ok(SimpleRes::Done(Ctl::Normal));
                        }
                    }
                }
                self.state.set_last_status(0);
                return Ok(SimpleRes::Done(Ctl::Normal));
            }
            let owned_io;
            let io2 = if s.redirects.is_empty() {
                io
            } else {
                owned_io = match self.open_redirs(&s.redirects, io).await? {
                    Ok(io2) => io2,
                    Err(msg) => {
                        self.write_err(io, &msg)?;
                        self.state.set_last_status(1);
                        return Ok(SimpleRes::Done(Ctl::Normal));
                    }
                };
                &owned_io
            };
            if let Some(last_arg) = argv.last() {
                self.state.set_last_arg(last_arg);
            }
            if !s.decl_arrays.is_empty() {
                self.activate_proc_outs();
                let (name, args) = (&argv[0], &argv[1..]);
                let ctl = self
                    .run_decl_with_arrays(name, args, &s.decl_arrays, io2)
                    .await?;
                return Ok(SimpleRes::Done(ctl));
            }
            if !self.state.functions().is_empty()
                && let Some(body) = self.state.functions().get(&argv[0]).cloned()
            {
                self.activate_proc_outs();
                let fn_name = argv[0].clone();
                let args = argv.split_off(1);
                let saved = (!assigns.is_empty()).then(|| self.apply_temp(&assigns));
                let saved_root = self.root_io;
                if !s.redirects.is_empty() {
                    self.root_io = false;
                }
                let ctl = self.call_function(&fn_name, &body, args, io2).await;
                self.root_io = saved_root;
                if let Some(saved) = saved {
                    self.restore_temp(saved);
                }
                return Ok(SimpleRes::Done(ctl?));
            }
            let (name, args) = (&argv[0], &argv[1..]);
            if builtins::is_builtin(name) {
                self.activate_proc_outs();
                let saved = (!assigns.is_empty()).then(|| self.apply_temp(&assigns));
                let saved_root = self.root_io;
                if !s.redirects.is_empty() {
                    self.root_io = false;
                }
                let ctl = self.run_builtin(name, args, io2).await;
                self.root_io = saved_root;
                if let Some(saved) = saved {
                    self.restore_temp(saved);
                }
                return Ok(SimpleRes::Done(ctl?));
            }
            if args.is_empty()
                && assigns.is_empty()
                && self.state.options().autocd
                && !builtins::has_program(name, self.state)
                && self.state.resolve(name).is_dir()
            {
                self.activate_proc_outs();
                let dir_arg = [argv.remove(0)];
                let ctl = self.run_builtin("cd", &dir_arg, io2).await?;
                return Ok(SimpleRes::Done(ctl));
            }
            match self.spawn(name, args, &assigns, io2)? {
                Ok(sp) => Ok(SimpleRes::Spawned(sp)),
                Err(status) => {
                    self.state.set_last_status(status);
                    Ok(SimpleRes::Done(Ctl::Normal))
                }
            }
        })
    }

    async fn exec_pipe_filter(&mut self, s: &Simple, io: &Io) -> Result<SimpleRes> {
        self.subst_status = None;
        let Some(word) = s.words.first() else {
            return Ok(SimpleRes::Done(Ctl::Normal));
        };
        let pattern = match self.expand_single(word).await? {
            Ok(p) => p,
            Err(msg) => return self.abort(io, &msg),
        };
        let color = if self.state.var("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            "--color=never"
        } else {
            "--color=auto"
        };
        let args = vec![
            "-i".to_owned(),
            "-F".to_owned(),
            "-a".to_owned(),
            "--line-buffered".to_owned(),
            color.to_owned(),
            "--".to_owned(),
            pattern,
        ];
        let grep = if std::path::Path::new("/usr/bin/grep").is_file() {
            "/usr/bin/grep"
        } else {
            "grep"
        };
        if self.state.options().xtrace {
            let mut trace_argv = Vec::with_capacity(args.len() + 1);
            trace_argv.push("grep".to_owned());
            trace_argv.extend(args.iter().cloned());
            self.trace(&[], &trace_argv, io)?;
        }
        let owned_io;
        let io2 = if s.redirects.is_empty() {
            io
        } else {
            owned_io = match self.open_redirs(&s.redirects, io).await? {
                Ok(io2) => io2,
                Err(msg) => {
                    self.write_err(io, &msg)?;
                    self.state.set_last_status(1);
                    return Ok(SimpleRes::Done(Ctl::Normal));
                }
            };
            &owned_io
        };
        match self.spawn(grep, &args, &[], io2)? {
            Ok(sp) => Ok(SimpleRes::Spawned(sp)),
            Err(status) => {
                self.state.set_last_status(status);
                Ok(SimpleRes::Done(Ctl::Normal))
            }
        }
    }

    fn plan(&self, sink: &Sink, is_err: bool) -> Result<(Stdio, Plan)> {
        let bg = self.background;
        Ok(match sink {
            Sink::Stdout => {
                if self.state.log_enabled() && !bg {
                    (Stdio::piped(), Plan::OutTee)
                } else if is_err {
                    (Stdio::from(io::stdout()), Plan::Direct)
                } else {
                    (Stdio::inherit(), Plan::Direct)
                }
            }
            Sink::Stderr => {
                let capture = self.state.capture_stderr() && !self.state.log_enabled();
                if let Some((reader, slave)) = (is_err && capture && !bg).then(err_pty).flatten() {
                    (Stdio::from(slave), Plan::ErrPty(reader))
                } else if (self.state.capture_stderr() || self.state.log_enabled()) && !bg {
                    (Stdio::piped(), Plan::ErrTee)
                } else if is_err {
                    (Stdio::inherit(), Plan::Direct)
                } else {
                    (Stdio::from(io::stderr()), Plan::Direct)
                }
            }
            Sink::Null => (Stdio::null(), Plan::Direct),
            Sink::File(f) => (Stdio::from(f.try_clone()?), Plan::Direct),
            Sink::Buf(b) => (Stdio::piped(), Plan::Fill(Arc::clone(b))),
        })
    }

    fn resolve_program(&mut self, name: &str, overrides_path: bool) -> Option<PathBuf> {
        if name.contains('/') {
            return Some(self.state.resolve(name));
        }
        if overrides_path {
            return None;
        }
        if let Some(cached) = self.state.hash_lookup(name) {
            if builtins::is_executable(cached) {
                return Some(cached.to_path_buf());
            }
            self.state.hash_remove(name);
        }
        if let Some(found) = builtins::find_program_first(name, self.state) {
            self.state.hash_insert(name.to_owned(), found.clone());
            return Some(found);
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn spawn(
        &mut self,
        name: &str,
        args: &[String],
        assigns: &[(String, String)],
        io: &Io,
    ) -> Result<std::result::Result<Spawned, i32>> {
        let overrides_path = assigns.iter().any(|(k, _)| k == "PATH");
        if name.contains('/') && self.state.resolve(name).is_dir() {
            self.write_err(io, &format!("xsh: {name}: is a directory"))?;
            return Ok(Err(126));
        }
        let resolved = self.resolve_program(name, overrides_path);
        if resolved.is_none() && !overrides_path && self.state.var("PATH").is_some() {
            self.state.set_last_not_found(name.to_owned());
            self.write_err(io, &format!("xsh: command not found: {name}"))?;
            return Ok(Err(127));
        }
        let mut command = match &resolved {
            Some(path) => Proc::new(path),
            None => Proc::new(name),
        };
        let env = self.state.exported_env();
        command
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .envs(assigns.iter().map(|(k, v)| (k, v)))
            .current_dir(self.state.cwd());
        let needs_pgid = self.background
            || (self.state.job_control() && self.state.interactive() && io::stdin().is_terminal());
        if needs_pgid {
            let pg = self
                .pipe_pgid
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or(0);
            command.process_group(pg);
        }
        let mut feed = None;
        let stdin = match &io.input {
            Input::Inherit => Stdio::inherit(),
            Input::Null => Stdio::null(),
            Input::File(f) => {
                let file = f
                    .lock()
                    .map_err(|_| io::Error::other("input lock poisoned"))?
                    .rewind_and_clone()?;
                Stdio::from(file)
            }
            Input::Buf(b) => {
                let bytes = b
                    .lock()
                    .map(|mut g| {
                        let rest = g.data.get(g.pos..).unwrap_or_default().to_vec();
                        g.pos = g.data.len();
                        rest
                    })
                    .unwrap_or_default();
                feed = Some(bytes);
                Stdio::piped()
            }
        };
        let (stdout, out_plan) = self.plan(&io.out, false)?;
        let (stderr, err_plan) = self.plan(&io.err, true)?;
        command.stdin(stdin).stdout(stdout).stderr(stderr);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                let (status, msg) = match e.kind() {
                    ErrorKind::NotFound => {
                        self.state.set_last_not_found(name.to_owned());
                        (127, format!("xsh: command not found: {name}"))
                    }
                    ErrorKind::PermissionDenied => {
                        if self.state.resolve(name).is_dir() {
                            (126, format!("xsh: {name}: is a directory"))
                        } else {
                            (126, format!("xsh: permission denied: {name}"))
                        }
                    }
                    _ => (126, format!("xsh: {name}: {e}")),
                };
                self.write_err(io, &msg)?;
                return Ok(Err(status));
            }
        };
        // Child has now inherited any `/dev/fd/N` write ends; close ours and
        // launch `>(cmd)` consumers concurrently so they cannot inherit them.
        self.activate_proc_outs();
        if let (Some(bytes), Some(mut sink)) = (feed, child.stdin.take()) {
            tokio::spawn(async move {
                let _ = sink.write_all(&bytes).await;
            });
        }
        let mut readers = Vec::new();
        match out_plan {
            Plan::Direct => {}
            Plan::OutTee => {
                readers.extend(child.stdout.take().map(|s| Reader::OutTee(tee(s, true))));
            }
            Plan::ErrTee => {
                readers.extend(child.stdout.take().map(|s| Reader::ErrTee(tee(s, false))));
            }
            Plan::Fill(b) => readers.extend(child.stdout.take().map(|s| Reader::Fill(fill(s, b)))),
            Plan::ErrPty(f) => readers.push(Reader::ErrTee(tee(f, false))),
        }
        match err_plan {
            Plan::Direct => {}
            Plan::ErrPty(f) => readers.push(Reader::ErrTee(tee(f, false))),
            Plan::OutTee => {
                readers.extend(child.stderr.take().map(|s| Reader::OutTee(tee(s, true))));
            }
            Plan::ErrTee => {
                readers.extend(child.stderr.take().map(|s| Reader::ErrTee(tee(s, false))));
            }
            Plan::Fill(b) => readers.extend(child.stderr.take().map(|s| Reader::Fill(fill(s, b)))),
        }
        Ok(Ok(Spawned { child, readers }))
    }

    async fn call_function(
        &mut self,
        fn_name: &str,
        body: &Arc<Command>,
        args: Vec<String>,
        io: &Io,
    ) -> Result<Ctl> {
        if self.depth >= MAX_NESTING {
            self.write_err(io, "xsh: maximum function nesting level exceeded")?;
            self.state.set_last_status(1);
            return Ok(Ctl::Abort);
        }
        self.depth += 1;
        self.funcs += 1;
        let loops = std::mem::take(&mut self.loops);
        let old = self.state.replace_positional(args);
        self.state.push_func(fn_name.to_owned());
        self.state.push_frame();
        let res = match &**body {
            Command::Compound(Compound::Group(list), redirs) if redirs.is_empty() => {
                self.run_list_fast(list, io).await
            }
            _ => self.run_command(body, io).await,
        };
        let ctl = res?;
        self.run_return_trap(io).await?;
        self.state.pop_frame();
        self.state.pop_func();
        self.state.replace_positional(old);
        self.loops = loops;
        self.funcs -= 1;
        self.depth -= 1;
        Ok(match ctl {
            Ctl::Return | Ctl::Break(_) | Ctl::Continue(_) => Ctl::Normal,
            other => other,
        })
    }

    /// Runs `list` in a copy-on-write subshell; executes any `EXIT` trap
    /// installed inside the subshell before returning its status.
    pub(crate) async fn subshell(&mut self, list: &List, io: &Io) -> Result<i32> {
        let mut st = self.state.subshell_clone();
        let res: Result<i32> = {
            let mut sub = self.sub(&mut st);
            let ctl = sub.run_list(list, io).await?;
            let status = match ctl {
                Ctl::Exit(c) => c,
                _ => sub.state.last_status(),
            };
            sub.state.set_last_status(status);
            if sub.state.has_local_exit_trap()
                && let Some(cmd) = sub.state.traps_mut().remove("EXIT")
                && !cmd.is_empty()
            {
                sub.in_trap = true;
                let _ = sub.run_text(&cmd, io).await?;
                sub.state.set_last_status(status);
            }
            Ok(status)
        };
        self.state.adopt_logs(&mut st);
        let status = res?;
        self.state.set_last_status(status);
        Ok(status)
    }

    /// Runs `list` in a subshell and returns its output without trailing
    /// newlines.
    pub(crate) async fn capture(&mut self, list: &List) -> Result<String> {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let io = Io {
            out: Sink::Buf(Arc::clone(&buf)),
            ..self.state.persistent_io().clone()
        };
        let status = self.subshell(list, &io).await?;
        self.subst_status = Some(status);
        let bytes = buf
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let mut out = String::from_utf8_lossy(&bytes).into_owned();
        while out.ends_with('\n') {
            out.pop();
        }
        Ok(out)
    }

    async fn loop_body(&mut self, body: &List, io: &Io) -> Result<Option<Ctl>> {
        self.loops += 1;
        let res = self.run_list_fast(body, io).await;
        self.loops -= 1;
        Ok(match res? {
            Ctl::Break(n) if n > 1 => Some(Ctl::Break(n - 1)),
            Ctl::Break(_) => Some(Ctl::Normal),
            Ctl::Continue(n) if n > 1 => Some(Ctl::Continue(n - 1)),
            Ctl::Continue(_) | Ctl::Normal => None,
            other => Some(other),
        })
    }

    async fn cond_list(&mut self, list: &List, io: &Io) -> Result<Ctl> {
        self.cond += 1;
        let res = self.run_list_fast(list, io).await;
        self.cond -= 1;
        res
    }

    async fn run_select(
        &mut self,
        var: &str,
        values: &[String],
        body: &List,
        io: &Io,
    ) -> Result<Ctl> {
        if values.is_empty() {
            self.state.set_last_status(0);
            return Ok(Ctl::Normal);
        }
        let render_menu = |vals: &[String]| -> String {
            let mut menu = String::new();
            for (idx, item) in vals.iter().enumerate() {
                let _ =
                    std::fmt::Write::write_fmt(&mut menu, format_args!("{}) {item}\n", idx + 1));
            }
            menu
        };
        let menu = render_menu(values);
        let _ = self.write_sink(&io.err, menu.as_bytes())?;
        self.state.set_last_status(0);
        loop {
            let ps3 = self.state.var("PS3").unwrap_or("#? ").to_owned();
            let _ = self.write_sink(&io.err, ps3.as_bytes())?;
            let (raw, eof) = self.read_record(&io.input, b'\n', None).await?;
            if eof && raw.is_empty() {
                break;
            }
            let reply = String::from_utf8_lossy(&raw).into_owned();
            let trimmed = reply.trim();
            if trimmed.is_empty() {
                let _ = self.write_sink(&io.err, menu.as_bytes())?;
                if eof {
                    break;
                }
                continue;
            }
            if self.state.is_readonly(var) {
                self.write_err(io, &format!("xsh: {var}: readonly variable"))?;
                self.state.set_last_status(1);
                return Ok(Ctl::Abort);
            }
            self.state.set_var_str("REPLY", &reply);
            let chosen = trimmed
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|idx| values.get(idx))
                .map_or("", String::as_str);
            self.state.set_var_str(var, chosen);
            match self.loop_body(body, io).await? {
                None => {}
                Some(Ctl::Normal) => break,
                Some(other) => return Ok(other),
            }
            if eof {
                break;
            }
        }
        Ok(Ctl::Normal)
    }

    #[allow(clippy::too_many_lines)]
    fn run_compound<'s>(&'s mut self, c: &'s Compound, io: &'s Io) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            match c {
                Compound::Group(list) => self.run_list_fast(list, io).await,
                Compound::Subshell(list) => {
                    self.subshell(list, io).await?;
                    Ok(Ctl::Normal)
                }
                Compound::If {
                    branches,
                    otherwise,
                } => {
                    for (cond, body) in branches {
                        let ctl = self.cond_list(cond, io).await?;
                        if ctl != Ctl::Normal {
                            return Ok(ctl);
                        }
                        if self.state.last_status() == 0 {
                            return self.run_list_fast(body, io).await;
                        }
                    }
                    if let Some(list) = otherwise {
                        self.run_list_fast(list, io).await
                    } else {
                        self.state.set_last_status(0);
                        Ok(Ctl::Normal)
                    }
                }
                Compound::While { until, cond, body } => {
                    let mut status = 0;
                    loop {
                        let ctl = self.cond_list(cond, io).await?;
                        if ctl != Ctl::Normal {
                            return Ok(ctl);
                        }
                        if (self.state.last_status() == 0) == *until {
                            break;
                        }
                        let stop = self.loop_body(body, io).await?;
                        status = self.state.last_status();
                        match stop {
                            None => {}
                            Some(Ctl::Normal) => break,
                            Some(other) => return Ok(other),
                        }
                    }
                    self.state.set_last_status(status);
                    Ok(Ctl::Normal)
                }
                Compound::For {
                    var,
                    items,
                    body,
                    select,
                } => {
                    let values = match items {
                        None => self.state.positional().to_vec(),
                        Some(words) => {
                            let mut v = Vec::new();
                            for w in words {
                                match self.expand_fields(w).await? {
                                    Ok(f) => v.extend(f),
                                    Err(msg) => {
                                        self.write_err(io, &msg)?;
                                        self.state.set_last_status(1);
                                        return Ok(Ctl::Abort);
                                    }
                                }
                            }
                            v
                        }
                    };
                    if *select {
                        return self.run_select(var, &values, body, io).await;
                    }
                    self.state.set_last_status(0);
                    for value in values {
                        if self.state.is_readonly(var) {
                            self.write_err(io, &format!("xsh: {var}: readonly variable"))?;
                            self.state.set_last_status(1);
                            return Ok(Ctl::Abort);
                        }
                        self.state.set_var_str(var, &value);
                        match self.loop_body(body, io).await? {
                            None => {}
                            Some(Ctl::Normal) => break,
                            Some(other) => return Ok(other),
                        }
                    }
                    Ok(Ctl::Normal)
                }
                Compound::ArithFor {
                    init,
                    cond,
                    step,
                    body,
                } => {
                    if let Err(msg) = self.arith_word(init).await? {
                        return self.arith_fail(io, &msg);
                    }
                    self.state.set_last_status(0);
                    let cond_empty = cond.segs.iter().all(|s| {
                        matches!(s, crate::ast::Seg::Lit { text, .. } if text.trim().is_empty())
                    });
                    let cond_parsed = if cond_empty {
                        None
                    } else if let [Seg::Lit { text, .. }] = cond.segs.as_slice() {
                        Some((text.as_str(), arith::parse(text)))
                    } else {
                        None
                    };
                    let step_parsed = if let [Seg::Lit { text, .. }] = step.segs.as_slice() {
                        Some((text.as_str(), arith::parse(text)))
                    } else {
                        None
                    };
                    loop {
                        if !cond_empty {
                            let v = match &cond_parsed {
                                Some((src, Ok(ast))) => arith::eval_expr(ast, self.state)
                                    .map_err(|e| format!("xsh: {}: {e}", src.trim())),
                                Some((src, Err(e))) => Err(format!("xsh: {}: {e}", src.trim())),
                                None => self.arith_word(cond).await?,
                            };
                            match v {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(msg) => return self.arith_fail(io, &msg),
                            }
                        }
                        match self.loop_body(body, io).await? {
                            None => {}
                            Some(Ctl::Normal) => break,
                            Some(other) => return Ok(other),
                        }
                        let step_res = match &step_parsed {
                            Some((src, Ok(ast))) => arith::eval_expr(ast, self.state)
                                .map_err(|e| format!("xsh: {}: {e}", src.trim())),
                            Some((src, Err(e))) => Err(format!("xsh: {}: {e}", src.trim())),
                            None => self.arith_word(step).await?,
                        };
                        if let Err(msg) = step_res {
                            return self.arith_fail(io, &msg);
                        }
                    }
                    Ok(Ctl::Normal)
                }
                Compound::Case { word, arms } => {
                    let subject = match self.expand_single(word).await? {
                        Ok(s) => s,
                        Err(msg) => return self.arith_fail(io, &msg),
                    };
                    let nocase = self.state.options().nocasematch;
                    self.state.set_last_status(0);
                    let mut fall = false;
                    for arm in arms {
                        let mut hit = fall;
                        if !hit {
                            for p in &arm.patterns {
                                let pat = match self.expand_pattern(p).await? {
                                    Ok(p) => p,
                                    Err(msg) => return self.arith_fail(io, &msg),
                                };
                                if glob::matches_opt(&pat, &subject, nocase) {
                                    hit = true;
                                    break;
                                }
                            }
                        }
                        if !hit {
                            continue;
                        }
                        let ctl = self.run_list_fast(&arm.body, io).await?;
                        if ctl != Ctl::Normal {
                            return Ok(ctl);
                        }
                        match arm.end {
                            CaseEnd::Break => return Ok(Ctl::Normal),
                            CaseEnd::Fall => fall = true,
                            CaseEnd::Test => fall = false,
                        }
                    }
                    Ok(Ctl::Normal)
                }
                Compound::Arith(expr) => match self.arith_word(expr).await? {
                    Ok(v) => {
                        if self.state.options().xtrace {
                            self.write_err(io, &format!("+ (( {v} ))"))?;
                        }
                        self.state.set_last_status(i32::from(v == 0));
                        Ok(Ctl::Normal)
                    }
                    Err(msg) => self.arith_fail(io, &msg),
                },
                Compound::Cond(words) => self.cond_expr(words, io).await,
            }
        })
    }

    fn arith_fail(&mut self, io: &Io, msg: &str) -> Result<Ctl> {
        self.write_err(io, msg)?;
        self.state.set_last_status(1);
        Ok(if msg.contains("unbound variable") {
            Ctl::Abort
        } else {
            Ctl::Normal
        })
    }

    async fn cond_expr(&mut self, words: &[crate::ast::Word], io: &Io) -> Result<Ctl> {
        const OPS: &[&str] = &["&&", "||", "!", "(", ")", "==", "=", "!=", "<", ">", "=~"];
        let mut toks = Vec::with_capacity(words.len());
        let mut pattern_next = false;
        for w in words {
            let op = w
                .plain()
                .is_some_and(|p| OPS.contains(&p) || p.starts_with('-'));
            let text = match self.expand_single(w).await? {
                Ok(t) => t,
                Err(msg) => return self.arith_fail(io, &msg),
            };
            let pattern = if pattern_next
                && (w.is_quoted() || w.segs.iter().any(|s| matches!(s, Seg::Tilde(_))))
            {
                match self.expand_pattern(w).await? {
                    Ok(p) => Some(Cow::Owned(p)),
                    Err(msg) => return self.arith_fail(io, &msg),
                }
            } else {
                None
            };
            pattern_next = op && matches!(text.as_str(), "==" | "=" | "!=");
            toks.push(Tok {
                text: Cow::Owned(text),
                op,
                pattern,
            });
        }
        if self.state.options().xtrace {
            let line: Vec<&str> = toks.iter().map(|t| t.text.as_ref()).collect();
            self.write_err(io, &format!("+ [[ {} ]]", line.join(" ")))?;
        }
        let res = {
            let state = &*self.state;
            test::eval_with_rematch(&toks, true, state.cwd(), state.options(), &|n| {
                state.is_set_spec(n)
            })
        };
        match res {
            Ok(out) => {
                if let Some(caps) = out.rematch {
                    self.state.set_indexed_array("BASH_REMATCH", caps);
                }
                self.state.set_last_status(i32::from(!out.matched));
            }
            Err(e) => {
                self.write_err(io, &format!("xsh: [[: {e}"))?;
                self.state.set_last_status(2);
            }
        }
        Ok(Ctl::Normal)
    }

    /// Parses and runs `text` in this context (for traps and `eval`).
    pub(crate) async fn run_text(&mut self, text: &str, io: &Io) -> Result<Ctl> {
        if self.depth >= MAX_NESTING {
            self.write_err(io, "xsh: maximum nesting level exceeded")?;
            self.state.set_last_status(1);
            return Ok(Ctl::Abort);
        }
        self.depth += 1;
        let res = match parser::parse_program(text, self.state.aliases()) {
            Ok(list) => self.run_list(&list, io).await,
            Err(e) => {
                self.write_err(io, &format!("xsh: {e}"))?;
                self.state.set_last_status(2);
                Ok(Ctl::Normal)
            }
        };
        self.depth -= 1;
        res
    }

    #[allow(clippy::too_many_lines)]
    fn apply_redir_target(&self, r: &Redir, target: String, io: &mut Io) -> Exp<()> {
        let input_op = matches!(
            r.op,
            RedirOp::In(_)
                | RedirOp::ReadWrite(_)
                | RedirOp::DupIn(_)
                | RedirOp::HereDoc(_)
                | RedirOp::HereString(_)
        );
        let fd = r.fd.unwrap_or(u32::from(!input_op));
        if input_op {
            if let RedirOp::DupIn(_) = &r.op {
                let resolved = match target.as_str() {
                    "-" => None,
                    "0" => Some(io.input.clone()),
                    t => {
                        let Ok(src_fd) = t.parse::<u32>() else {
                            return Err(format!("xsh: {t}: bad file descriptor"));
                        };
                        let Some(entry) = io.extra.get(&src_fd) else {
                            return Err(format!("xsh: {t}: bad file descriptor"));
                        };
                        match entry {
                            ExtraFd::In(inp) => Some(inp.clone()),
                            ExtraFd::ReadWrite(f) => Some(Input::file(Arc::clone(f))),
                            ExtraFd::Out(_) => {
                                return Err(format!("xsh: {t}: bad file descriptor"));
                            }
                        }
                    }
                };
                match (fd, resolved) {
                    (0, None) => io.input = Input::Null,
                    (0, Some(inp)) => io.input = inp,
                    (n, None) if n >= 3 => {
                        io.extra.remove(&n);
                    }
                    (n, Some(inp)) if n >= 3 => {
                        io.extra.insert(n, ExtraFd::In(inp));
                    }
                    _ => return Err(format!("xsh: {fd}: bad file descriptor")),
                }
                return Ok(());
            }
            if let RedirOp::ReadWrite(_) = &r.op {
                let f = self.open_file(&target, true, true, false, false)?;
                match fd {
                    0 => io.input = Input::file(f),
                    n if n >= 3 => {
                        io.extra.insert(n, ExtraFd::ReadWrite(f));
                    }
                    _ => return Err(format!("xsh: {fd}: bad file descriptor")),
                }
                return Ok(());
            }
            let inp = match &r.op {
                RedirOp::HereDoc(_) => buf_input(target.into_bytes()),
                RedirOp::HereString(_) => buf_input(format!("{target}\n").into_bytes()),
                _ if target == "/dev/null" => Input::Null,
                _ => Input::file(self.open_file(&target, true, false, false, false)?),
            };
            match fd {
                0 => io.input = inp,
                n if n >= 3 => {
                    io.extra.insert(n, ExtraFd::In(inp));
                }
                _ => {
                    return Err(format!(
                        "xsh: {fd}: input redirection only works on 0 or >= 3"
                    ));
                }
            }
            return Ok(());
        }
        let sink = match &r.op {
            RedirOp::Out { clobber, .. } => {
                if target == "/dev/null" {
                    Sink::Null
                } else {
                    if self.state.options().noclobber
                        && !clobber
                        && self.state.resolve(&target).is_file()
                    {
                        return Err(format!("xsh: {target}: cannot overwrite existing file"));
                    }
                    Sink::File(self.open_file(&target, false, true, false, true)?)
                }
            }
            RedirOp::Append(_) => {
                if target == "/dev/null" {
                    Sink::Null
                } else {
                    Sink::File(self.open_file(&target, false, true, true, false)?)
                }
            }
            RedirOp::Both { append, .. } => {
                if target == "/dev/null" {
                    io.out = Sink::Null;
                    io.err = Sink::Null;
                } else {
                    let f = self.open_file(&target, false, true, *append, !append)?;
                    io.out = Sink::File(Arc::clone(&f));
                    io.err = Sink::File(f);
                }
                return Ok(());
            }
            RedirOp::DupOut(_) => match target.as_str() {
                "-" => {
                    if fd >= 3 {
                        io.extra.remove(&fd);
                        return Ok(());
                    }
                    Sink::Null
                }
                "1" => io.out.clone(),
                "2" => io.err.clone(),
                t if r.fd.is_none() && !t.bytes().all(|b| b.is_ascii_digit()) => {
                    if t == "/dev/null" {
                        io.out = Sink::Null;
                        io.err = Sink::Null;
                    } else {
                        let f = self.open_file(t, false, true, false, true)?;
                        io.out = Sink::File(Arc::clone(&f));
                        io.err = Sink::File(f);
                    }
                    return Ok(());
                }
                t => {
                    let Ok(src_fd) = t.parse::<u32>() else {
                        return Err(format!("xsh: {t}: bad file descriptor"));
                    };
                    let Some(entry) = io.extra.get(&src_fd) else {
                        return Err(format!("xsh: {t}: bad file descriptor"));
                    };
                    match entry {
                        ExtraFd::Out(s) => s.clone(),
                        ExtraFd::ReadWrite(f) => Sink::File(Arc::clone(f)),
                        ExtraFd::In(_) => return Err(format!("xsh: {t}: bad file descriptor")),
                    }
                }
            },
            _ => return Ok(()),
        };
        match fd {
            1 => io.out = sink,
            2 => io.err = sink,
            n if n >= 3 => {
                io.extra.insert(n, ExtraFd::Out(sink));
            }
            _ => return Err(format!("xsh: {fd}: bad file descriptor")),
        }
        Ok(())
    }

    async fn open_redirs(&mut self, redirs: &[Redir], io: &Io) -> Result<Exp<Io>> {
        if let Some(res) = self.try_open_redirs_sync(redirs, io) {
            return Ok(res);
        }
        let mut io = io.clone();
        for r in redirs {
            let target = match &r.op {
                RedirOp::HereDoc(w) | RedirOp::HereString(w) => {
                    match self.expand_single(w).await? {
                        Ok(t) => t,
                        Err(e) => return Ok(Err(e)),
                    }
                }
                RedirOp::In(w)
                | RedirOp::Out { target: w, .. }
                | RedirOp::Append(w)
                | RedirOp::ReadWrite(w)
                | RedirOp::DupOut(w)
                | RedirOp::DupIn(w)
                | RedirOp::Both { target: w, .. } => match self.expand_single(w).await? {
                    Ok(t) if t.is_empty() => return Ok(Err("xsh: ambiguous redirect".into())),
                    Ok(t) => t,
                    Err(e) => return Ok(Err(e)),
                },
            };
            if let Err(e) = self.apply_redir_target(r, target, &mut io) {
                return Ok(Err(e));
            }
        }
        Ok(Ok(io))
    }

    #[allow(clippy::fn_params_excessive_bools, reason = "mirrors OpenOptions")]
    fn open_file(
        &self,
        target: &str,
        read: bool,
        write: bool,
        append: bool,
        truncate: bool,
    ) -> std::result::Result<Arc<std::fs::File>, String> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(read);
        if write {
            opts.create(true);
            if append {
                opts.append(true);
            } else {
                opts.write(true).truncate(truncate);
            }
        }
        if let Some(mask) = self.state.umask() {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o666 & !mask);
        }
        opts.open(self.state.resolve(target))
            .map(Arc::new)
            .map_err(|e| format!("xsh: {target}: {e}"))
    }

    #[allow(clippy::too_many_lines)]
    fn run_builtin<'s>(
        &'s mut self,
        name: &'s str,
        args: &'s [String],
        io: &'s Io,
    ) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            match name {
                "eval" => {
                    let text = args.join(" ");
                    self.run_text(&text, io).await
                }
                "source" | "." => self.source(name, args, io).await,
                "exec" => self.exec_builtin(args, io).await,
                "command" => self.command_builtin(args, io).await,
                "builtin" => match args.split_first() {
                    Some((n, rest)) if builtins::is_builtin(n) => {
                        self.run_builtin(n, rest, io).await
                    }
                    Some((n, _)) => {
                        let out =
                            Output::fail(1, format!("xsh: builtin: {n}: not a shell builtin"));
                        self.emit(out, io)
                    }
                    None => {
                        self.state.set_last_status(0);
                        Ok(Ctl::Normal)
                    }
                },
                "read" => self.read_builtin(args, io).await,
                "break" | "continue" => self.break_continue(name, args, io),
                "return" => self.return_builtin(args, io),
                "local" => self.local_builtin(args, io),
                "declare" | "typeset" => {
                    let out = builtins::declare_cmd(args, self.state, self.funcs > 0);
                    self.emit(out, io)
                }
                "cd" | "pushd" | "popd" => {
                    let old_cwd = self.state.cwd().to_path_buf();
                    let out = builtins::run(name, args, self.state, self.jobs).await;
                    let ok = out.status == 0;
                    let ctl = self.emit(out, io)?;
                    if ok && self.state.cwd() != old_cwd {
                        self.run_hook("chpwd", &[], io).await?;
                    }
                    Ok(ctl)
                }
                _ => {
                    let out = builtins::run(name, args, self.state, self.jobs).await;
                    self.emit(out, io)
                }
            }
        })
    }

    fn break_continue(&mut self, name: &str, args: &[String], io: &Io) -> Result<Ctl> {
        let n = match args.first().map(|a| a.parse::<u32>()) {
            None => 1,
            Some(Ok(n)) if n >= 1 => n,
            Some(_) => {
                let out = Output::fail(1, format!("{name}: loop count must be a positive number"));
                return self.emit(out, io);
            }
        };
        if self.loops == 0 {
            let out = Output {
                stderr: format!("xsh: {name}: only meaningful in a loop\n"),
                ..Output::default()
            };
            return self.emit(out, io);
        }
        self.state.set_last_status(0);
        let n = n.min(self.loops);
        Ok(if name == "break" {
            Ctl::Break(n)
        } else {
            Ctl::Continue(n)
        })
    }

    fn return_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        if self.funcs == 0 && self.sources == 0 {
            let out = Output::fail(
                2,
                "return: can only return from a function or sourced script",
            );
            return self.emit(out, io);
        }
        let status = match args.first().map(|a| a.parse::<i32>()) {
            None => self.state.last_status(),
            Some(Ok(n)) => n & 0xff,
            Some(Err(_)) => {
                let out = Output::fail(2, "return: numeric argument required");
                self.emit(out, io)?;
                2
            }
        };
        self.state.set_last_status(status);
        Ok(Ctl::Return)
    }

    fn local_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        if self.funcs == 0 {
            return self.emit(Output::fail(1, "local: can only be used in a function"), io);
        }
        let has_flags = args
            .first()
            .is_some_and(|a| (a.starts_with('-') || a.starts_with('+')) && a.len() >= 2);
        if has_flags {
            let out = builtins::declare_cmd(args, self.state, true);
            return self.emit(out, io);
        }
        let mut out = Output::default();
        for a in args {
            let (n, v) = a
                .split_once('=')
                .map_or((a.as_str(), None), |(n, v)| (n, Some(v)));
            if !parser::is_var_name(n) {
                out.error(1, format!("local: `{a}`: not a valid identifier"));
                continue;
            }
            if self.state.is_readonly(n) {
                out.error(1, format!("local: {n}: readonly variable"));
                continue;
            }
            self.state.make_local(n);
            match v {
                Some(v) => self.state.set_var_str(n, v),
                None => self.state.clear_var(n),
            }
        }
        self.emit(out, io)
    }

    async fn source(&mut self, name: &str, args: &[String], io: &Io) -> Result<Ctl> {
        let Some((file, rest)) = args.split_first() else {
            let out = Output::fail(2, format!("{name}: filename argument required"));
            return self.emit(out, io);
        };
        let path = if file.contains('/') {
            self.state.resolve(file)
        } else {
            let path_var = self.state.var("PATH").unwrap_or_default().to_owned();
            std::env::split_paths(&path_var)
                .map(|d| d.join(file))
                .find(|p| p.is_file())
                .unwrap_or_else(|| self.state.resolve(file))
        };
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) => {
                let out = Output::fail(1, format!("xsh: {name}: {file}: {e}"));
                return self.emit(out, io);
            }
        };
        if self.depth >= MAX_NESTING {
            let out = Output::fail(1, format!("xsh: {name}: maximum nesting level exceeded"));
            return self.emit(out, io);
        }
        let saved = (!rest.is_empty()).then(|| self.state.replace_positional(rest.to_vec()));
        self.sources += 1;
        self.depth += 1;
        let res = self.run_script(&text, io).await;
        self.run_return_trap(io).await?;
        self.depth -= 1;
        self.sources -= 1;
        if let Some(old) = saved {
            self.state.replace_positional(old);
        }
        Ok(match res? {
            Ctl::Return => Ctl::Normal,
            other => other,
        })
    }

    /// Runs a script one complete top-level item at a time in O(N) total time
    /// so aliases defined on one line apply to subsequent lines, aborting
    /// immediately on syntax error or `Ctl::Abort`.
    pub(crate) async fn run_script(&mut self, text: &str, io: &Io) -> Result<Ctl> {
        let mut sp = parser::ScriptParser::new(text);
        self.state.set_last_status(0);
        loop {
            match sp.next_item(self.state.aliases()) {
                Ok(None) => return Ok(Ctl::Normal),
                Ok(Some(item)) => {
                    let list = List(vec![item]);
                    let ctl = self.run_list(&list, io).await?;
                    if ctl != Ctl::Normal {
                        return Ok(self.apply_abort_errexit(ctl));
                    }
                }
                Err(crate::Error::Incomplete) => {
                    self.write_err(io, "xsh: syntax error: unexpected end of file")?;
                    self.state.set_last_status(2);
                    return Ok(if self.state.options().errexit {
                        Ctl::Exit(2)
                    } else {
                        Ctl::Abort
                    });
                }
                Err(e) => {
                    self.write_err(io, &format!("xsh: {e}"))?;
                    self.state.set_last_status(2);
                    return Ok(if self.state.options().errexit {
                        Ctl::Exit(2)
                    } else {
                        Ctl::Abort
                    });
                }
            }
        }
    }

    async fn exec_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let Some((prog, rest)) = args.split_first() else {
            self.state.set_last_status(0);
            return Ok(Ctl::Normal);
        };
        if let Some(cmd) = self.state.trap("EXIT").map(str::to_owned) {
            self.state.traps_mut().remove("EXIT");
            self.run_text(&cmd, io).await?;
        }
        if let Err(e) = apply_exec_io(io) {
            let out = Output::fail(1, format!("xsh: exec: {e}"));
            return self.emit(out, io);
        }
        let env = self.state.exported_env();
        let err = std::process::Command::new(prog)
            .args(rest)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir(self.state.cwd())
            .exec();
        let status = if err.kind() == ErrorKind::NotFound {
            127
        } else {
            126
        };
        let out = Output::fail(status, format!("xsh: exec: {prog}: {err}"));
        self.emit(out, io)
    }

    async fn command_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let mut i = 0;
        let (mut v, mut big_v) = (false, false);
        while let Some(a) = args.get(i) {
            match a.as_str() {
                "-v" => v = true,
                "-V" => big_v = true,
                "-p" => {}
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        let rest = args.get(i..).unwrap_or_default();
        if v || big_v {
            let mut out = Output::default();
            for name in rest {
                let line = if let Some(a) = self.state.aliases().get(name.as_str()) {
                    if big_v {
                        format!("{name} is aliased to `{a}'")
                    } else {
                        format!("alias {name}={}", builtins::quote(a))
                    }
                } else if builtins::KEYWORDS.contains(&name.as_str()) {
                    if big_v {
                        format!("{name} is a shell keyword")
                    } else {
                        name.clone()
                    }
                } else if self.state.functions().contains_key(name.as_str()) {
                    if big_v {
                        format!("{name} is a function")
                    } else {
                        name.clone()
                    }
                } else if builtins::is_builtin(name) {
                    if big_v {
                        format!("{name} is a shell builtin")
                    } else {
                        name.clone()
                    }
                } else if let Some(p) = builtins::find_program_first(name, self.state) {
                    if big_v {
                        format!("{name} is {}", p.display())
                    } else {
                        p.display().to_string()
                    }
                } else {
                    if big_v {
                        let _ = std::fmt::Write::write_fmt(
                            &mut out.stderr,
                            format_args!("xsh: command: {name}: not found\n"),
                        );
                    }
                    out.status = 1;
                    continue;
                };
                out.stdout.push_str(&line);
                out.stdout.push('\n');
            }
            return self.emit(out, io);
        }
        let Some((prog, rest)) = rest.split_first() else {
            self.state.set_last_status(0);
            return Ok(Ctl::Normal);
        };
        if builtins::is_builtin(prog) {
            return self.run_builtin(prog, rest, io).await;
        }
        match self.spawn(prog, rest, &[], io)? {
            Ok(sp) => {
                let code = self.run_foreground_spawned(sp).await?;
                self.state.set_last_status(code);
            }
            Err(status) => self.state.set_last_status(status),
        }
        Ok(Ctl::Normal)
    }

    fn read_record_sync(
        input: &Input,
        delim: u8,
        max_chars: Option<usize>,
    ) -> Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        match input {
            Input::Buf(b) => {
                let Ok(mut g) = b.lock() else {
                    return Ok((out, true));
                };
                let rest = g.data.get(g.pos..).unwrap_or_default();
                if let Some(limit) = max_chars {
                    let mut count = 0usize;
                    let mut taken = 0usize;
                    for &byte in rest {
                        if count >= limit {
                            break;
                        }
                        out.push(byte);
                        taken += 1;
                        if (byte & 0xc0) != 0x80 {
                            count += 1;
                        }
                    }
                    g.pos += taken;
                    return Ok((out, count < limit));
                }
                if let Some(i) = rest.iter().position(|c| *c == delim) {
                    out.extend_from_slice(rest.get(..i).unwrap_or_default());
                    g.pos += i + 1;
                    Ok((out, false))
                } else {
                    out.extend_from_slice(rest);
                    g.pos = g.data.len();
                    Ok((out, true))
                }
            }
            Input::File(f) => {
                let mut g = f
                    .lock()
                    .map_err(|_| io::Error::other("input lock poisoned"))?;
                Ok(g.read_record(delim, max_chars)?)
            }
            Input::Null | Input::Inherit => Ok((out, true)),
        }
    }

    fn parse_read_args(args: &[String]) -> std::result::Result<ReadOpts, (i32, String)> {
        let mut opts = ReadOpts::default();
        let mut i = 0;
        while let Some(a) = args.get(i) {
            i += 1;
            if !opts.names.is_empty() || !a.starts_with('-') || a == "-" {
                opts.names.push(a.clone());
                continue;
            }
            if a == "--" {
                opts.names
                    .extend(args.get(i..).unwrap_or_default().iter().cloned());
                break;
            }
            let flags: Vec<char> = a.chars().skip(1).collect();
            for (k, c) in flags.iter().enumerate() {
                match c {
                    'r' => opts.raw = true,
                    's' => opts.silent = true,
                    'p' | 'd' | 't' | 'n' | 'a' => {
                        let tail: String = flags.get(k + 1..).unwrap_or_default().iter().collect();
                        let value = if tail.is_empty() {
                            i += 1;
                            args.get(i - 1).cloned().unwrap_or_default()
                        } else {
                            tail
                        };
                        match c {
                            'p' => opts.prompt = Some(value),
                            'd' => opts.delim = value.bytes().next().unwrap_or(0),
                            't' => match value.trim().parse::<f64>() {
                                Ok(secs) if secs.is_finite() && secs >= 0.0 => {
                                    opts.timeout = Some(Duration::from_secs_f64(secs));
                                }
                                _ => {
                                    return Err((
                                        2,
                                        format!("read: {value}: invalid timeout specification"),
                                    ));
                                }
                            },
                            'n' => match value.trim().parse::<usize>() {
                                Ok(n) => opts.nchars = Some(n),
                                Err(_) => {
                                    return Err((2, format!("read: {value}: invalid number")));
                                }
                            },
                            'a' => {
                                if !parser::is_var_name(&value) {
                                    return Err((
                                        1,
                                        format!("read: `{value}': not a valid identifier"),
                                    ));
                                }
                                opts.array = Some(value);
                            }
                            _ => {}
                        }
                        break;
                    }
                    _ => return Err((2, format!("read: -{c}: invalid option"))),
                }
            }
        }
        if let Some(bad) = opts.names.iter().find(|n| !parser::is_var_name(n)) {
            return Err((1, format!("read: `{bad}': not a valid identifier")));
        }
        Ok(opts)
    }

    fn read_builtin_sync(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let opts = match Self::parse_read_args(args) {
            Ok(o) => o,
            Err((code, msg)) => return self.emit(Output::fail(code, msg), io),
        };
        if let Some(p) = &opts.prompt {
            let _ = self.write_sink(&io.err, p.as_bytes())?;
        }
        let mut line = Vec::new();
        let mut eof;
        loop {
            let (chunk, end) = Self::read_record_sync(&io.input, opts.delim, opts.nchars)?;
            eof = end;
            if opts.raw || opts.nchars.is_some() {
                line = chunk;
                break;
            }
            let mut it = chunk.into_iter().peekable();
            let mut cont = false;
            while let Some(b) = it.next() {
                if b == b'\\' {
                    match it.next() {
                        Some(n) => line.push(n),
                        None => cont = true,
                    }
                } else {
                    line.push(b);
                }
            }
            if !cont || eof {
                break;
            }
        }
        self.finish_read(&opts, &line, eof, io)
    }

    fn finish_read(&mut self, opts: &ReadOpts, line: &[u8], eof: bool, io: &Io) -> Result<Ctl> {
        let text = String::from_utf8_lossy(line);
        let mut ro_err = false;
        if let Some(arr) = &opts.array {
            if self.state.is_readonly(arr) {
                self.write_err(io, &format!("read: {arr}: readonly variable"))?;
                ro_err = true;
            } else {
                let ifs = self.state.var("IFS").unwrap_or(" \t\n").to_owned();
                let fields = if ifs.is_empty() {
                    if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![text.into_owned()]
                    }
                } else {
                    split_fields(&text, &ifs, 0)
                };
                self.state.set_indexed_array(arr, fields);
            }
        } else if opts.names.is_empty() {
            if self.state.is_readonly("REPLY") {
                self.write_err(io, "read: REPLY: readonly variable")?;
                ro_err = true;
            } else {
                self.state.set_var_str("REPLY", &text);
            }
        } else if opts.names.len() == 1 && self.state.var("IFS").is_some_and(str::is_empty) {
            let name = &opts.names[0];
            if self.state.is_readonly(name) {
                self.write_err(io, &format!("read: {name}: readonly variable"))?;
                ro_err = true;
            } else {
                self.state.set_var_str(name, &text);
            }
        } else {
            let ifs = self
                .state
                .var("IFS")
                .map_or_else(|| " \t\n".to_owned(), str::to_owned);
            let fields = split_fields(&text, &ifs, opts.names.len());
            for (k, name) in opts.names.iter().enumerate() {
                let value = fields.get(k).map_or("", String::as_str);
                if self.state.is_readonly(name) {
                    self.write_err(io, &format!("read: {name}: readonly variable"))?;
                    ro_err = true;
                } else {
                    self.state.set_var_str(name, value);
                }
            }
        }
        self.state.set_last_status(i32::from(eof || ro_err));
        Ok(Ctl::Normal)
    }

    async fn read_record(
        &self,
        input: &Input,
        delim: u8,
        max_chars: Option<usize>,
    ) -> Result<(Vec<u8>, bool)> {
        match input {
            Input::Null | Input::Buf(_) => Self::read_record_sync(input, delim, max_chars),
            Input::File(f) => {
                let seekable = f.lock().ok().is_some_and(|mut g| g.is_seekable());
                if seekable {
                    return Self::read_record_sync(input, delim, max_chars);
                }
                let f = Arc::clone(f);
                let res = tokio::task::spawn_blocking(move || {
                    let mut g = f
                        .lock()
                        .map_err(|_| io::Error::other("input lock poisoned"))?;
                    g.read_record(delim, max_chars)
                })
                .await
                .map_err(|e| io::Error::other(e.to_string()))??;
                Ok(res)
            }
            Input::Inherit => {
                let res = tokio::task::spawn_blocking(move || {
                    let mut data = Vec::new();
                    let mut byte = [0u8; 1];
                    let mut stdin = io::stdin().lock();
                    if let Some(limit) = max_chars {
                        let mut count = 0usize;
                        while count < limit {
                            match stdin.read(&mut byte) {
                                Ok(0) | Err(_) => return (data, true),
                                Ok(_) => {
                                    data.push(byte[0]);
                                    if (byte[0] & 0xc0) != 0x80 {
                                        count += 1;
                                    }
                                }
                            }
                        }
                        return (data, false);
                    }
                    loop {
                        match stdin.read(&mut byte) {
                            Ok(0) | Err(_) => return (data, true),
                            Ok(_) if byte[0] == delim => return (data, false),
                            Ok(_) => data.push(byte[0]),
                        }
                    }
                })
                .await;
                Ok(res.unwrap_or((Vec::new(), true)))
            }
        }
    }

    async fn read_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let opts = match Self::parse_read_args(args) {
            Ok(o) => o,
            Err((code, msg)) => return self.emit(Output::fail(code, msg), io),
        };
        if let Some(p) = &opts.prompt {
            let _ = self.write_sink(&io.err, p.as_bytes())?;
        }
        let echo_guard =
            (opts.silent && matches!(io.input, Input::Inherit)).then(EchoGuard::suppress);
        let read_fut = async {
            let mut line = Vec::new();
            let mut eof;
            loop {
                let (chunk, end) = self.read_record(&io.input, opts.delim, opts.nchars).await?;
                eof = end;
                if opts.raw || opts.nchars.is_some() {
                    line.extend(chunk);
                    break;
                }
                let mut it = chunk.into_iter().peekable();
                let mut cont = false;
                while let Some(b) = it.next() {
                    if b == b'\\' {
                        match it.next() {
                            Some(n) => line.push(n),
                            None => cont = true,
                        }
                    } else {
                        line.push(b);
                    }
                }
                if !cont || eof {
                    break;
                }
            }
            Ok::<(Vec<u8>, bool), crate::Error>((line, eof))
        };
        let result = if let Some(dur) = opts.timeout {
            match tokio::time::timeout(dur, read_fut).await {
                Ok(res) => Some(res?),
                Err(_) => None,
            }
        } else {
            Some(read_fut.await?)
        };
        drop(echo_guard);
        let Some((line, eof)) = result else {
            self.state.set_last_status(142);
            return Ok(Ctl::Normal);
        };
        self.finish_read(&opts, &line, eof, io)
    }
}

struct ReadOpts {
    raw: bool,
    silent: bool,
    prompt: Option<String>,
    delim: u8,
    timeout: Option<Duration>,
    nchars: Option<usize>,
    array: Option<String>,
    names: Vec<String>,
}

impl Default for ReadOpts {
    fn default() -> Self {
        Self {
            raw: false,
            silent: false,
            prompt: None,
            delim: b'\n',
            timeout: None,
            nchars: None,
            array: None,
            names: Vec::new(),
        }
    }
}

struct EchoGuard {
    saved: Option<rustix::termios::Termios>,
}

impl EchoGuard {
    fn suppress() -> Self {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            return Self { saved: None };
        }
        let Ok(orig) = tcgetattr(&stdin) else {
            return Self { saved: None };
        };
        let mut muted = orig.clone();
        muted.local_modes.remove(LocalModes::ECHO);
        if tcsetattr(&stdin, OptionalActions::Now, &muted).is_err() {
            return Self { saved: None };
        }
        Self { saved: Some(orig) }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.saved {
            let _ = rustix::termios::tcsetattr(
                io::stdin(),
                rustix::termios::OptionalActions::Now,
                orig,
            );
        }
    }
}

fn apply_exec_io(io_cfg: &Io) -> io::Result<()> {
    use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};
    let orig_out = rustix::io::dup(io::stdout())?;
    let orig_err = rustix::io::dup(io::stderr())?;
    match &io_cfg.input {
        Input::Inherit | Input::Buf(_) => {}
        Input::Null => {
            let devnull = std::fs::File::open("/dev/null")?;
            dup2_stdin(&devnull)?;
        }
        Input::File(f) => {
            let file = f
                .lock()
                .map_err(|_| io::Error::other("input lock poisoned"))?
                .rewind_and_clone()?;
            dup2_stdin(&file)?;
        }
    }
    match &io_cfg.out {
        Sink::Stdout | Sink::Buf(_) => {}
        Sink::Stderr => dup2_stdout(&orig_err)?,
        Sink::Null => {
            let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
            dup2_stdout(&devnull)?;
        }
        Sink::File(f) => dup2_stdout(f.as_ref())?,
    }
    match &io_cfg.err {
        Sink::Stderr | Sink::Buf(_) => {}
        Sink::Stdout => dup2_stderr(&orig_out)?,
        Sink::Null => {
            let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
            dup2_stderr(&devnull)?;
        }
        Sink::File(f) => dup2_stderr(f.as_ref())?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn process_substitution_reclaims_temps_after_each_command() -> crate::Result<()> {
        let mut state = ShellState::new(
            PathBuf::from("/tmp"),
            [("PATH".to_owned(), "/bin:/usr/bin".to_owned())],
        );
        let mut jobs = JobTable::default();
        let src = "for i in 1 2 3 4 5; do cat <(echo $i) >/dev/null; done";
        let list = parser::parse_program(src, state.aliases())?;
        let mut ctx = Ctx::new(&mut state, &mut jobs, src.to_owned());
        let ctl = ctx.run_list(&list, &Io::default()).await?;
        assert_eq!(ctl, Ctl::Normal);
        assert!(
            ctx.temps.is_empty(),
            "leaked {} temp files",
            ctx.temps.len()
        );
        assert!(
            ctx.proc_fds.is_empty(),
            "leaked {} proc subst fds",
            ctx.proc_fds.len()
        );
        assert!(
            ctx.proc_tasks.is_empty(),
            "leaked {} proc subst tasks",
            ctx.proc_tasks.len()
        );
        Ok(())
    }
}
