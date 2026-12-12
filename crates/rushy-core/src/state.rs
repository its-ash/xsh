//! Mutable shell state: working directory, variables, arrays, aliases, and history.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rustix::process::{
    Pid, Signal, kill_process, kill_process_group, test_kill_process, test_kill_process_group,
};

use crate::Result;
use crate::ast::Command;
use crate::exec::Io;

const HISTORY_LIMIT: usize = 10_000;
const STDERR_LIMIT: usize = 16 * 1024;
const LOG_LIMIT: usize = 64 * 1024;

/// Parsed signal specification for `kill` and [`ForegroundHandle::signal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedSignal {
    /// Signal `0`: check whether the target process/group exists without signaling.
    Probe,
    /// A real OS signal to deliver.
    Signal(Signal),
}

impl ParsedSignal {
    pub(crate) const fn as_option(self) -> Option<Signal> {
        match self {
            Self::Probe => None,
            Self::Signal(s) => Some(s),
        }
    }
}

/// Parses a signal name or number (such as `TERM`, `SIGTERM`, `15`, or `0`).
pub(crate) fn parse_signal(spec: &str) -> Option<ParsedSignal> {
    let trimmed = spec.trim();
    if trimmed == "0" {
        return Some(ParsedSignal::Probe);
    }
    let up = trimmed.to_ascii_uppercase();
    let name = up.strip_prefix("SIG").unwrap_or(&up);
    if let Ok(num) = name.parse::<i32>() {
        return Signal::from_named_raw(num).map(ParsedSignal::Signal);
    }
    let sig = match name {
        "HUP" => Signal::HUP,
        "INT" => Signal::INT,
        "QUIT" => Signal::QUIT,
        "ILL" => Signal::ILL,
        "TRAP" => Signal::TRAP,
        "ABRT" | "ABORT" => Signal::ABORT,
        "EMT" => Signal::EMT,
        "FPE" => Signal::FPE,
        "KILL" => Signal::KILL,
        "BUS" => Signal::BUS,
        "SEGV" => Signal::SEGV,
        "SYS" => Signal::SYS,
        "PIPE" => Signal::PIPE,
        "ALRM" | "ALARM" => Signal::ALARM,
        "TERM" => Signal::TERM,
        "URG" => Signal::URG,
        "STOP" => Signal::STOP,
        "TSTP" => Signal::TSTP,
        "CONT" => Signal::CONT,
        "CHLD" | "CHILD" => Signal::CHILD,
        "TTIN" => Signal::TTIN,
        "TTOU" => Signal::TTOU,
        "IO" => Signal::IO,
        "XCPU" => Signal::XCPU,
        "XFSZ" => Signal::XFSZ,
        "VTALRM" | "VTALARM" => Signal::VTALARM,
        "PROF" => Signal::PROF,
        "WINCH" => Signal::WINCH,
        "INFO" => Signal::INFO,
        "USR1" => Signal::USR1,
        "USR2" => Signal::USR2,
        _ => return None,
    };
    Some(ParsedSignal::Signal(sig))
}

/// Converts a `u32` OS pid into a `rustix::process::Pid`.
pub(crate) fn to_pid(raw: u32) -> Option<Pid> {
    i32::try_from(raw).ok().and_then(Pid::from_raw)
}

/// Shared process group and process ids of the running foreground command.
///
/// Clone it before calling [`crate::Shell::run_line`], then use it from a
/// signal task to forward `SIGTERM` or `SIGHUP` to the running command.
///
/// It also carries `Ctrl-Z`: a signal task calls [`Self::request_stop`] on
/// `SIGTSTP`, and the shell then stops waiting and keeps the command as a
/// stopped job.
#[derive(Debug, Clone, Default)]
pub struct ForegroundHandle {
    pids: Arc<Mutex<Vec<u32>>>,
    pgid: Arc<Mutex<Option<u32>>>,
    stop: Arc<tokio::sync::Notify>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl ForegroundHandle {
    pub(crate) fn set(&self, pids: Vec<u32>) {
        self.set_group(None, pids);
    }

    pub(crate) fn set_group(&self, pgid: Option<u32>, pids: Vec<u32>) {
        if let Ok(mut g) = self.pgid.lock() {
            *g = pgid;
        }
        if let Ok(mut g) = self.pids.lock() {
            *g = pids;
        }
    }

    /// Process ids of the running foreground command.
    #[must_use]
    pub fn pids(&self) -> Vec<u32> {
        self.pids.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Process group id of the running foreground command, if it runs in its
    /// own process group.
    #[must_use]
    pub fn pgid(&self) -> Option<u32> {
        self.pgid.lock().ok().and_then(|g| *g)
    }

    /// Reports `Ctrl-Z` (`SIGTSTP`). The terminal already stopped the
    /// foreground processes; the shell stops waiting for them. Does nothing
    /// when no foreground command runs.
    pub fn request_stop(&self) {
        if !self.pids().is_empty() || self.pgid().is_some() {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.stop.notify_waiters();
        }
    }

    /// Whether the running command was stopped by `Ctrl-Z`.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clears the stop mark before a new foreground command.
    pub(crate) fn clear_stop(&self) {
        self.stopped
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Resolves when the running command is stopped by `Ctrl-Z`.
    pub(crate) async fn stopped(&self) {
        loop {
            let n = self.stop.notified();
            if self.is_stopped() {
                return;
            }
            n.await;
        }
    }

    /// Sends `signal` (such as `TERM`, `INT`, or `HUP`) to the foreground
    /// process group (or every foreground process) directly via the OS
    /// `kill` syscall and returns how many were signaled.
    #[must_use]
    pub fn signal(&self, signal: &str) -> usize {
        let Some(parsed) = parse_signal(signal) else {
            return 0;
        };
        let sig = parsed.as_option();
        let pids = self.pids();
        if let Some(pg) = self.pgid().and_then(to_pid) {
            let ok = match sig {
                Some(s) => kill_process_group(pg, s).is_ok(),
                None => test_kill_process_group(pg).is_ok(),
            };
            if ok {
                return pids.len().max(1);
            }
        }
        pids.into_iter()
            .filter_map(to_pid)
            .filter(|&pid| match sig {
                Some(s) => kill_process(pid, s).is_ok(),
                None => test_kill_process(pid).is_ok(),
            })
            .count()
    }
}

/// Storage for indexed (`-a`) and associative (`-A`) shell arrays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArrayKind {
    /// Indexed array keyed by non-negative integer index.
    Indexed(BTreeMap<usize, String>),
    /// Associative array keyed by arbitrary string key.
    Assoc(BTreeMap<String, String>),
}

impl ArrayKind {
    /// Returns the number of elements in the array.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Indexed(m) => m.len(),
            Self::Assoc(m) => m.len(),
        }
    }

    /// Whether the array has no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns all element values in key order.
    #[must_use]
    pub fn values(&self) -> Vec<String> {
        match self {
            Self::Indexed(m) => m.values().cloned().collect(),
            Self::Assoc(m) => m.values().cloned().collect(),
        }
    }

