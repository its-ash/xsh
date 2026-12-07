//! Execution of syntax trees: lists, pipelines, compound commands,
//! functions, built-ins, external processes, and redirection.

use std::borrow::Cow;
use std::future::Future;
use std::io::{self, ErrorKind, IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command as Proc};
use tokio::task::JoinHandle;

use crate::ast::{
    AndOr, CaseEnd, Command, Compound, Connector, List, Param, ParamOp, Pipe, Redir, RedirOp, Seg,
    Simple,
};
use crate::builtins::{self, Output};
use crate::expand::{Exp, split_fields};
use crate::jobs::JobTable;
use crate::state::ShellState;
use crate::test::{self, Tok};
use crate::{Result, arith, glob, parser};

const ARITH_CACHE_CAP: usize = 32;

const TEE_KEEP: usize = 32 * 1024;
/// How long to wait for a tee to drain after its command has exited. A
/// helper the command left running (an SSH control master, a credential
/// daemon) can hold the output open; the shell must not wait for it.
const TEE_GRACE: std::time::Duration = std::time::Duration::from_millis(300);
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

    fn read_record(&mut self, delim: u8) -> io::Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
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
}

/// Where a command reads standard input from.
#[derive(Debug, Clone)]
pub(crate) enum Input {
    Inherit,
    Null,
    File(Arc<Mutex<FileInput>>),
    Buf(Arc<Mutex<InBuf>>),
    Pipe(Arc<Mutex<Option<ChildStdout>>>),
}

impl Input {
    pub(crate) fn file(file: Arc<std::fs::File>) -> Self {
        Self::File(Arc::new(Mutex::new(FileInput::new(file))))
    }
}

/// The output end of a pipeline stage.
#[derive(Debug, Default)]
pub(crate) struct Slot {
    child: Option<ChildStdout>,
    buf: Arc<Mutex<Vec<u8>>>,
}

/// Where a command writes an output stream.
#[derive(Debug, Clone)]
pub(crate) enum Sink {
    Stdout,
    Stderr,
    Null,
    File(Arc<std::fs::File>),
    Buf(Arc<Mutex<Vec<u8>>>),
    Pipe(Arc<Mutex<Slot>>),
}

/// Standard streams of a command.
#[derive(Debug, Clone)]
pub(crate) struct Io {
    pub(crate) input: Input,
    pub(crate) out: Sink,
    pub(crate) err: Sink,
}

impl Default for Io {
    fn default() -> Self {
        Self {
            input: Input::Inherit,
            out: Sink::Stdout,
            err: Sink::Stderr,
        }
    }
}

fn buf_input(data: Vec<u8>) -> Input {
    Input::Buf(Arc::new(Mutex::new(InBuf { data, pos: 0 })))
}

enum Reader {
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
    SlotChild(Arc<Mutex<Slot>>),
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
    use rustix::io::{FdFlags, fcntl_setfd, ioctl_fionbio};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{
        OptionalActions, OutputModes, tcgetattr, tcgetwinsize, tcsetattr, tcsetwinsize,
    };
    let stderr = io::stderr();
    if !stderr.is_terminal() {
        return None;
    }
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).ok()?;
    // Close-on-exec, so no other child keeps the terminal open. (The
    // command still gets the child end: spawning duplicates it to fd 2.)
    fcntl_setfd(&master, FdFlags::CLOEXEC).ok()?;
    ioctl_fionbio(&master, true).ok()?;
    grantpt(&master).ok()?;
    unlockpt(&master).ok()?;
    let name = ptsname(&master, Vec::new()).ok()?;
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let slave = open(name.as_c_str(), flags, Mode::empty()).ok()?;
    // Pass bytes through unchanged (no "\n" to "\r\n" translation).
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

fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    if !bytes.ends_with(b"\n") {
        out.flush()?;
    }
    Ok(())
}

fn write_stderr(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut err = io::stderr().lock();
    err.write_all(bytes)?;
    if !bytes.ends_with(b"\n") {
        err.flush()?;
    }
    Ok(())
}

async fn drain(input: &Input) -> Input {
    if let Input::Pipe(p) = input {
        let taken = p.lock().ok().and_then(|mut g| g.take());
        let mut data = Vec::new();
        if let Some(mut out) = taken {
            let _ = out.read_to_end(&mut data).await;
        }
        return buf_input(data);
    }
    input.clone()
}

fn take_slot(slot: &Arc<Mutex<Slot>>) -> Input {
    let Ok(mut g) = slot.lock() else {
        return Input::Null;
    };
    if let Some(child) = g.child.take() {
        return Input::Pipe(Arc::new(Mutex::new(Some(child))));
    }
    let data = g
        .buf
        .lock()
        .map(|mut b| std::mem::take(&mut *b))
        .unwrap_or_default();
    buf_input(data)
}