    /// Returns all keys/indices in sorted order.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        match self {
            Self::Indexed(m) => m.keys().map(usize::to_string).collect(),
            Self::Assoc(m) => m.keys().cloned().collect(),
        }
    }
}

/// Shell options set with `set` and `shopt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Options {
    /// `set -e`: exit when a command fails.
    pub errexit: bool,
    /// `set -x`: print each command before it runs.
    pub xtrace: bool,
    /// `set -u`: expanding an unset variable is an error.
    pub nounset: bool,
    /// `set -o pipefail`: a pipeline fails if any stage fails.
    pub pipefail: bool,
    /// `set -f`: no file name expansion.
    pub noglob: bool,
    /// `set -C`: `>` does not overwrite files (`>|` does).
    pub noclobber: bool,
    /// `set -n`: read commands but do not run them.
    pub noexec: bool,
    /// `shopt autocd`: a directory name alone changes to it.
    pub autocd: bool,
    /// `shopt nullglob`: a pattern with no match expands to nothing.
    pub nullglob: bool,
    /// `shopt failglob`: a pattern with no match is an error.
    pub failglob: bool,
    /// `shopt dotglob`: patterns match names that start with `.`.
    pub dotglob: bool,
    /// `shopt globstar`: `**` matches any depth of directories.
    pub globstar: bool,
    /// `shopt nocaseglob`: file name patterns ignore case.
    pub nocaseglob: bool,
    /// `shopt nocasematch`: `case` and `[[ ]]` pattern/regex matches ignore case.
    pub nocasematch: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            errexit: false,
            xtrace: false,
            nounset: false,
            pipefail: false,
            noglob: false,
            noclobber: false,
            noexec: false,
            autocd: false,
            nullglob: false,
            failglob: false,
            dotglob: false,
            globstar: true,
            nocaseglob: false,
            nocasematch: false,
        }
    }
}

/// Names accepted by `set -o`.
pub const SET_OPTIONS: &[&str] = &[
    "errexit",
    "noclobber",
    "noexec",
    "noglob",
    "nounset",
    "pipefail",
    "xtrace",
];

/// Names accepted by `shopt`.
pub const SHOPT_OPTIONS: &[&str] = &[
    "autocd",
    "dotglob",
    "failglob",
    "globstar",
    "nocaseglob",
    "nocasematch",
    "nullglob",
];

impl Options {
    fn slot(&mut self, name: &str) -> Option<&mut bool> {
        Some(match name {
            "errexit" => &mut self.errexit,
            "xtrace" => &mut self.xtrace,
            "nounset" => &mut self.nounset,
            "pipefail" => &mut self.pipefail,
            "noglob" => &mut self.noglob,
            "noclobber" => &mut self.noclobber,
            "noexec" => &mut self.noexec,
            "autocd" => &mut self.autocd,
            "nullglob" => &mut self.nullglob,
            "failglob" => &mut self.failglob,
            "dotglob" => &mut self.dotglob,
            "globstar" => &mut self.globstar,
            "nocaseglob" => &mut self.nocaseglob,
            "nocasematch" => &mut self.nocasematch,
            _ => return None,
        })
    }

    /// Value of the option `name` (a `set -o` or `shopt` name).
    #[must_use]
    pub fn get(&self, name: &str) -> Option<bool> {
        let mut copy = *self;
        copy.slot(name).map(|v| *v)
    }

    /// Sets the option `name`; returns `false` if the name is unknown.
    pub fn set(&mut self, name: &str, on: bool) -> bool {
        match self.slot(name) {
            Some(v) => {
                *v = on;
                true
            }
            None => false,
        }
    }

    /// The `$-` letters for the options that are on.
    #[must_use]
    pub fn flags(&self) -> String {
        [
            (self.errexit, 'e'),
            (self.noglob, 'f'),
            (self.noexec, 'n'),
            (self.nounset, 'u'),
            (self.xtrace, 'x'),
            (self.noclobber, 'C'),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, c)| *c)
        .collect()
    }
}

#[derive(Debug, Clone)]
struct LocalSave {
    name: String,
    var: Option<String>,
    array: Option<ArrayKind>,
    integer: bool,
}

/// Working directory, environment, arrays, aliases, last status, and in-memory history.
///
/// Only exported variables reach child processes: those inherited from the
/// environment and those named by `export`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ShellState {
    cwd: PathBuf,
    vars: Arc<BTreeMap<String, String>>,
    overlay: Option<HashMap<String, Option<String>>>,
    arrays: Arc<BTreeMap<String, ArrayKind>>,
    array_overlay: Option<HashMap<String, Option<ArrayKind>>>,
    integers: Arc<BTreeSet<String>>,
    exported: Arc<BTreeSet<String>>,
    env_cache: Option<Arc<Vec<(String, String)>>>,
    path_hash: HashMap<String, PathBuf>,
    aliases: Arc<BTreeMap<String, String>>,
    last_status: i32,
    pipe_statuses: Option<Vec<i32>>,
    history: Arc<Vec<String>>,
    capture_stderr: bool,
    last_command: String,
    last_stderr: Vec<u8>,
    last_not_found: Option<String>,
    log: bool,
    out_log: Vec<u8>,
    err_log: Vec<u8>,
    foreground: ForegroundHandle,
    functions: Arc<BTreeMap<String, Arc<Command>>>,
    options: Options,
    arg0: String,
    positional: Vec<String>,
    locals: Vec<Vec<LocalSave>>,
    dirs: Arc<Vec<PathBuf>>,
    traps: Arc<BTreeMap<String, String>>,
    inherited_traps: bool,
    cdpath: Option<Vec<String>>,
    umask: Option<u32>,
    last_bg: Option<u32>,
    readonly: Arc<BTreeSet<String>>,
    interactive: bool,
    job_control: bool,
    lineno: usize,
    started: Instant,
    seconds_offset: i64,
    func_stack: Vec<String>,
    last_arg: String,
    persistent_io: Io,
    persistent_io_gen: u64,
    /// `getopts` progress: the `OPTIND` it last set and the character
    /// offset inside that argument (for grouped options such as `-ab`).
    getopts: (usize, usize),
}

/// Formats `value` as ASCII decimal directly into `buf`, reusing its storage.
pub(crate) fn format_i64_into(buf: &mut String, value: i64) {
    buf.clear();
    if value == 0 {
        buf.push('0');
        return;
    }
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    let mut n = value.unsigned_abs();
    while n > 0 {
        i -= 1;
        tmp[i] = b'0' + u8::try_from(n % 10).unwrap_or(0);
        n /= 10;
    }
    if value < 0 {
        i -= 1;
        tmp[i] = b'-';
    }
    if let Ok(s) = std::str::from_utf8(&tmp[i..]) {
        buf.push_str(s);
    }
}