/// Runs commands against shell state.
pub(crate) struct Ctx<'a> {
    pub(crate) state: &'a mut ShellState,
    pub(crate) jobs: &'a mut JobTable,
    pub(crate) text: String,
    pub(crate) temps: Vec<tempfile::NamedTempFile>,
    pub(crate) after: Vec<(List, PathBuf)>,
    pub(crate) top: bool,
    cond: u32,
    loops: u32,
    funcs: u32,
    sources: u32,
    depth: u32,
    background: bool,
    subst_status: Option<i32>,
    arith_cache: Vec<(String, arith::Expr)>,
}

impl<'a> Ctx<'a> {
    pub(crate) fn new(state: &'a mut ShellState, jobs: &'a mut JobTable, text: String) -> Self {
        Self {
            state,
            jobs,
            text,
            temps: Vec::new(),
            after: Vec::new(),
            top: true,
            cond: 0,
            loops: 0,
            funcs: 0,
            sources: 0,
            depth: 0,
            background: false,
            subst_status: None,
            arith_cache: Vec::new(),
        }
    }

    fn sub<'b>(&'b mut self, state: &'b mut ShellState) -> Ctx<'b> {
        Ctx {
            state,
            jobs: &mut *self.jobs,
            text: self.text.clone(),
            temps: Vec::new(),
            after: Vec::new(),
            top: false,
            cond: 0,
            loops: 0,
            funcs: self.funcs,
            sources: self.sources,
            depth: self.depth + 1,
            background: false,
            subst_status: None,
            arith_cache: Vec::new(),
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

    /// Writes to a sink, recording terminal output for the logs.
    pub(crate) fn write_sink(&mut self, sink: &Sink, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        match sink {
            Sink::Stdout => {
                write_stdout(bytes)?;
                self.state.push_stdout(bytes);
            }
            Sink::Stderr => {
                self.state.push_stderr(bytes);
                write_stderr(bytes)?;
            }
            Sink::Null => {}
            Sink::File(f) => {
                let mut w: &std::fs::File = f;
                match w.write_all(bytes) {
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
                    other => other?,
                }
            }
            Sink::Buf(b) => {
                if let Ok(mut g) = b.lock() {
                    g.extend_from_slice(bytes);
                }
            }
            Sink::Pipe(slot) => {
                let buf = slot.lock().map(|g| Arc::clone(&g.buf));
                if let Ok(buf) = buf {
                    if let Ok(mut g) = buf.lock() {
                        g.extend_from_slice(bytes);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn write_err(&mut self, io: &Io, msg: &str) -> Result<()> {
        let mut text = msg.to_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.write_sink(&io.err, text.as_bytes())
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "each builtin result is used once"
    )]
    fn emit(&mut self, out: Output, io: &Io) -> Result<Ctl> {
        self.write_sink(&io.out, out.stdout.as_bytes())?;
        self.write_sink(&io.err, out.stderr.as_bytes())?;
        self.state.set_last_status(out.status);
        Ok(out.exit.map_or(Ctl::Normal, Ctl::Exit))
    }

    fn abort(&mut self, io: &Io, msg: &str) -> Result<SimpleRes> {
        self.write_err(io, msg)?;
        self.state.set_last_status(1);
        Ok(SimpleRes::Done(Ctl::Abort))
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
                let ctl = if item.background {
                    self.background_item(&item.and_or, io).await?
                } else if let Some(res) = self.try_run_and_or_sync(&item.and_or, io) {
                    res?
                } else {
                    self.run_and_or(&item.and_or, io).await?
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
    /// `Err(idx)` with the first item index that requires async execution.
    fn try_run_list_sync(
        &mut self,
        list: &List,
        io: &Io,
    ) -> std::result::Result<Result<Ctl>, usize> {
        for (i, item) in list.0.iter().enumerate() {
            if item.background {
                return Err(i);
            }
            if self.top {
                self.state.begin_capture(&self.text);
            }
            let Some(res) = self.try_run_and_or_sync(&item.and_or, io) else {
                return Err(i);
            };
            match res {
                Ok(Ctl::Normal) => {}
                other => return Ok(other),
            }
        }
        Ok(Ok(Ctl::Normal))
    }

    async fn run_list_fast(&mut self, list: &List, io: &Io) -> Result<Ctl> {
        match self.try_run_list_sync(list, io) {
            Ok(res) => res,
            Err(idx) => self.run_list_from(list, idx, io).await,
        }
    }

    fn try_run_and_or_sync(&mut self, ao: &AndOr, io: &Io) -> Option<Result<Ctl>> {
        if !ao.rest.is_empty() || ao.first.commands.len() != 1 {
            return None;
        }
        let negated = ao.first.negated;
        if !negated && self.cond == 0 && self.state.trap("ERR").is_some() {
            return None;
        }
        if negated {
            self.cond += 1;
        }
        let res = self.try_run_command_sync(&ao.first.commands[0], io);
        if negated {
            self.cond -= 1;
        }
        let ctl = match res? {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        if negated && ctl == Ctl::Normal {
            let s = self.state.last_status();
            self.state.set_last_status(i32::from(s == 0));
            return Some(Ok(Ctl::Normal));
        }
        if ctl == Ctl::Normal
            && !negated
            && self.cond == 0
            && self.state.last_status() != 0
            && self.state.options().errexit
        {
            return Some(Ok(Ctl::Exit(self.state.last_status())));
        }
        Some(Ok(ctl))
    }

    fn try_run_command_sync(&mut self, cmd: &Command, io: &Io) -> Option<Result<Ctl>> {
        if !self.after.is_empty() {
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

    fn try_single_assign_sync(&mut self, s: &Simple, io: &Io) -> Option<Result<Ctl>> {
        let a = &s.assigns[0];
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
        if self.state.options().xtrace {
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
        if cmd_name == "read" && !matches!(io.input, Input::File(_) | Input::Buf(_) | Input::Null) {
            return None;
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
            test::eval(&toks, true, state.cwd(), state.options(), &|n| {
                state.var(n).is_some()
            })
        };
        match res {
            Ok(v) => self.state.set_last_status(i32::from(!v)),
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
        Box::pin(async move {
            let n = ao.rest.len();
            let mut ctl = self.run_pipe_in(&ao.first, io, n > 0).await?;
            let mut eligible = n == 0 && !ao.first.negated;
            for (i, (conn, pipe)) in ao.rest.iter().enumerate() {
                if ctl != Ctl::Normal {
                    return Ok(ctl);
                }
                let ok = self.state.last_status() == 0;
                if (*conn == Connector::And) != ok {
                    eligible = false;
                    continue;
                }
                let last = i + 1 == n;
                ctl = self.run_pipe_in(pipe, io, !last).await?;
                eligible = last && !pipe.negated;
            }
            if ctl == Ctl::Normal && eligible && self.cond == 0 && self.state.last_status() != 0 {
                let status = self.state.last_status();
                if let Some(cmd) = self.state.trap("ERR").map(str::to_owned) {
                    if !cmd.is_empty() {
                        let trap_ctl = self.run_text(&cmd, io).await?;
                        if trap_ctl == Ctl::Abort {
                            return Ok(Ctl::Abort);
                        }
                        self.state.set_last_status(status);
                    }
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
            if let (false, [cmd]) = (background, pipe.commands.as_slice()) {
                return self.run_command(cmd, io).await;
            }
            let n = pipe.commands.len();
            let mut input = if background && matches!(io.input, Input::Inherit) {
                Input::Null
            } else {
                io.input.clone()
            };
            let temp_mark = self.temps.len();
            let mut procs: Vec<(usize, Spawned)> = Vec::new();
            let mut statuses = vec![0; n];
            let saved_bg = self.background;
            self.background = background;
            for (i, cmd) in pipe.commands.iter().enumerate() {
                let last = i + 1 == n;
                let slot = (!last).then(|| Arc::new(Mutex::new(Slot::default())));
                let out = slot.clone().map_or_else(|| io.out.clone(), Sink::Pipe);
                let stage = Io {
                    input: input.clone(),
                    out,
                    err: io.err.clone(),
                };
                let res = match cmd {
                    Command::Simple(s) if i > 0 && s.is_pipe_filter() => {
                        self.exec_pipe_filter(s, &stage).await
                    }
                    Command::Simple(s) => self.exec_simple(s, &stage).await,
                    other => {
                        let stage = self.for_compound(&stage).await;
                        self.run_command(other, &stage).await.map(SimpleRes::Done)
                    }
                };
                match res {
                    Ok(SimpleRes::Spawned(sp)) => {
                        let piped = slot
                            .as_ref()
                            .and_then(|s| s.lock().ok().map(|g| g.child.is_some()))
                            .unwrap_or(true);
                        if piped || background {
                            procs.push((i, sp));
                        } else {
                            let code = self.finish(sp).await?;
                            if let Some(s) = statuses.get_mut(i) {
                                *s = code;
                            }
                        }
                    }
                    Ok(SimpleRes::Done(_)) => {
                        if let Some(s) = statuses.get_mut(i) {
                            *s = self.state.last_status();
                        }
                    }
                    Err(e) => {
                        self.background = saved_bg;
                        for (_, mut sp) in procs {
                            for r in &sp.readers {
                                r.abort();
                            }
                            let _ = sp.child.start_kill();
                            let _ = sp.child.wait().await;
                        }
                        if !background {
                            self.temps.truncate(temp_mark);
                        }
                        return Err(e);
                    }
                }
                if let Some(slot) = slot {
                    input = take_slot(&slot);
                }
            }
            self.background = saved_bg;
            if background {
                let children: Vec<Child> = procs
                    .into_iter()
                    .map(|(_, sp)| {
                        for r in &sp.readers {
                            r.abort();
                        }
                        sp.child
                    })
                    .collect();
                if !children.is_empty() {
                    let (id, pids) = self.jobs.add(&self.text, children);
                    self.state.set_last_bg(pids.last().copied());
                    if self.state.interactive() {
                        let pid = pids.last().map_or_else(String::new, u32::to_string);
                        self.write_sink(&Sink::Stderr, format!("[{id}] {pid}\n").as_bytes())?;
                    }
                }
                self.state.set_last_status(0);
                return Ok(Ctl::Normal);
            }
            let fg = self.state.foreground();
            fg.clear_stop();
            self.jobs.end_stop_group();
            fg.set(procs.iter().filter_map(|(_, sp)| sp.child.id()).collect());
            for (i, sp) in procs {
                let code = self.finish(sp).await;
                let code = match code {
                    Ok(c) => c,
                    Err(e) => {
                        fg.set(Vec::new());
                        self.temps.truncate(temp_mark);
                        return Err(e);
                    }
                };
                if let Some(s) = statuses.get_mut(i) {
                    *s = code;
                }
            }
            fg.set(Vec::new());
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
            let after_res = if self.after.is_empty() {
                Ok(())
            } else {
                self.run_after().await
            };
            self.temps.truncate(temp_mark);
            after_res?;
            Ok(Ctl::Normal)
        })
    }

    /// Streams for a compound command or function inside a pipeline: input
    /// read into memory, and output collected for the next stage.
    async fn for_compound(&self, io: &Io) -> Io {
        let to_buf = |s: &Sink| match s {
            Sink::Pipe(slot) => slot
                .lock()
                .map_or(Sink::Null, |g| Sink::Buf(Arc::clone(&g.buf))),
            other => other.clone(),
        };
        Io {
            input: drain(&io.input).await,
            out: to_buf(&io.out),
            err: to_buf(&io.err),
        }
    }

    fn background_item<'s>(&'s mut self, ao: &'s AndOr, io: &'s Io) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let simple = ao.rest.is_empty()
                && !ao.first.negated
                && ao
                    .first
                    .commands
                    .iter()
                    .all(|c| matches!(c, Command::Simple(_)));
            if simple {
                return self.run_pipe(&ao.first, io, true).await;
            }
            let mut st = self.state.clone();
            st.reset_foreground();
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
                self.write_sink(&Sink::Stderr, format!("[{id}]\n").as_bytes())?;
            }
            self.state.set_last_status(0);
            Ok(Ctl::Normal)
        })
    }

    pub(crate) fn run_command<'s>(&'s mut self, cmd: &'s Command, io: &'s Io) -> BoxFut<'s, Ctl> {
        Box::pin(async move {
            let temp_mark = self.temps.len();
            let res: Result<Ctl> = async {
                let ctl = match cmd {
                    Command::Simple(s) => match self.exec_simple(s, io).await? {
                        SimpleRes::Done(c) => c,
                        SimpleRes::Spawned(sp) => {
                            let fg = self.state.foreground();
                            fg.clear_stop();
                            self.jobs.end_stop_group();
                            fg.set(sp.child.id().into_iter().collect());
                            let code = self.finish(sp).await;
                            fg.set(Vec::new());
                            self.state.set_last_status(code?);
                            Ctl::Normal
                        }
                    },
                    Command::Compound(c, redirs) => {
                        if redirs.is_empty() {
                            self.run_compound(c, io).await?
                        } else {
                            match self.open_redirs(redirs, io).await? {
                                Ok(io2) => self.run_compound(c, &io2).await?,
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
                if !self.after.is_empty() {
                    self.run_after().await?;
                }
                Ok(ctl)
            }
            .await;
            self.temps.truncate(temp_mark);
            res
        })
    }

    async fn run_after(&mut self) -> Result<()> {
        let pending = std::mem::take(&mut self.after);
        for (body, path) in pending {
            let file = match std::fs::File::open(&path) {
                Ok(f) => Arc::new(f),
                Err(_) => continue,
            };
            let io = Io {
                input: Input::file(file),
                ..Io::default()
            };
            let status = self.state.last_status();
            self.subshell(&body, &io).await?;
            self.state.set_last_status(status);
        }
        Ok(())
    }

    /// Waits for a spawned process. In the foreground, `Ctrl-Z` ends the
    /// wait: the process is kept as a stopped job and the status is 148.
    async fn finish(&mut self, sp: Spawned) -> Result<i32> {
        let Spawned { mut child, readers } = sp;
        let fg = self.state.foreground();
        let waited = if self.background || fg.pids().is_empty() {
            Some(child.wait().await?)
        } else if fg.is_stopped() {
            None
        } else {
            tokio::select! {
                s = child.wait() => Some(s?),
                () = fg.stopped() => None,
            }
        };
        let Some(status) = waited else {
            for r in &readers {
                r.abort();
            }
            let (id, new) = self.jobs.add_stopped(&self.text, child);
            if new {
                let msg = format!("\n[{id}]+  Stopped    {}\n", self.text);
                self.write_sink(&Sink::Stderr, msg.as_bytes())?;
            }
            return Ok(148);
        };
        let code = exit_code(status);
        for r in readers {
            match r {
                Reader::OutTee(mut h) => match tokio::time::timeout(TEE_GRACE, &mut h).await {
                    Ok(Ok(b)) => self.state.push_stdout(&b),
                    Ok(Err(_)) => {}
                    Err(_) => h.abort(),
                },
                Reader::ErrTee(mut h) => match tokio::time::timeout(TEE_GRACE, &mut h).await {
                    Ok(Ok(b)) => self.state.push_stderr(&b),
                    Ok(Err(_)) => {}
                    Err(_) => h.abort(),
                },
                Reader::Fill(h) => {
                    let _ = h.await;
                }
            }
        }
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
            // Fast path for a single bare assignment with no redirections or xtrace.
            if s.words.is_empty()
                && s.redirects.is_empty()
                && s.assigns.len() == 1
                && !self.state.options().xtrace
            {
                let a = &s.assigns[0];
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
                                        return self
                                            .abort(io, &format!("xsh: {name}: unbound variable"));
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
            let mut argv = Vec::with_capacity(s.words.len());
            for w in &s.words {
                if let Err(msg) = self.expand_fields_into(w, &mut argv).await? {
                    return self.abort(io, &msg);
                }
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
            if argv.is_empty() {
                for (k, v) in assigns {
                    self.state.set_var(k, v);
                }
                let status = self.subst_status.unwrap_or(0);
                self.state.set_last_status(status);
                return Ok(SimpleRes::Done(Ctl::Normal));
            }
            if !self.state.functions().is_empty()
                && let Some(body) = self.state.functions().get(&argv[0]).cloned()
            {
                let args = argv.split_off(1);
                let saved = (!assigns.is_empty()).then(|| self.apply_temp(&assigns));
                let io3 = self.for_compound(io2).await;
                let ctl = self.call_function(&body, args, &io3).await;
                if let Some(saved) = saved {
                    self.restore_temp(saved);
                }
                return Ok(SimpleRes::Done(ctl?));
            }
            let (name, args) = (&argv[0], &argv[1..]);
            if builtins::is_builtin(name) {
                let saved = (!assigns.is_empty()).then(|| self.apply_temp(&assigns));
                let ctl = self.run_builtin(name, args, io2).await;
                if let Some(saved) = saved {
                    self.restore_temp(saved);
                }
                return Ok(SimpleRes::Done(ctl?));
            }
            if args.is_empty()
                && assigns.is_empty()
                && self.state.options().autocd
                && builtins::find_programs(name, self.state).is_empty()
                && self.state.resolve(name).is_dir()
            {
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

    fn plan(&self, sink: &Sink, is_err: bool, same_pipe: bool) -> Result<(Stdio, Plan)> {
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
            Sink::Pipe(slot) => {
                let (empty, buf) = slot.lock().map_or((false, Arc::default()), |g| {
                    let empty = g.child.is_none() && g.buf.lock().is_ok_and(|b| b.is_empty());
                    (empty, Arc::clone(&g.buf))
                });
                if !is_err && !same_pipe && empty {
                    (Stdio::piped(), Plan::SlotChild(Arc::clone(slot)))
                } else {
                    (Stdio::piped(), Plan::Fill(buf))
                }
            }
        })
    }

    fn spawn(
        &mut self,
        name: &str,
        args: &[String],
        assigns: &[(String, String)],
        io: &Io,
    ) -> Result<std::result::Result<Spawned, i32>> {
        let mut command = Proc::new(name);
        command
            .args(args)
            .env_clear()
            .envs(self.state.env_vars())
            .envs(assigns.iter().map(|(k, v)| (k, v)))
            .current_dir(self.state.cwd());
        if self.background {
            command.process_group(0);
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
            Input::Pipe(p) => match p.lock().ok().and_then(|mut g| g.take()) {
                Some(out) => out.try_into()?,
                None => Stdio::null(),
            },
        };
        let same_pipe =
            matches!((&io.out, &io.err), (Sink::Pipe(a), Sink::Pipe(b)) if Arc::ptr_eq(a, b));
        let (stdout, out_plan) = self.plan(&io.out, false, same_pipe)?;
        let (stderr, err_plan) = self.plan(&io.err, true, same_pipe)?;
        command.stdin(stdin).stdout(stdout).stderr(stderr);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                let (status, msg) = match e.kind() {
                    ErrorKind::NotFound => (127, format!("xsh: command not found: {name}")),
                    ErrorKind::PermissionDenied => (126, format!("xsh: permission denied: {name}")),
                    _ => (126, format!("xsh: {name}: {e}")),
                };
                self.write_err(io, &msg)?;
                return Ok(Err(status));
            }
        };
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
            Plan::SlotChild(slot) => {
                if let Ok(mut g) = slot.lock() {
                    g.child = child.stdout.take();
                }
            }
            Plan::ErrPty(f) => readers.push(Reader::ErrTee(tee(f, false))),
        }
        match err_plan {
            Plan::Direct | Plan::SlotChild(_) => {}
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
        self.state.push_frame();
        let res = match &**body {
            Command::Compound(Compound::Group(list), redirs) if redirs.is_empty() => {
                self.run_list_fast(list, io).await
            }
            _ => self.run_command(body, io).await,
        };
        self.state.pop_frame();
        self.state.replace_positional(old);
        self.loops = loops;
        self.funcs -= 1;
        self.depth -= 1;
        Ok(match res? {
            Ctl::Return | Ctl::Break(_) | Ctl::Continue(_) => Ctl::Normal,
            other => other,
        })
    }

    /// Runs `list` in a copy of the state; returns its status.
    pub(crate) async fn subshell(&mut self, list: &List, io: &Io) -> Result<i32> {
        let mut st = self.state.subshell_clone();
        let res = {
            let mut sub = self.sub(&mut st);
            sub.run_list(list, io).await
        };
        self.state.adopt_logs(&mut st);
        let ctl = res?;
        let status = match ctl {
            Ctl::Exit(c) => c,
            _ => st.last_status(),
        };
        self.state.set_last_status(status);
        Ok(status)
    }

    /// Runs `list` in a subshell and returns its output without trailing
    /// newlines.
    pub(crate) async fn capture(&mut self, list: &List) -> Result<String> {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let io = Io {
            out: Sink::Buf(Arc::clone(&buf)),
            ..Io::default()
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
                Compound::For { var, items, body } => {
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
                                if glob::matches(&pat, &subject) {
                                    hit = true;
                                    break;
                                }
                            }
                        }
                        if !hit {
                            continue;
                        }
                        let ctl = self.run_list(&arm.body, io).await?;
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
        Ok(Ctl::Normal)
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
            test::eval(&toks, true, state.cwd(), state.options(), &|n| {
                state.var(n).is_some()
            })
        };
        match res {
            Ok(v) => self.state.set_last_status(i32::from(!v)),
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
            if fd != 0 {
                return Err(format!("xsh: {fd}: input redirection only works on 0"));
            }
            io.input = match &r.op {
                RedirOp::HereDoc(_) => buf_input(target.into_bytes()),
                RedirOp::HereString(_) => buf_input(format!("{target}\n").into_bytes()),
                RedirOp::DupIn(_) => match target.as_str() {
                    "-" => Input::Null,
                    "0" => io.input.clone(),
                    _ => return Err(format!("xsh: {target}: bad file descriptor")),
                },
                RedirOp::ReadWrite(_) => {
                    Input::file(self.open_file(&target, true, true, false, false)?)
                }
                _ => Input::file(self.open_file(&target, true, false, false, false)?),
            };
            return Ok(());
        }
        let sink = match &r.op {
            RedirOp::Out { clobber, .. } => {
                if self.state.options().noclobber
                    && !clobber
                    && self.state.resolve(&target).is_file()
                {
                    return Err(format!("xsh: {target}: cannot overwrite existing file"));
                }
                Sink::File(self.open_file(&target, false, true, false, true)?)
            }
            RedirOp::Append(_) => Sink::File(self.open_file(&target, false, true, true, false)?),
            RedirOp::Both { append, .. } => {
                let f = self.open_file(&target, false, true, *append, !append)?;
                io.out = Sink::File(Arc::clone(&f));
                io.err = Sink::File(f);
                return Ok(());
            }
            RedirOp::DupOut(_) => match target.as_str() {
                "-" => Sink::Null,
                "1" => io.out.clone(),
                "2" => io.err.clone(),
                t if r.fd.is_none() && !t.bytes().all(|b| b.is_ascii_digit()) => {
                    let f = self.open_file(t, false, true, false, true)?;
                    io.out = Sink::File(Arc::clone(&f));
                    io.err = Sink::File(f);
                    return Ok(());
                }
                t => return Err(format!("xsh: {t}: bad file descriptor")),
            },
            _ => return Ok(()),
        };
        match fd {
            1 => io.out = sink,
            2 => io.err = sink,
            _ => {
                return Err(format!(
                    "xsh: {fd}: only file descriptors 0, 1, and 2 can be redirected"
                ));
            }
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
        let mut out = Output::default();
        if self.funcs == 0 {
            out.error(1, "local: can only be used in a function");
            return self.emit(out, io);
        }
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

    /// Runs a script one complete command at a time, so aliases defined on
    /// one line apply to the next.
    pub(crate) async fn run_script(&mut self, text: &str, io: &Io) -> Result<Ctl> {
        let mut buf = String::new();
        self.state.set_last_status(0);
        for line in text.lines() {
            buf.push_str(line);
            buf.push('\n');
            match parser::parse_program(&buf, self.state.aliases()) {
                Ok(list) => {
                    buf.clear();
                    let ctl = self.run_list(&list, io).await?;
                    if ctl != Ctl::Normal && ctl != Ctl::Abort {
                        return Ok(ctl);
                    }
                }
                Err(crate::Error::Incomplete) => {}
                Err(e) => {
                    buf.clear();
                    self.write_err(io, &format!("xsh: {e}"))?;
                    self.state.set_last_status(2);
                }
            }
        }
        if !buf.trim().is_empty() {
            self.write_err(io, "xsh: syntax error: unexpected end of file")?;
            self.state.set_last_status(2);
        }
        Ok(Ctl::Normal)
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
        let err = std::process::Command::new(prog)
            .args(rest)
            .env_clear()
            .envs(self.state.env_vars())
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
                } else if let Some(p) = builtins::find_programs(name, self.state).first() {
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
                let code = self.finish(sp).await?;
                self.state.set_last_status(code);
            }
            Err(status) => self.state.set_last_status(status),
        }
        Ok(Ctl::Normal)
    }

    fn read_record_sync(input: &Input, delim: u8) -> Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        match input {
            Input::Buf(b) => {
                let Ok(mut g) = b.lock() else {
                    return Ok((out, true));
                };
                let rest = g.data.get(g.pos..).unwrap_or_default();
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
                Ok(g.read_record(delim)?)
            }
            Input::Null | Input::Inherit | Input::Pipe(_) => Ok((out, true)),
        }
    }

    fn read_builtin_sync(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let (mut raw, mut prompt, mut delim) = (false, None, b'\n');
        let mut names: Vec<&str> = Vec::new();
        let mut i = 0;
        while let Some(a) = args.get(i) {
            i += 1;
            if !names.is_empty() || !a.starts_with('-') || a == "-" {
                names.push(a.as_str());
                continue;
            }
            if a == "--" {
                names.extend(args.get(i..).unwrap_or_default().iter().map(String::as_str));
                break;
            }
            let flags: Vec<char> = a.chars().skip(1).collect();
            for (k, c) in flags.iter().enumerate() {
                match c {
                    'r' => raw = true,
                    's' => {}
                    'p' | 'd' => {
                        let tail: String = flags.get(k + 1..).unwrap_or_default().iter().collect();
                        let value = if tail.is_empty() {
                            i += 1;
                            args.get(i - 1).cloned().unwrap_or_default()
                        } else {
                            tail
                        };
                        if *c == 'p' {
                            prompt = Some(value);
                        } else {
                            delim = value.bytes().next().unwrap_or(0);
                        }
                        break;
                    }
                    _ => {
                        let out = Output::fail(2, format!("read: -{c}: invalid option"));
                        return self.emit(out, io);
                    }
                }
            }
        }
        if let Some(bad) = names.iter().find(|n| !parser::is_var_name(n)) {
            let out = Output::fail(1, format!("read: `{bad}': not a valid identifier"));
            return self.emit(out, io);
        }
        if let Some(p) = prompt {
            self.write_sink(&io.err, p.as_bytes())?;
        }
        let mut line = Vec::new();
        let mut eof;
        loop {
            let (chunk, end) = Self::read_record_sync(&io.input, delim)?;
            eof = end;
            if raw {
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
        self.finish_read(&names, &line, eof, io)
    }

    fn finish_read(&mut self, names: &[&str], line: &[u8], eof: bool, io: &Io) -> Result<Ctl> {
        let text = String::from_utf8_lossy(line);
        let no_data = eof && text.is_empty();
        let mut ro_err = false;
        if names.is_empty() {
            if self.state.is_readonly("REPLY") {
                self.write_err(io, "read: REPLY: readonly variable")?;
                ro_err = true;
            } else {
                self.state.set_var_str("REPLY", &text);
            }
        } else if names.len() == 1 && self.state.var("IFS").is_some_and(str::is_empty) {
            let name = names[0];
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
            let fields = split_fields(&text, &ifs, names.len());
            for (k, name) in names.iter().enumerate() {
                let value = fields.get(k).map_or("", String::as_str);
                if self.state.is_readonly(name) {
                    self.write_err(io, &format!("read: {name}: readonly variable"))?;
                    ro_err = true;
                } else {
                    self.state.set_var_str(name, value);
                }
            }
        }
        self.state.set_last_status(i32::from(no_data || ro_err));
        Ok(Ctl::Normal)
    }

    async fn read_record(&self, input: &Input, delim: u8) -> Result<(Vec<u8>, bool)> {
        match input {
            Input::Null | Input::Buf(_) | Input::File(_) => Self::read_record_sync(input, delim),
            Input::Inherit => {
                let res = tokio::task::spawn_blocking(move || {
                    let mut data = Vec::new();
                    let mut byte = [0u8; 1];
                    let mut stdin = io::stdin().lock();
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
            Input::Pipe(_) => {
                let drained = drain(input).await;
                return Box::pin(self.read_record(&drained, delim)).await;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn read_builtin(&mut self, args: &[String], io: &Io) -> Result<Ctl> {
        let (mut raw, mut silent, mut prompt, mut delim) = (false, false, None, b'\n');
        let mut names = Vec::new();
        let mut i = 0;
        while let Some(a) = args.get(i) {
            i += 1;
            if !names.is_empty() || !a.starts_with('-') || a == "-" {
                names.push(a.clone());
                continue;
            }
            if a == "--" {
                names.extend(args.get(i..).unwrap_or_default().iter().cloned());
                break;
            }
            let flags: Vec<char> = a.chars().skip(1).collect();
            for (k, c) in flags.iter().enumerate() {
                match c {
                    'r' => raw = true,
                    's' => silent = true,
                    'p' | 'd' => {
                        let tail: String = flags.get(k + 1..).unwrap_or_default().iter().collect();
                        let value = if tail.is_empty() {
                            i += 1;
                            args.get(i - 1).cloned().unwrap_or_default()
                        } else {
                            tail
                        };
                        if *c == 'p' {
                            prompt = Some(value);
                        } else {
                            delim = value.bytes().next().unwrap_or(0);
                        }
                        break;
                    }
                    _ => {
                        let out = Output::fail(2, format!("read: -{c}: invalid option"));
                        return self.emit(out, io);
                    }
                }
            }
        }
        if let Some(bad) = names.iter().find(|n| !parser::is_var_name(n)) {
            let out = Output::fail(1, format!("read: `{bad}': not a valid identifier"));
            return self.emit(out, io);
        }
        if let Some(p) = prompt {
            self.write_sink(&io.err, p.as_bytes())?;
        }
        let input = drain(&io.input).await;
        let echo_guard = (silent && matches!(input, Input::Inherit)).then(EchoGuard::suppress);
        let mut line = Vec::new();
        let mut eof;
        loop {
            let (chunk, end) = self.read_record(&input, delim).await?;
            eof = end;
            if raw {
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
        drop(echo_guard);
        let text = String::from_utf8_lossy(&line).into_owned();
        let no_data = eof && text.is_empty();
        let mut ro_err = false;
        if names.is_empty() {
            if self.state.is_readonly("REPLY") {
                self.write_err(io, "read: REPLY: readonly variable")?;
                ro_err = true;
            } else {
                self.state.set_var("REPLY", text);
            }
        } else if names.len() == 1 && self.state.var("IFS").is_some_and(str::is_empty) {
            let name = &names[0];
            if self.state.is_readonly(name) {
                self.write_err(io, &format!("read: {name}: readonly variable"))?;
                ro_err = true;
            } else {
                self.state.set_var_str(name, &text);
            }
        } else {
            let ifs = self.state.var("IFS").unwrap_or(" \t\n").to_owned();
            let fields = split_fields(&text, &ifs, names.len());
            for (k, name) in names.iter().enumerate() {
                if self.state.is_readonly(name) {
                    self.write_err(io, &format!("read: {name}: readonly variable"))?;
                    ro_err = true;
                } else {
                    self.state
                        .set_var_str(name, fields.get(k).map_or("", String::as_str));
                }
            }
        }
        self.state
            .set_last_status(i32::from(eof || no_data || ro_err));
        Ok(Ctl::Normal)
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
        Input::Pipe(p) => {
            if let Some(out) = p.lock().ok().and_then(|mut g| g.take()) {
                let fd: OwnedFd = out.into_owned_fd()?;
                dup2_stdin(&fd)?;
            }
        }
    }
    match &io_cfg.out {
        Sink::Stdout | Sink::Buf(_) | Sink::Pipe(_) => {}
        Sink::Stderr => dup2_stdout(&orig_err)?,
        Sink::Null => {
            let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
            dup2_stdout(&devnull)?;
        }
        Sink::File(f) => dup2_stdout(f.as_ref())?,
    }
    match &io_cfg.err {
        Sink::Stderr | Sink::Buf(_) | Sink::Pipe(_) => {}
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
    async fn process_substitution_reclaims_temps_after_each_command() {
        let mut state = ShellState::new(
            PathBuf::from("/tmp"),
            [("PATH".to_owned(), "/bin:/usr/bin".to_owned())],
        );
        let mut jobs = JobTable::default();
        let src = "for i in 1 2 3 4 5; do cat <(echo $i) >/dev/null; done";
        let list = parser::parse_program(src, state.aliases()).expect("parse");
        let mut ctx = Ctx::new(&mut state, &mut jobs, src.to_owned());
        let ctl = ctx.run_list(&list, &Io::default()).await.expect("run");
        assert_eq!(ctl, Ctl::Normal);
        assert!(
            ctx.temps.is_empty(),
            "leaked {} temp files",
            ctx.temps.len()
        );
    }
}