/// Whether `a` and `b` are the same directory (same device and inode).
fn same_dir(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.is_dir() && x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

impl ShellState {
    /// Creates state with the given working directory and variables. The
    /// variables are exported, as an inherited environment is.
    #[must_use]
    pub fn new(cwd: PathBuf, vars: impl IntoIterator<Item = (String, String)>) -> Self {
        let vars: BTreeMap<String, String> = vars.into_iter().collect();
        let exported: BTreeSet<String> = vars.keys().cloned().collect();
        Self {
            cwd,
            exported: Arc::new(exported),
            vars: Arc::new(vars),
            overlay: None,
            arrays: Arc::new(BTreeMap::new()),
            array_overlay: None,
            integers: Arc::new(BTreeSet::new()),
            env_cache: None,
            path_hash: HashMap::new(),
            aliases: Arc::new(BTreeMap::new()),
            last_status: 0,
            pipe_statuses: None,
            history: Arc::new(Vec::new()),
            capture_stderr: false,
            last_command: String::new(),
            last_stderr: Vec::new(),
            last_not_found: None,
            log: false,
            out_log: Vec::new(),
            err_log: Vec::new(),
            foreground: ForegroundHandle::default(),
            functions: Arc::new(BTreeMap::new()),
            options: Options::default(),
            arg0: "xsh".to_owned(),
            positional: Vec::new(),
            locals: Vec::new(),
            dirs: Arc::new(Vec::new()),
            traps: Arc::new(BTreeMap::new()),
            inherited_traps: false,
            cdpath: None,
            umask: None,
            last_bg: None,
            readonly: Arc::new(BTreeSet::new()),
            interactive: true,
            job_control: false,
            lineno: 1,
            started: Instant::now(),
            seconds_offset: 0,
            func_stack: Vec::new(),
            last_arg: String::new(),
            persistent_io: Io::default(),
            persistent_io_gen: 0,
            getopts: (0, 0),
        }
    }

    fn invalidate_caches(&mut self, name: &str) {
        if name == "PATH" {
            self.path_hash.clear();
        }
        if self.exported.contains(name) {
            self.env_cache = None;
        }
    }

    /// Shell options.
    #[must_use]
    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Mutable shell options.
    pub fn options_mut(&mut self) -> &mut Options {
        &mut self.options
    }

    /// Sets a `set -o` or `shopt` option by name, such as `xtrace`,
    /// `errexit`, `nounset`, `pipefail`, `noexec`, or `autocd`. Returns
    /// `false` if the name is unknown.
    pub fn set_option(&mut self, name: &str, on: bool) -> bool {
        self.options.set(name, on)
    }

    /// Turns `autocd` on or off: a directory name alone changes to it.
    pub fn set_auto_cd(&mut self, on: bool) {
        self.options.autocd = on;
    }

    /// Whether terminal job control (`tcsetpgrp` and foreground process groups)
    /// is enabled.
    #[must_use]
    pub fn job_control(&self) -> bool {
        self.job_control
    }

    /// Enables or disables terminal job control (`tcsetpgrp` and dedicated
    /// foreground process groups). `TerminalGuard` temporarily masks `SIGTTOU`
    /// and `SIGTTIN` around `tcsetpgrp` so reclaiming the terminal works safely
    /// for session leaders without leaking ignored signals to child processes.
    pub fn set_job_control(&mut self, on: bool) {
        self.job_control = on;
    }

    /// Directories that `cd` searches for relative names. When set, this
    /// list replaces the `CDPATH` variable.
    pub fn set_cdpath(&mut self, dirs: Vec<String>) {
        self.cdpath = Some(dirs);
    }

    /// The `cd` search path: the configured list, else `CDPATH`.
    #[must_use]
    pub fn cdpath(&self) -> Vec<String> {
        match &self.cdpath {
            Some(d) => d.clone(),
            None => self
                .var("CDPATH")
                .map(|p| p.split(':').map(str::to_owned).collect())
                .unwrap_or_default(),
        }
    }

    /// Defined functions, sorted by name.
    #[must_use]
    pub fn functions(&self) -> &BTreeMap<String, Arc<Command>> {
        &self.functions
    }

    /// Names of the defined functions, sorted.
    #[must_use]
    pub fn function_names(&self) -> Vec<String> {
        self.functions.keys().cloned().collect()
    }

    pub(crate) fn set_function(&mut self, name: String, body: Arc<Command>) {
        Arc::make_mut(&mut self.functions).insert(name, body);
    }

    pub(crate) fn remove_function(&mut self, name: &str) -> bool {
        Arc::make_mut(&mut self.functions).remove(name).is_some()
    }

    /// Active call stack of function names (outermost first; `$FUNCNAME` reads
    /// innermost first).
    #[must_use]
    pub fn func_stack(&self) -> &[String] {
        &self.func_stack
    }

    pub(crate) fn push_func(&mut self, name: String) {
        self.func_stack.push(name);
    }

    pub(crate) fn pop_func(&mut self) {
        self.func_stack.pop();
    }

    /// Sets `$0` and the positional parameters `$1`..`$N`.
    pub fn set_positional(&mut self, zero: String, args: Vec<String>) {
        self.arg0 = zero;
        self.positional = args;
    }

    /// The positional parameters `$1`..`$N`.
    #[must_use]
    pub fn positional(&self) -> &[String] {
        &self.positional
    }

    pub(crate) fn replace_positional(&mut self, args: Vec<String>) -> Vec<String> {
        std::mem::replace(&mut self.positional, args)
    }

    pub(crate) fn push_frame(&mut self) {
        self.locals.push(Vec::new());
    }

    pub(crate) fn pop_frame(&mut self) {
        if let Some(frame) = self.locals.pop() {
            for saved in frame.into_iter().rev() {
                match saved.var {
                    Some(v) => self.set_var(saved.name.clone(), v),
                    None => self.unset_var(&saved.name),
                }
                match saved.array {
                    Some(arr) => self.set_array_raw(&saved.name, arr),
                    None => self.unset_array(&saved.name),
                }
                self.set_integer(&saved.name, saved.integer);
            }
        }
    }

    /// Makes `name` local to the running function; returns `false` outside
    /// a function.
    pub(crate) fn make_local(&mut self, name: &str) -> bool {
        let old_var = self.var(name).map(str::to_owned);
        let old_array = self.array(name).cloned();
        let old_int = self.is_integer(name);
        let Some(frame) = self.locals.last_mut() else {
            return false;
        };
        if !frame.iter().any(|s| s.name == name) {
            frame.push(LocalSave {
                name: name.to_owned(),
                var: old_var,
                array: old_array,
                integer: old_int,
            });
        }
        true
    }

    pub(crate) fn dirs_mut(&mut self) -> &mut Vec<PathBuf> {
        Arc::make_mut(&mut self.dirs)
    }

    /// The `pushd` directory stack, most recent first (without the
    /// working directory).
    #[must_use]
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// Trap commands by condition (`EXIT`, `ERR`, `INT`, `TERM`, ...).
    #[must_use]
    pub fn traps(&self) -> &BTreeMap<String, String> {
        &self.traps
    }

    /// The trap command for `condition` (such as `EXIT` or `INT`).
    #[must_use]
    pub fn trap(&self, condition: &str) -> Option<&str> {
        if self.inherited_traps && condition == "EXIT" {
            return None;
        }
        self.traps.get(condition).map(String::as_str)
    }

    pub(crate) fn traps_mut(&mut self) -> &mut BTreeMap<String, String> {
        if self.inherited_traps {
            Arc::make_mut(&mut self.traps).clear();
            self.inherited_traps = false;
        }
        Arc::make_mut(&mut self.traps)
    }

    pub(crate) fn has_local_exit_trap(&self) -> bool {
        !self.inherited_traps && self.traps.contains_key("EXIT")
    }

    pub(crate) fn umask(&self) -> Option<u32> {
        self.umask
    }

    pub(crate) fn set_umask(&mut self, mask: u32) {
        self.umask = Some(mask);
    }

    pub(crate) fn set_last_bg(&mut self, pid: Option<u32>) {
        self.last_bg = pid;
    }

    /// Current source line number (`$LINENO`).
    #[must_use]
    pub fn lineno(&self) -> usize {
        self.lineno
    }

    pub(crate) fn set_lineno(&mut self, line: usize) {
        self.lineno = line.max(1);
    }

    /// Elapsed shell seconds (`$SECONDS`).
    #[must_use]
    pub fn seconds(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_secs()).unwrap_or(i64::MAX);
        elapsed.saturating_add(self.seconds_offset).max(0)
    }

    pub(crate) fn set_last_arg(&mut self, arg: &str) {
        arg.clone_into(&mut self.last_arg);
    }

    pub(crate) fn persistent_io(&self) -> &Io {
        &self.persistent_io
    }

    pub(crate) fn persistent_io_gen(&self) -> u64 {
        self.persistent_io_gen
    }

    pub(crate) fn set_persistent_io(&mut self, io: Io) {
        self.persistent_io = io;
        self.persistent_io_gen = self.persistent_io_gen.wrapping_add(1).max(1);
    }

    /// Whether the shell reads commands from a person (the default). A
    /// non-interactive shell (`-c`, a script) does not announce background
    /// jobs.
    #[must_use]
    pub fn interactive(&self) -> bool {
        self.interactive
    }

    /// Marks the shell interactive or not; see [`Self::interactive`].
    pub fn set_interactive(&mut self, on: bool) {
        self.interactive = on;
    }

    /// Whether `name` was marked with `readonly`.
    #[must_use]
    pub fn is_readonly(&self, name: &str) -> bool {
        self.readonly.contains(name)
    }

    pub(crate) fn set_readonly(&mut self, name: &str) {
        Arc::make_mut(&mut self.readonly).insert(name.to_owned());
    }

    pub(crate) fn readonly_names(&self) -> impl Iterator<Item = &String> {
        self.readonly.iter()
    }

    /// Whether `name` has the integer attribute (`declare -i`).
    #[must_use]
    pub fn is_integer(&self, name: &str) -> bool {
        self.integers.contains(name)
    }

    pub(crate) fn set_integer(&mut self, name: &str, on: bool) {
        if on {
            Arc::make_mut(&mut self.integers).insert(name.to_owned());
        } else if self.integers.contains(name) {
            Arc::make_mut(&mut self.integers).remove(name);
        }
    }

    pub(crate) fn getopts_pos(&self) -> (usize, usize) {
        self.getopts
    }

    pub(crate) fn set_getopts_pos(&mut self, optind: usize, offset: usize) {
        self.getopts = (optind, offset);
    }

    /// Cached executable path from the `PATH` hash table.
    pub(crate) fn hash_lookup(&self, name: &str) -> Option<&Path> {
        self.path_hash.get(name).map(PathBuf::as_path)
    }

    pub(crate) fn hash_insert(&mut self, name: String, path: PathBuf) {
        self.path_hash.insert(name, path);
    }

    pub(crate) fn hash_remove(&mut self, name: &str) -> bool {
        self.path_hash.remove(name).is_some()
    }

    pub(crate) fn hash_clear(&mut self) {
        self.path_hash.clear();
    }

    pub(crate) fn hash_entries(&self) -> impl Iterator<Item = (&String, &PathBuf)> {
        self.path_hash.iter()
    }

    /// Creates a cheap copy-on-write copy of this state for a subshell without
    /// cloning the base environment `BTreeMap` on first write or copying log buffers.
    pub(crate) fn subshell_clone(&mut self) -> Self {
        let out_log = std::mem::take(&mut self.out_log);
        let err_log = std::mem::take(&mut self.err_log);
        let last_stderr = std::mem::take(&mut self.last_stderr);
        let mut child = self.clone();
        child.out_log = out_log;
        child.err_log = err_log;
        child.last_stderr = last_stderr;
        child.inherited_traps = true;
        if child.overlay.is_none() {
            child.overlay = Some(HashMap::new());
        }
        if child.array_overlay.is_none() {
            child.array_overlay = Some(HashMap::new());
        }
        child
    }

    /// Creates a cheap copy-on-write copy of this state for an independent
    /// background task (pipeline stage, `&` job, or process substitution)
    /// without touching the parent's output/stderr logs.
    pub(crate) fn bg_subshell_clone(&self) -> Self {
        let mut child = self.clone();
        child.out_log = Vec::new();
        child.err_log = Vec::new();
        child.last_stderr = Vec::new();
        child.last_not_found = None;
        child.inherited_traps = true;
        child.foreground = ForegroundHandle::default();
        if child.overlay.is_none() {
            child.overlay = Some(HashMap::new());
        }
        if child.array_overlay.is_none() {
            child.array_overlay = Some(HashMap::new());
        }
        child
    }

    /// Takes the output logs and recorded stderr of a subshell copy, which
    /// started as a clone of this state.
    pub(crate) fn adopt_logs(&mut self, child: &mut Self) {
        self.out_log = std::mem::take(&mut child.out_log);
        self.err_log = std::mem::take(&mut child.err_log);
        self.last_stderr = std::mem::take(&mut child.last_stderr);
        if child.last_not_found.is_some() {
            self.last_not_found = child.last_not_found.take();
        }
    }

    /// Whether output logging is on.
    #[must_use]
    pub fn log_enabled(&self) -> bool {
        self.log
    }

    /// Turns output logging on or off. While on, everything foreground
    /// commands print is also kept (last 64 KiB per stream) for
    /// [`ShellState::take_log`], and stdout and stderr of the last pipeline
    /// stage are pipes (not terminals).
    pub fn set_log(&mut self, on: bool) {
        self.log = on;
        if !on {
            self.out_log.clear();
            self.err_log.clear();
        }
    }

    /// Appends to the stdout log (only while logging is on).
    pub fn push_stdout(&mut self, bytes: &[u8]) {
        if self.log {
            Self::append_capped(&mut self.out_log, bytes);
        }
    }

    /// Returns and clears the logged `(stdout, stderr)`.
    pub fn take_log(&mut self) -> (String, String) {
        let out = String::from_utf8_lossy(&std::mem::take(&mut self.out_log)).into_owned();
        let err = String::from_utf8_lossy(&std::mem::take(&mut self.err_log)).into_owned();
        (out, err)
    }

    fn append_capped(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(bytes);
        if buf.len() > LOG_LIMIT {
            let cut = buf.len() - LOG_LIMIT;
            buf.drain(..cut);
        }
    }

    /// Whether foreground standard error is copied for `ai fix`.
    #[must_use]
    pub fn capture_stderr(&self) -> bool {
        self.capture_stderr
    }

    /// Turns stderr capture on or off. When on, a foreground command's
    /// standard error is a pipe (and not a terminal) while it still reaches
    /// the screen unchanged.
    pub fn set_capture_stderr(&mut self, on: bool) {
        self.capture_stderr = on;
    }

    /// Starts recording a new command: forgets the previous stderr and
    /// not-found command name.
    pub fn begin_capture(&mut self, command: &str) {
        command.clone_into(&mut self.last_command);
        self.last_stderr.clear();
        self.last_not_found = None;
    }

    /// Appends to the recorded stderr, keeping the last 16 KiB.
    pub fn push_stderr(&mut self, bytes: &[u8]) {
        if self.log {
            Self::append_capped(&mut self.err_log, bytes);
        }
        self.last_stderr.extend_from_slice(bytes);
        if self.last_stderr.len() > STDERR_LIMIT {
            let cut = self.last_stderr.len() - STDERR_LIMIT;
            self.last_stderr.drain(..cut);
        }
    }

    /// The last command line that ran.
    #[must_use]
    pub fn last_command(&self) -> &str {
        &self.last_command
    }

    /// Standard error of the last command (empty unless capture is on).
    #[must_use]
    pub fn last_stderr(&self) -> String {
        String::from_utf8_lossy(&self.last_stderr).into_owned()
    }

    /// Name of the most recent command that failed with exit status 127
    /// (command not found), including commands inside pipelines.
    #[must_use]
    pub fn last_not_found(&self) -> Option<&str> {
        self.last_not_found.as_deref()
    }

    /// Clears the remembered command-not-found name.
    pub fn clear_last_not_found(&mut self) {
        self.last_not_found = None;
    }

    pub(crate) fn set_last_not_found(&mut self, name: String) {
        self.last_not_found = Some(name);
    }

    /// Handle to the running foreground processes.
    #[must_use]
    pub fn foreground(&self) -> ForegroundHandle {
        self.foreground.clone()
    }

    /// Creates state from the process working directory and environment.
    ///
    /// Increments and exports `SHLVL`. Variables whose name or value is not
    /// valid UTF-8 are skipped.
    ///
    /// # Errors
    ///
    /// Fails if the current directory cannot be read.
    pub fn from_env() -> Result<Self> {
        let vars = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        let mut vars: Vec<(String, String)> = vars.collect();
        let next_shlvl = vars
            .iter()
            .find(|(k, _)| k == "SHLVL")
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        if let Some((_, v)) = vars.iter_mut().find(|(k, _)| k == "SHLVL") {
            *v = next_shlvl.to_string();
        } else {
            vars.push(("SHLVL".to_owned(), next_shlvl.to_string()));
        }
        let cwd = std::env::current_dir()?;
        // Like other shells, keep the inherited `$PWD` (which may contain
        // symbolic links, such as `/tmp`) when it names the same directory.
        let logical = vars
            .iter()
            .find(|(k, _)| k == "PWD")
            .map(|(_, v)| PathBuf::from(v))
            .filter(|p| p.is_absolute() && (*p == cwd || same_dir(p, &cwd)));
        Ok(Self::new(logical.unwrap_or(cwd), vars))
    }

    /// Current working directory.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Sets the working directory.
    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    /// Resolves `path` against the working directory.
    #[must_use]
    pub fn resolve(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }

    /// Value of scalar variable `name`.
    #[must_use]
    pub fn var(&self, name: &str) -> Option<&str> {
        if let Some(ov) = &self.overlay
            && let Some(entry) = ov.get(name)
        {
            return entry.as_deref();
        }
        self.vars.get(name).map(String::as_str)
    }

    /// All base scalar variables, sorted by name.
    #[must_use]
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Effective scalar variables (including any subshell overlay), sorted.
    pub(crate) fn merged_vars(&self) -> BTreeMap<String, String> {
        let mut out = (*self.vars).clone();
        if let Some(ov) = &self.overlay {
            for (k, v) in ov {
                match v {
                    Some(val) => {
                        out.insert(k.clone(), val.clone());
                    }
                    None => {
                        out.remove(k);
                    }
                }
            }
        }
        out
    }

    /// Sets variable `name`. An exported variable stays exported; a new one
    /// is not exported.
    pub fn set_var(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        let value = value.into();
        if name == "SECONDS" {
            self.started = Instant::now();
            self.seconds_offset = value.trim().parse::<i64>().unwrap_or(0);
            return;
        }
        self.invalidate_caches(&name);
        if let Some(ov) = &mut self.overlay {
            ov.insert(name, Some(value));
        } else {
            Arc::make_mut(&mut self.vars).insert(name, value);
        }
    }

    /// Updates `name` in place when it already exists, reusing both key and
    /// value allocations.
    pub(crate) fn set_var_str(&mut self, name: &str, value: &str) {
        if name == "SECONDS" {
            self.started = Instant::now();
            self.seconds_offset = value.trim().parse::<i64>().unwrap_or(0);
            return;
        }
        self.invalidate_caches(name);
        if let Some(ov) = &mut self.overlay {
            if let Some(Some(slot)) = ov.get_mut(name) {
                slot.clear();
                slot.push_str(value);
            } else {
                ov.insert(name.to_owned(), Some(value.to_owned()));
            }
            return;
        }
        let vars = Arc::make_mut(&mut self.vars);
        if let Some(slot) = vars.get_mut(name) {
            slot.clear();
            slot.push_str(value);
        } else {
            vars.insert(name.to_owned(), value.to_owned());
        }
    }

    /// Updates `name` with an integer in place, reusing its existing buffer.
    pub(crate) fn set_var_i64(&mut self, name: &str, value: i64) {
        if name == "SECONDS" {
            self.started = Instant::now();
            self.seconds_offset = value;
            return;
        }
        self.invalidate_caches(name);
        if let Some(ov) = &mut self.overlay {
            if let Some(Some(slot)) = ov.get_mut(name) {
                format_i64_into(slot, value);
            } else {
                let mut buf = String::with_capacity(20);
                format_i64_into(&mut buf, value);
                ov.insert(name.to_owned(), Some(buf));
            }
            return;
        }
        let vars = Arc::make_mut(&mut self.vars);
        if let Some(slot) = vars.get_mut(name) {
            format_i64_into(slot, value);
        } else {
            let mut buf = String::with_capacity(20);
            format_i64_into(&mut buf, value);
            vars.insert(name.to_owned(), buf);
        }
    }

    /// Reads and updates an integer variable with a single map lookup when the
    /// existing value is a fast decimal integer. Returns `None` if the slot
    /// holds a non-decimal expression that needs full arithmetic evaluation.
    pub(crate) fn try_modify_var_i64(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str) -> Option<i64>,
        compute: impl FnOnce(i64) -> std::result::Result<(i64, i64), String>,
    ) -> Option<std::result::Result<i64, String>> {
        if self.overlay.is_some() || name == "SECONDS" {
            return None;
        }
        let existed = self.vars.contains_key(name);
        if !existed && self.options.nounset {
            return Some(Err(format!("{name}: unbound variable")));
        }
        self.invalidate_caches(name);
        let vars = Arc::make_mut(&mut self.vars);
        if let Some(slot) = vars.get_mut(name) {
            let trimmed = slot.trim();
            let cur = if trimmed.is_empty() {
                0
            } else {
                parse(trimmed)?
            };
            match compute(cur) {
                Ok((new_val, ret_val)) => {
                    format_i64_into(slot, new_val);
                    Some(Ok(ret_val))
                }
                Err(e) => Some(Err(e)),
            }
        } else {
            match compute(0) {
                Ok((new_val, ret_val)) => {
                    let mut buf = String::with_capacity(20);
                    format_i64_into(&mut buf, new_val);
                    vars.insert(name.to_owned(), buf);
                    Some(Ok(ret_val))
                }
                Err(e) => Some(Err(e)),
            }
        }
    }

    /// Appends `suffix` to variable `name` in place.
    pub(crate) fn append_var_str(&mut self, name: &str, suffix: &str) {
        self.invalidate_caches(name);
        if let Some(ov) = &mut self.overlay {
            let cur = match ov.get(name) {
                Some(Some(s)) => s.clone(),
                Some(None) => String::new(),
                None => self.vars.get(name).cloned().unwrap_or_default(),
            };
            let mut next = cur;
            next.push_str(suffix);
            ov.insert(name.to_owned(), Some(next));
            return;
        }
        let vars = Arc::make_mut(&mut self.vars);
        if let Some(slot) = vars.get_mut(name) {
            slot.push_str(suffix);
        } else {
            vars.insert(name.to_owned(), suffix.to_owned());
        }
    }

    /// Sets variable `name` and exports it to child processes.
    pub fn set_env(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        Arc::make_mut(&mut self.exported).insert(name.clone());
        self.env_cache = None;
        self.set_var(name, value);
    }

    /// Marks `name` as exported (`on`) or not exported.
    pub fn set_exported(&mut self, name: &str, on: bool) {
        self.env_cache = None;
        if on {
            Arc::make_mut(&mut self.exported).insert(name.to_owned());
        } else {
            Arc::make_mut(&mut self.exported).remove(name);
        }
    }

    /// Whether `name` is exported.
    #[must_use]
    pub fn is_exported(&self, name: &str) -> bool {
        self.exported.contains(name)
    }

    /// The exported variables that are set: the environment of a child process.
    pub fn env_vars(&self) -> impl Iterator<Item = (&String, &String)> {
        let ov = self.overlay.as_ref();
        let base = self.vars.iter().filter(move |(k, _)| {
            self.exported.contains(k.as_str()) && ov.is_none_or(|m| !m.contains_key(k.as_str()))
        });
        let extra = ov.into_iter().flat_map(|m| {
            m.iter().filter_map(|(k, v)| {
                v.as_ref()
                    .filter(|_| self.exported.contains(k.as_str()))
                    .map(|val| (k, val))
            })
        });
        base.chain(extra)
    }

    /// Cached vector of exported `(key, value)` pairs for fast `Command::spawn`.
    pub(crate) fn exported_env(&mut self) -> Arc<Vec<(String, String)>> {
        if let Some(cached) = &self.env_cache {
            return Arc::clone(cached);
        }
        let mut pairs = Vec::with_capacity(self.exported.len());
        for key in self.exported.iter() {
            if let Some(val) = self.var(key) {
                pairs.push((key.clone(), val.to_owned()));
            }
        }
        let arc = Arc::new(pairs);
        self.env_cache = Some(Arc::clone(&arc));
        arc
    }

    /// Removes the value of `name` but keeps its export mark, so a value
    /// restored later (when a function returns) is exported again.
    pub(crate) fn clear_var(&mut self, name: &str) {
        self.invalidate_caches(name);
        if let Some(ov) = &mut self.overlay {
            ov.insert(name.to_owned(), None);
        } else {
            Arc::make_mut(&mut self.vars).remove(name);
        }
    }

    /// Removes variable `name` (scalar and array) and its export mark.
    pub fn unset_var(&mut self, name: &str) {
        self.invalidate_caches(name);
        if let Some(ov) = &mut self.overlay {
            ov.insert(name.to_owned(), None);
        } else {
            Arc::make_mut(&mut self.vars).remove(name);
        }
        self.unset_array(name);
        if self.exported.contains(name) {
            Arc::make_mut(&mut self.exported).remove(name);
            self.env_cache = None;
        }
    }

    // ------------------------------------------------------------------ arrays

    /// Gets the array stored under `name`, if any.
    #[must_use]
    pub fn array(&self, name: &str) -> Option<&ArrayKind> {
        if let Some(ov) = &self.array_overlay
            && let Some(entry) = ov.get(name)
        {
            return entry.as_ref();
        }
        self.arrays.get(name)
    }

    /// All effective arrays (including any subshell overlay), sorted.
    pub(crate) fn merged_arrays(&self) -> BTreeMap<String, ArrayKind> {
        let mut out = (*self.arrays).clone();
        if let Some(ov) = &self.array_overlay {
            for (k, v) in ov {
                match v {
                    Some(arr) => {
                        out.insert(k.clone(), arr.clone());
                    }
                    None => {
                        out.remove(k);
                    }
                }
            }
        }
        out
    }

    fn set_array_raw(&mut self, name: &str, arr: ArrayKind) {
        if let Some(ov) = &mut self.array_overlay {
            ov.insert(name.to_owned(), Some(arr));
        } else {
            Arc::make_mut(&mut self.arrays).insert(name.to_owned(), arr);
        }
    }

    pub(crate) fn unset_array(&mut self, name: &str) {
        if let Some(ov) = &mut self.array_overlay {
            if self.arrays.contains_key(name) || ov.contains_key(name) {
                ov.insert(name.to_owned(), None);
            }
        } else if self.arrays.contains_key(name) {
            Arc::make_mut(&mut self.arrays).remove(name);
        }
    }

    /// Declares or replaces an indexed array from a sequence of elements.
    pub fn set_indexed_array(&mut self, name: &str, values: Vec<String>) {
        self.clear_var(name);
        let map: BTreeMap<usize, String> = values.into_iter().enumerate().collect();
        self.set_array_raw(name, ArrayKind::Indexed(map));
    }

    /// Declares or replaces an indexed array from explicit `(index, value)` pairs.
    pub(crate) fn set_indexed_map(&mut self, name: &str, map: BTreeMap<usize, String>) {
        self.clear_var(name);
        self.set_array_raw(name, ArrayKind::Indexed(map));
    }

    /// Declares or replaces an associative array.
    pub fn set_assoc_array(&mut self, name: &str, map: BTreeMap<String, String>) {
        self.clear_var(name);
        self.set_array_raw(name, ArrayKind::Assoc(map));
    }

    /// Ensures `name` is an indexed array (converting a scalar if present).
    pub(crate) fn ensure_indexed_array(&mut self, name: &str) {
        if matches!(self.array(name), Some(ArrayKind::Indexed(_))) {
            return;
        }
        let mut map = BTreeMap::new();
        if let Some(v) = self.var(name) {
            map.insert(0, v.to_owned());
        }
        self.clear_var(name);
        self.set_array_raw(name, ArrayKind::Indexed(map));
    }

    /// Ensures `name` is an associative array.
    pub(crate) fn ensure_assoc_array(&mut self, name: &str) {
        if matches!(self.array(name), Some(ArrayKind::Assoc(_))) {
            return;
        }
        self.clear_var(name);
        self.set_array_raw(name, ArrayKind::Assoc(BTreeMap::new()));
    }

    /// Sets one element of an indexed array.
    pub(crate) fn set_indexed_elem(&mut self, name: &str, index: usize, value: String) {
        self.ensure_indexed_array(name);
        let mut map = match self.array(name) {
            Some(ArrayKind::Indexed(m)) => m.clone(),
            _ => BTreeMap::new(),
        };
        map.insert(index, value);
        self.set_array_raw(name, ArrayKind::Indexed(map));
    }

    /// Sets one element of an associative array.
    pub(crate) fn set_assoc_elem(&mut self, name: &str, key: String, value: String) {
        self.ensure_assoc_array(name);
        let mut map = match self.array(name) {
            Some(ArrayKind::Assoc(m)) => m.clone(),
            _ => BTreeMap::new(),
        };
        map.insert(key, value);
        self.set_array_raw(name, ArrayKind::Assoc(map));
    }

    fn effective_pipestatus(&self) -> &[i32] {
        self.pipe_statuses
            .as_deref()
            .unwrap_or(std::slice::from_ref(&self.last_status))
    }

    /// Reads one element of an indexed array (supporting negative indices from
    /// the highest index + 1, as in bash).
    pub(crate) fn get_indexed_elem(&self, name: &str, index: i64) -> Option<String> {
        if name == "PIPESTATUS" {
            let ps = self.effective_pipestatus();
            let len = i64::try_from(ps.len()).ok()?;
            let idx = if index < 0 { len + index } else { index };
            let idx = usize::try_from(idx).ok()?;
            return ps.get(idx).map(i32::to_string);
        }
        if name == "FUNCNAME" {
            let len = i64::try_from(self.func_stack.len()).ok()?;
            let idx = if index < 0 { len + index } else { index };
            let idx = usize::try_from(idx).ok()?;
            return self
                .func_stack
                .len()
                .checked_sub(1 + idx)
                .and_then(|i| self.func_stack.get(i).cloned());
        }
        match self.array(name) {
            Some(ArrayKind::Indexed(m)) => {
                let target = if index < 0 {
                    let max_plus_one = m.keys().next_back().map_or(0, |k| k + 1);
                    let resolved = i64::try_from(max_plus_one).ok()?.checked_add(index)?;
                    usize::try_from(resolved).ok()?
                } else {
                    usize::try_from(index).ok()?
                };
                m.get(&target).cloned()
            }
            Some(ArrayKind::Assoc(m)) => m.get(&index.to_string()).cloned(),
            None => (index == 0)
                .then(|| self.var(name).map(str::to_owned))
                .flatten(),
        }
    }

    /// Reads one element of an associative array (or indexed array via string key).
    pub(crate) fn get_assoc_elem(&self, name: &str, key: &str) -> Option<String> {
        if name == "PIPESTATUS" || name == "FUNCNAME" {
            return key
                .trim()
                .parse::<i64>()
                .ok()
                .and_then(|i| self.get_indexed_elem(name, i));
        }
        match self.array(name) {
            Some(ArrayKind::Assoc(m)) => m.get(key).cloned(),
            Some(ArrayKind::Indexed(_)) => key
                .trim()
                .parse::<i64>()
                .ok()
                .and_then(|i| self.get_indexed_elem(name, i)),
            None => (key == "0")
                .then(|| self.var(name).map(str::to_owned))
                .flatten(),
        }
    }

    /// Removes a single element from an indexed or associative array.
    pub(crate) fn unset_array_elem(&mut self, name: &str, key: &str) {
        match self.array(name).cloned() {
            Some(ArrayKind::Assoc(mut m)) => {
                m.remove(key);
                self.set_array_raw(name, ArrayKind::Assoc(m));
            }
            Some(ArrayKind::Indexed(mut m)) => {
                if let Ok(idx) = key.trim().parse::<i64>() {
                    let target = if idx < 0 {
                        let max_plus_one = m.keys().next_back().map_or(0, |k| k + 1);
                        i64::try_from(max_plus_one)
                            .ok()
                            .and_then(|b| b.checked_add(idx))
                            .and_then(|v| usize::try_from(v).ok())
                    } else {
                        usize::try_from(idx).ok()
                    };
                    if let Some(i) = target {
                        m.remove(&i);
                        self.set_array_raw(name, ArrayKind::Indexed(m));
                    }
                }
            }
            None => {
                if key == "0" || key == "@" || key == "*" {
                    self.unset_var(name);
                }
            }
        }
    }

    /// All elements of `name` for `${name[@]}` / `${name[*]}`.
    pub(crate) fn array_elements(&self, name: &str) -> Option<Vec<String>> {
        if name == "PIPESTATUS" {
            return Some(
                self.effective_pipestatus()
                    .iter()
                    .map(i32::to_string)
                    .collect(),
            );
        }
        if name == "FUNCNAME" {
            return (!self.func_stack.is_empty())
                .then(|| self.func_stack.iter().rev().cloned().collect());
        }
        if let Some(arr) = self.array(name) {
            return Some(arr.values());
        }
        self.var(name).map(|v| vec![v.to_owned()])
    }

    /// All keys/indices of `name` for `${!name[@]}` / `${!name[*]}`.
    pub(crate) fn array_keys(&self, name: &str) -> Vec<String> {
        if name == "PIPESTATUS" {
            return (0..self.effective_pipestatus().len())
                .map(|i| i.to_string())
                .collect();
        }
        if name == "FUNCNAME" {
            return (0..self.func_stack.len()).map(|i| i.to_string()).collect();
        }
        if let Some(arr) = self.array(name) {
            return arr.keys();
        }
        if self.var(name).is_some() {
            vec!["0".to_owned()]
        } else {
            Vec::new()
        }
    }

    /// Whether a variable or array element specification (like `x` or `arr[k]`)
    /// is currently set (for `test -v` and `[[ -v ... ]]`).
    #[must_use]
    pub fn is_set_spec(&self, spec: &str) -> bool {
        if let Some((name, rest)) = spec.split_once('[')
            && let Some(key) = rest.strip_suffix(']')
            && !name.is_empty()
        {
            if name == "PIPESTATUS" || name == "FUNCNAME" {
                return key
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .is_some_and(|i| self.get_indexed_elem(name, i).is_some());
            }
            return match self.array(name) {
                Some(ArrayKind::Assoc(m)) => m.contains_key(key),
                Some(ArrayKind::Indexed(_)) => key
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .is_some_and(|i| self.get_indexed_elem(name, i).is_some()),
                None => key == "0" && self.var(name).is_some(),
            };
        }
        if spec == "PIPESTATUS" {
            return true;
        }
        if spec == "FUNCNAME" {
            return !self.func_stack.is_empty();
        }
        self.var(spec).is_some() || self.array(spec).is_some_and(|a| !a.is_empty())
    }

    /// Resolves a parameter without allocating when the value is stored in state.
    pub(crate) fn lookup_cow(&self, name: &str) -> Option<Cow<'_, str>> {
        let first = *name.as_bytes().first()?;
        if first.is_ascii_alphabetic() || first == b'_' {
            match name {
                "LINENO" => return Some(Cow::Owned(self.lineno.to_string())),
                "SECONDS" => return Some(Cow::Owned(self.seconds().to_string())),
                "PPID" => {
                    let ppid = rustix::process::getppid().map_or(0, Pid::as_raw_pid);
                    return Some(Cow::Owned(ppid.to_string()));
                }
                "UID" => return Some(Cow::Owned(rustix::process::getuid().as_raw().to_string())),
                "EUID" => {
                    return Some(Cow::Owned(rustix::process::geteuid().as_raw().to_string()));
                }
                "PIPESTATUS" => {
                    return self
                        .effective_pipestatus()
                        .first()
                        .map(|s| Cow::Owned(s.to_string()));
                }
                "FUNCNAME" => {
                    return self.func_stack.last().map(|s| Cow::Borrowed(s.as_str()));
                }
                "_" => return Some(Cow::Borrowed(self.last_arg.as_str())),
                _ => {}
            }
            if let Some(v) = self.var(name) {
                return Some(Cow::Borrowed(v));
            }
            if let Some(arr) = self.array(name) {
                return match arr {
                    ArrayKind::Indexed(m) => m.get(&0).map(|s| Cow::Borrowed(s.as_str())),
                    ArrayKind::Assoc(m) => m.get("0").map(|s| Cow::Borrowed(s.as_str())),
                };
            }
            return match name {
                "RANDOM" => Some(Cow::Owned(random().to_string())),
                "OSTYPE" => Some(Cow::Borrowed("darwin")),
                _ => None,
            };
        }
        match name {
            "?" => Some(Cow::Owned(self.last_status.to_string())),
            "$" => Some(Cow::Owned(std::process::id().to_string())),
            "#" => Some(Cow::Owned(self.positional.len().to_string())),
            "@" | "*" => Some(Cow::Owned(self.positional.join(" "))),
            "!" => self.last_bg.map(|p| Cow::Owned(p.to_string())),
            "-" => Some(Cow::Owned(self.options.flags())),
            "0" => Some(Cow::Borrowed(self.arg0.as_str())),
            _ if first.is_ascii_digit() && name.bytes().all(|b| b.is_ascii_digit()) => name
                .parse::<usize>()
                .ok()
                .and_then(|i| self.positional.get(i.checked_sub(1)?))
                .map(|s| Cow::Borrowed(s.as_str())),
            _ => self.var(name).map(Cow::Borrowed),
        }
    }

    /// Resolves a parameter, including the specials `?`, `$`, `#`, `@`,
    /// `*`, `!`, `-`, `0`, `_`, the positional parameters, `RANDOM`, `LINENO`,
    /// `SECONDS`, `PPID`, `UID`, `EUID`, `OSTYPE`, and `FUNCNAME`.
    #[must_use]
    pub fn lookup(&self, name: &str) -> Option<String> {
        self.lookup_cow(name).map(Cow::into_owned)
    }

    /// Home directory from `HOME`.
    #[must_use]
    pub fn home(&self) -> Option<String> {
        self.var("HOME").map(str::to_owned)
    }

    /// All aliases, sorted by name.
    #[must_use]
    pub fn aliases(&self) -> &BTreeMap<String, String> {
        &self.aliases
    }

    /// Defines or replaces an alias.
    pub fn set_alias(&mut self, name: impl Into<String>, value: impl Into<String>) {
        Arc::make_mut(&mut self.aliases).insert(name.into(), value.into());
    }

    /// Removes an alias, returning whether it existed.
    pub fn remove_alias(&mut self, name: &str) -> bool {
        Arc::make_mut(&mut self.aliases).remove(name).is_some()
    }

    /// Removes all aliases.
    pub fn clear_aliases(&mut self) {
        Arc::make_mut(&mut self.aliases).clear();
    }

    /// Exit status of the last command (`$?`).
    #[must_use]
    pub fn last_status(&self) -> i32 {
        self.last_status
    }

    /// Sets the exit status of the last command.
    pub fn set_last_status(&mut self, status: i32) {
        self.last_status = status;
        self.pipe_statuses = None;
    }

    /// Records the per-stage exit statuses of the most recent pipeline
    /// (`${PIPESTATUS[@]}`).
    pub(crate) fn set_pipe_statuses(&mut self, statuses: Vec<i32>) {
        self.pipe_statuses = Some(statuses);
    }

    /// History entries, oldest first.
    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Appends a history entry, skipping empty lines and consecutive duplicates.
    pub fn push_history(&mut self, line: &str) {
        if line.is_empty() || self.history.last().is_some_and(|l| l == line) {
            return;
        }
        let history = Arc::make_mut(&mut self.history);
        if history.len() >= HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(line.to_owned());
    }

    /// Removes all history entries.
    pub fn clear_history(&mut self) {
        Arc::make_mut(&mut self.history).clear();
    }
}

/// A number in `0..32768` from the clock, for `$RANDOM`.
fn random() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut x = nanos ^ std::process::id().rotate_left(16) ^ 0x9e37_79b9;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x % 32768
}
