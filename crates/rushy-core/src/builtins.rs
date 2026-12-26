//! Built-in commands executed inside the shell process.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rustix::fs::Mode;
use rustix::process::{
    Signal, kill_current_process_group, kill_process, kill_process_group,
    test_kill_current_process_group, test_kill_process, test_kill_process_group,
};

use crate::exec::{drain_readers, exit_code};
use crate::jobs::{JobInfo, JobState, JobTable, WaitOutcome};
use crate::parser::is_var_name;
use crate::state::{ArrayKind, SET_OPTIONS, SHOPT_OPTIONS, ShellState, parse_signal};
use crate::test::{self, Tok};

/// Built-in command names with one-line usage descriptions.
///
/// Kept sorted alphabetically for binary search in [`is_builtin`].
pub const BUILTINS: &[(&str, &str)] = &[
    (".", "run a file in this shell: . file [args]"),
    (":", "do nothing and succeed"),
    ("[", "test an expression: [ expr ]"),
    ("alias", "define or list aliases: alias [name[=value] ...]"),
    ("bg", "resume a job in the background: bg [%job]"),
    ("break", "leave a loop: break [n]"),
    (
        "builtin",
        "run a built-in, not a function: builtin name [args]",
    ),
    ("cd", "change directory: cd [dir|-]"),
    (
        "command",
        "run a command, not a function: command [-v|-V] name [args]",
    ),
    ("continue", "start the next loop pass: continue [n]"),
    (
        "declare",
        "declare variables and attributes: declare [-aAirxgp] [name[=value] ...]",
    ),
    ("dirs", "show the directory stack: dirs [-c|-p|-v]"),
    (
        "disown",
        "forget or protect a job: disown [-ahr] [%job ...]",
    ),
    ("echo", "print arguments: echo [-neE] [arg ...]"),
    ("eval", "run arguments as a command: eval [arg ...]"),
    (
        "exec",
        "replace the shell or apply redirections: exec [command [args]]",
    ),
    ("exit", "exit the shell: exit [status]"),
    ("export", "set or list variables: export [NAME[=value] ...]"),
    ("false", "do nothing and fail"),
    ("fg", "resume a job and wait for it: fg [%job]"),
    ("getopts", "parse options: getopts optstring name [arg ...]"),
    (
        "hash",
        "remember or forget command paths: hash [-r|-d] [name ...]",
    ),
    ("help", "list built-in commands: help [name ...]"),
    ("history", "list or clear history: history [-c] [count]"),
    ("jobs", "list background jobs: jobs [-lprs] [%job ...]"),
    (
        "kill",
        "signal jobs or processes: kill [-SIGNAL] %job|pid ...",
    ),
    ("let", "evaluate arithmetic: let expr ..."),
    (
        "local",
        "make function variables: local [-aAirx] NAME[=value] ...",
    ),
    ("popd", "leave a pushed directory: popd [+N]"),
    (
        "printf",
        "print formatted text: printf [-v var] format [args]",
    ),
    ("pushd", "push a directory and change to it: pushd [dir|+N]"),
    ("pwd", "print the working directory"),
    (
        "read",
        "read a line into variables: read [-rs] [-p prompt] [-d delim] [-n chars] [-t secs] [-a arr] [name ...]",
    ),
    (
        "readonly",
        "make variables read-only: readonly [NAME[=value] ...]",
    ),
    ("return", "return from a function: return [status]"),
    (
        "set",
        "set options or positional parameters: set [-euxfCn] [-o name] [--] [args]",
    ),
    ("shift", "shift positional parameters: shift [n]"),
    ("shopt", "set shell options: shopt [-s|-u|-q|-p] [name ...]"),
    ("source", "run a file in this shell: source file [args]"),
    ("test", "test an expression: test expr"),
    (
        "trap",
        "run a command on a signal or exit: trap [-lp] [command] [signal ...]",
    ),
    ("true", "do nothing and succeed"),
    ("type", "describe commands: type [-afptP] name ..."),
    (
        "typeset",
        "declare variables and attributes: typeset [-aAirxgp] [name[=value] ...]",
    ),
    ("ulimit", "show resource limits: ulimit [-a|-n|...]"),
    ("umask", "show or set the file mode mask: umask [-S] [mode]"),
    ("unalias", "remove aliases: unalias [-a] name ..."),
    (
        "unset",
        "remove variables or functions: unset [-fv] NAME ...",
    ),
    ("wait", "wait for jobs: wait [-n] [%job|pid ...]"),
    ("which", "locate commands: which [-a] name ..."),
];

/// Reserved words, for `type`.
pub const KEYWORDS: &[&str] = &[
    "!", "[[", "]]", "{", "}", "case", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

const SIGNALS: &[(u32, &str)] = &[
    (1, "HUP"),
    (2, "INT"),
    (3, "QUIT"),
    (4, "ILL"),
    (5, "TRAP"),
    (6, "ABRT"),
    (8, "FPE"),
    (9, "KILL"),
    (10, "BUS"),
    (11, "SEGV"),
    (12, "SYS"),
    (13, "PIPE"),
    (14, "ALRM"),
    (15, "TERM"),
    (16, "URG"),
    (17, "STOP"),
    (18, "TSTP"),
    (19, "CONT"),
    (20, "CHLD"),
    (21, "TTIN"),
    (22, "TTOU"),
    (28, "WINCH"),
    (30, "USR1"),
    (31, "USR2"),
];

/// Whether `name` is a built-in command.
#[must_use]
pub fn is_builtin(name: &str) -> bool {
    BUILTINS.binary_search_by_key(&name, |(n, _)| *n).is_ok()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub(crate) status: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit: Option<i32>,
}

impl Output {
    pub(crate) fn out(stdout: String) -> Self {
        Self {
            stdout,
            ..Self::default()
        }
    }

    pub(crate) fn status(status: i32) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    pub(crate) fn fail(status: i32, msg: impl Into<String>) -> Self {
        let mut res = Self::default();
        res.error(status, msg);
        res
    }

    pub(crate) fn error(&mut self, status: i32, msg: impl Into<String>) {
        self.status = status;
        self.stderr.push_str(&msg.into());
        self.stderr.push('\n');
    }
}

pub(crate) fn run_sync(
    name: &str,
    args: &[String],
    state: &mut ShellState,
    jobs: &mut JobTable,
) -> Option<Output> {
    Some(match name {
        ":" | "true" => Output::default(),
        "false" => Output::status(1),
        "alias" => alias(args, state),
        "bg" => bg(args, jobs),
        "declare" | "typeset" => declare_cmd(args, state, false),
        "dirs" => dirs(args, state),
        "disown" => disown(args, jobs),
        "echo" => echo(args),
        "exit" => exit(args, state),
        "export" => export(args, state),
        "getopts" => getopts(args, state),
        "hash" => hash_cmd(args, state),
        "let" => let_cmd(args, state),
        "readonly" => readonly(args, state),
        "help" => help(args),
        "history" => history(args, state),
        "jobs" => list_jobs(args, jobs),
        "kill" => kill(args, jobs),
        "printf" => printf(args, state),
        "pwd" if physical_flag(args) => match std::fs::canonicalize(state.cwd()) {
            Ok(p) => Output::out(format!("{}\n", p.display())),
            Err(e) => Output::fail(1, format!("pwd: {e}")),
        },
        "pwd" => Output::out(format!("{}\n", state.cwd().display())),
        "set" => set(args, state),
        "shift" => shift(args, state),
        "shopt" => shopt(args, state),
        "test" => test_cmd(args, state),
        "[" => match args.split_last() {
            Some((last, rest)) if last == "]" => test_cmd(rest, state),
            _ => Output::fail(2, "[: missing `]'"),
        },
        "trap" => trap(args, state),
        "type" => type_cmd(args, state),
        "umask" => umask(args, state),
        "unalias" => unalias(args, state),
        "unset" => unset(args, state),
        "which" => which(args, state),
        _ => return None,
    })
}

pub(crate) async fn run(
    name: &str,
    args: &[String],
    state: &mut ShellState,
    jobs: &mut JobTable,
) -> Output {
    if let Some(out) = run_sync(name, args, state, jobs) {
        return out;
    }
    match name {
        "cd" => cd(args, state).await,
        "fg" => fg(args, state, jobs).await,
        "popd" => popd(args, state).await,
        "pushd" => pushd(args, state).await,
        "ulimit" => ulimit(args, state).await,
        "wait" => wait(args, jobs).await,
        _ => Output::fail(127, format!("xsh: {name}: not a built-in")),
    }
}

pub(crate) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Quotes `value` only when the shell would read it differently.
pub(crate) fn quote_if_needed(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%^".contains(c))
    {
        value.to_owned()
    } else {
        quote(value)
    }
}

/// Resolves `.` and `..` in an absolute path by text, the way `cd -L`
/// does: `/tmp/..` is `/` even when `/tmp` is a symbolic link.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Changes to `target`; returns the new directory. A logical change keeps
/// symbolic links in the path (as `cd` and `cd -L` do); a physical one
/// (`cd -P`) resolves them.
async fn change_dir(
    target: &str,
    state: &mut ShellState,
    physical: bool,
) -> Result<PathBuf, String> {
    let joined = state.resolve(target);
    let dir = if physical {
        match tokio::fs::canonicalize(&joined).await {
            Ok(d) => d,
            Err(e) => return Err(format!("cd: {target}: {e}")),
        }
    } else {
        normalize(&joined)
    };
    match tokio::fs::metadata(&dir).await {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("cd: {target}: not a directory")),
        Err(e) => return Err(format!("cd: {target}: {e}")),
    }
    if let Err(e) = rustix::fs::access(&dir, rustix::fs::Access::EXEC_OK) {
        return Err(format!("cd: {target}: {}", std::io::Error::from(e)));
    }
    let old = state.cwd().display().to_string();
    state.set_env("OLDPWD", old);
    state.set_env("PWD", dir.display().to_string());
    state.set_cwd(dir.clone());
    Ok(dir)
}

/// Whether the last of `-L` and `-P` in `args` is `-P`.
fn physical_flag(args: &[String]) -> bool {
    args.iter()
        .rev()
        .find(|a| *a == "-L" || *a == "-P")
        .is_some_and(|a| a == "-P")
}

fn via_cdpath(target: &str, state: &ShellState) -> Option<String> {
    if Path::new(target).is_absolute()
        || target.starts_with("./")
        || target.starts_with("../")
        || target == "."
        || target == ".."
    {
        return None;
    }
    state.cdpath().into_iter().find_map(|base| {
        let base = if base.is_empty() {
            ".".to_owned()
        } else {
            base
        };
        let cand = state.resolve(&base).join(target);
        cand.is_dir().then(|| cand.display().to_string())
    })
}

async fn cd(args: &[String], state: &mut ShellState) -> Output {
    let mut physical = false;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-L" => physical = false,
            "-P" => physical = true,
            "--" => {
                i += 1;
                break;
            }
            _ => break,
        }
        i += 1;
    }
    let rest = args.get(i..).unwrap_or_default();
    if rest.len() > 1 {
        return Output::fail(1, "cd: too many arguments");
    }
    let dash = rest.first().is_some_and(|a| a == "-");
    let target = match rest.first() {
        Some(_) if dash => state.var("OLDPWD").map(str::to_owned),
        Some(a) => Some(a.clone()),
        None => state.home(),
    };
    let Some(target) = target else {
        return Output::fail(
            1,
            if dash {
                "cd: OLDPWD not set"
            } else {
                "cd: HOME not set"
            },
        );
    };
    let found = if state.resolve(&target).is_dir() {
        None
    } else {
        via_cdpath(&target, state)
    };
    let print = dash || found.is_some();
    match change_dir(found.as_deref().unwrap_or(&target), state, physical).await {
        Ok(dir) => Output::out(if print {
            format!("{}\n", dir.display())
        } else {
            String::new()
        }),
        Err(e) => Output::fail(1, e),
    }
}

fn tilde_path(path: &Path, state: &ShellState) -> String {
    match state.home().filter(|h| !h.is_empty()) {
        Some(h) => match path.strip_prefix(&h) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        None => path.display().to_string(),
    }
}

fn stack(state: &ShellState) -> Vec<PathBuf> {
    std::iter::once(state.cwd().to_path_buf())
        .chain(state.dirs().iter().cloned())
        .collect()
}

fn show_dirs(state: &ShellState) -> String {
    let parts: Vec<String> = stack(state).iter().map(|p| tilde_path(p, state)).collect();
    format!("{}\n", parts.join(" "))
}

fn dirs(args: &[String], state: &mut ShellState) -> Output {
    match args.first().map(String::as_str) {
        None => Output::out(show_dirs(state)),
        Some("-c") => {
            state.dirs_mut().clear();
            Output::default()
        }
        Some("-p") => Output::out(stack(state).iter().fold(String::new(), |mut s, p| {
            let _ = writeln!(s, "{}", tilde_path(p, state));
            s
        })),
        Some("-v") => Output::out(stack(state).iter().enumerate().fold(
            String::new(),
            |mut s, (i, p)| {
                let _ = writeln!(s, "{i:>2}  {}", tilde_path(p, state));
                s
            },
        )),
        Some(a) => Output::fail(2, format!("dirs: {a}: invalid option")),
    }
}

fn stack_index(arg: &str, len: usize) -> Option<usize> {
    let n: usize = arg.strip_prefix('+')?.parse().ok()?;
    (n < len).then_some(n)
}

async fn pushd(args: &[String], state: &mut ShellState) -> Output {
    let mut all = stack(state);
    let target = match args.first() {
        None => {
            if all.len() < 2 {
                return Output::fail(1, "pushd: no other directory");
            }
            all.swap(0, 1);
            None
        }
        Some(a) if a.starts_with('+') => {
            let Some(n) = stack_index(a, all.len()) else {
                return Output::fail(1, format!("pushd: {a}: directory stack index out of range"));
            };
            all.rotate_left(n);
            None
        }
        Some(a) => Some(a.clone()),
    };
    let old = state.cwd().to_path_buf();
    let dest = match &target {
        Some(t) => t.clone(),
        None => all
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    };
    if let Err(e) = change_dir(&dest, state, false).await {
        return Output::fail(1, e.replacen("cd:", "pushd:", 1));
    }
    let rest: Vec<PathBuf> = if target.is_some() {
        std::iter::once(old)
            .chain(state.dirs().iter().cloned())
            .collect()
    } else {
        all.into_iter().skip(1).collect()
    };
    *state.dirs_mut() = rest;
    Output::out(show_dirs(state))
}

async fn popd(args: &[String], state: &mut ShellState) -> Output {
    if state.dirs().is_empty() {
        return Output::fail(1, "popd: directory stack empty");
    }
    match args.first() {
        Some(a) if a.starts_with('+') => {
            let len = state.dirs().len() + 1;
            match stack_index(a, len) {
                Some(0) | None => {
                    Output::fail(1, format!("popd: {a}: directory stack index out of range"))
                }
                Some(n) => {
                    state.dirs_mut().remove(n - 1);
                    Output::out(show_dirs(state))
                }
            }
        }
        Some(a) => Output::fail(2, format!("popd: {a}: invalid argument")),
        None => {
            let next = state.dirs_mut().remove(0);
            match change_dir(&next.display().to_string(), state, false).await {
                Ok(_) => Output::out(show_dirs(state)),
                Err(e) => Output::fail(1, e.replacen("cd:", "popd:", 1)),
            }
        }
    }
}

fn exit(args: &[String], state: &ShellState) -> Output {
    let code = match args.first().map(|a| (a, a.parse::<i32>())) {
        None => state.last_status(),
        Some((_, Ok(c))) => c & 0xff,
        Some((a, Err(_))) => {
            let mut res = Output::fail(2, format!("exit: {a}: numeric argument required"));
            res.exit = Some(2);
            return res;
        }
    };
    Output {
        status: code,
        exit: Some(code),
        ..Output::default()
    }
}

/// `export [-n] [-p] [NAME[=value] ...]`. `-n` removes the export mark.
fn export(args: &[String], state: &mut ShellState) -> Output {
    let unexport = args.iter().any(|a| a == "-n");
    let names: Vec<&String> = args.iter().filter(|a| *a != "-n" && *a != "-p").collect();
    if names.is_empty() {
        let mut out = String::new();
        let vars = state.merged_vars();
        for (k, v) in &vars {
            if state.is_exported(k) {
                let _ = writeln!(out, "export {k}={}", quote(v));
            }
        }
        return Output::out(out);
    }
    let mut res = Output::default();
    for a in names {
        let (name, value) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(n, v)| (n, Some(v)));
        if !is_var_name(name) {
            res.error(1, format!("export: `{a}`: not a valid identifier"));
            continue;
        }
        if let Some(v) = value {
            if state.is_readonly(name) {
                res.error(1, format!("export: {name}: readonly variable"));
                continue;
            }
            state.set_var(name, v);
        }
        state.set_exported(name, !unexport);
    }
    res
}

fn split_array_spec(spec: &str) -> Option<(&str, &str)> {
    let (name, rest) = spec.split_once('[')?;
    let key = rest.strip_suffix(']')?;
    (is_var_name(name) && !key.is_empty()).then_some((name, key))
}

fn unset(args: &[String], state: &mut ShellState) -> Output {
    let mut res = Output::default();
    let mut funcs = false;
    for a in args {
        match a.as_str() {
            "-f" => funcs = true,
            "-v" => funcs = false,
            _ if funcs => {
                state.remove_function(a);
            }
            _ => {
                if let Some((name, raw_key)) = split_array_spec(a) {
                    if state.is_readonly(name) {
                        res.error(1, format!("unset: {name}: cannot unset: readonly variable"));
                        continue;
                    }
                    let key = if matches!(state.array(name), Some(ArrayKind::Assoc(_))) {
                        raw_key.to_owned()
                    } else if raw_key == "@" || raw_key == "*" {
                        state.unset_var(name);
                        continue;
                    } else {
                        match crate::arith::eval(raw_key, state) {
                            Ok(n) => n.to_string(),
                            Err(e) => {
                                res.error(1, format!("unset: {a}: {e}"));
                                continue;
                            }
                        }
                    };
                    state.unset_array_elem(name, &key);
                } else if state.is_readonly(a) {
                    res.error(1, format!("unset: {a}: cannot unset: readonly variable"));
                } else if is_var_name(a) {
                    if state.var(a).is_none() && state.array(a).is_none() {
                        state.remove_function(a);
                    }
                    state.unset_var(a);
                } else {
                    res.error(1, format!("unset: `{a}`: not a valid identifier"));
                }
            }
        }
    }
    res
}

/// `readonly [-p] [NAME[=value] ...]`.
fn readonly(args: &[String], state: &mut ShellState) -> Output {
    let names: Vec<&String> = args.iter().filter(|a| *a != "-p").collect();
    if names.is_empty() {
        let mut out = String::new();
        for k in state.readonly_names() {
            match state.var(k) {
                Some(v) => {
                    let _ = writeln!(out, "readonly {k}={}", quote(v));
                }
                None => {
                    let _ = writeln!(out, "readonly {k}");
                }
            }
        }
        return Output::out(out);
    }
    let mut res = Output::default();
    for a in names {
        let (name, value) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(n, v)| (n, Some(v)));
        if !is_var_name(name) {
            res.error(1, format!("readonly: `{a}`: not a valid identifier"));
            continue;
        }
        if let Some(v) = value {
            if state.is_readonly(name) {
                res.error(1, format!("readonly: {name}: readonly variable"));
                continue;
            }
            state.set_var(name, v);
        }
        state.set_readonly(name);
    }
    res
}

fn format_decl(name: &str, state: &ShellState) -> Option<String> {
    let mut flags = String::new();
    let arr = state.array(name);
    let val = state.var(name);
    if arr.is_none() && val.is_none() {
        return None;
    }
    match arr {
        Some(ArrayKind::Indexed(_)) => flags.push('a'),
        Some(ArrayKind::Assoc(_)) => flags.push('A'),
        None => {}
    }
    if state.is_integer(name) {
        flags.push('i');
    }
    if state.is_readonly(name) {
        flags.push('r');
    }
    if state.is_exported(name) {
        flags.push('x');
    }
    let flag_str = if flags.is_empty() {
        "--".to_owned()
    } else {
        format!("-{flags}")
    };
    match arr {
        Some(ArrayKind::Indexed(m)) => {
            let elems: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("[{k}]={}", quote(v)))
                .collect();
            Some(format!("declare {flag_str} {name}=({})", elems.join(" ")))
        }
        Some(ArrayKind::Assoc(m)) => {
            let elems: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("[{}]={}", quote(k), quote(v)))
                .collect();
            Some(format!("declare {flag_str} {name}=({})", elems.join(" ")))
        }
        None => val.map(|v| format!("declare {flag_str} {name}={}", quote(v))),
    }
}

/// `declare` / `typeset [-aAirxgp] [name[=value] ...]`.
#[allow(clippy::too_many_lines)]
pub(crate) fn declare_cmd(args: &[String], state: &mut ShellState, in_func: bool) -> Output {
    let (mut indexed, mut assoc, mut global, mut print) = (false, false, false, false);
    let (mut int_opt, mut exp_opt, mut ro) = (None, None, false);
    let mut items = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" {
            items.extend(
                args.get(i + 1..)
                    .unwrap_or_default()
                    .iter()
                    .map(String::as_str),
            );
            break;
        }
        if (a.starts_with('-') || a.starts_with('+')) && a.len() >= 2 && items.is_empty() {
            let on = a.starts_with('-');
            for c in a.chars().skip(1) {
                match c {
                    'a' if on => indexed = true,
                    'A' if on => assoc = true,
                    'i' => int_opt = Some(on),
                    'r' if on => ro = true,
                    'x' => exp_opt = Some(on),
                    'g' if on => global = true,
                    'p' if on => print = true,
                    _ => return Output::fail(2, format!("declare: {a}: invalid option")),
                }
            }
            i += 1;
            continue;
        }
        items.push(a.as_str());
        i += 1;
    }
    if print
        || (items.is_empty() && !indexed && !assoc && int_opt.is_none() && exp_opt.is_none() && !ro)
    {
        let mut res = Output::default();
        if items.is_empty() {
            let mut names: std::collections::BTreeSet<String> =
                state.merged_vars().into_keys().collect();
            names.extend(state.merged_arrays().into_keys());
            for name in names {
                if let Some(line) = format_decl(&name, state) {
                    let _ = writeln!(res.stdout, "{line}");
                }
            }
        } else {
            for name in items {
                match format_decl(name, state) {
                    Some(line) => {
                        let _ = writeln!(res.stdout, "{line}");
                    }
                    None => res.error(1, format!("declare: {name}: not found")),
                }
            }
        }
        return res;
    }
    let mut res = Output::default();
    for item in items {
        let (lhs, append, rhs) = if let Some((l, r)) = item.split_once("+=") {
            (l, true, Some(r))
        } else if let Some((l, r)) = item.split_once('=') {
            (l, false, Some(r))
        } else {
            (item, false, None)
        };
        let (name, key_opt) = if let Some((n, k)) = split_array_spec(lhs) {
            (n, Some(k))
        } else {
            (lhs, None)
        };
        if !is_var_name(name) {
            res.error(1, format!("declare: `{item}': not a valid identifier"));
            continue;
        }
        if in_func && !global {
            state.make_local(name);
            if rhs.is_none() && !indexed && !assoc && state.var(name).is_none() {
                state.clear_var(name);
            }
        }
        if indexed {
            state.ensure_indexed_array(name);
        } else if assoc {
            state.ensure_assoc_array(name);
        }
        if let Some(on) = int_opt {
            state.set_integer(name, on);
        }
        if let Some(on) = exp_opt {
            state.set_exported(name, on);
        }
        if let Some(raw_val) = rhs {
            if state.is_readonly(name) {
                res.error(1, format!("declare: {name}: readonly variable"));
                continue;
            }
            let val = if state.is_integer(name) {
                if append {
                    let cur = crate::arith::eval(name, state).unwrap_or(0);
                    match crate::arith::eval(raw_val, state) {
                        Ok(n) => cur.wrapping_add(n).to_string(),
                        Err(e) => {
                            res.error(1, format!("declare: {e}"));
                            continue;
                        }
                    }
                } else {
                    match crate::arith::eval(raw_val, state) {
                        Ok(n) => n.to_string(),
                        Err(e) => {
                            res.error(1, format!("declare: {e}"));
                            continue;
                        }
                    }
                }
            } else {
                raw_val.to_owned()
            };
            if let Some(k) = key_opt {
                if matches!(state.array(name), Some(ArrayKind::Assoc(_))) {
                    let next = if append && !state.is_integer(name) {
                        format!("{}{val}", state.get_assoc_elem(name, k).unwrap_or_default())
                    } else {
                        val
                    };
                    state.set_assoc_elem(name, k.to_owned(), next);
                } else {
                    match crate::arith::eval(k, state).and_then(|n| {
                        usize::try_from(n).map_err(|_| format!("{name}: bad array subscript"))
                    }) {
                        Ok(idx) => {
                            let next = if append && !state.is_integer(name) {
                                format!(
                                    "{}{val}",
                                    state
                                        .get_indexed_elem(name, i64::try_from(idx).unwrap_or(0))
                                        .unwrap_or_default()
                                )
                            } else {
                                val
                            };
                            state.set_indexed_elem(name, idx, next);
                        }
                        Err(e) => {
                            res.error(1, format!("declare: {e}"));
                            continue;
                        }
                    }
                }
            } else if append && !state.is_integer(name) {
                state.append_var_str(name, &val);
            } else {
                state.set_var_str(name, &val);
            }
        }
        if ro {
            state.set_readonly(name);
        }
    }
    res
}

/// `hash [-r] [-d name ...] [name ...]`: command path cache control.
fn hash_cmd(args: &[String], state: &mut ShellState) -> Output {
    if args.is_empty() {
        let mut entries: Vec<(&String, &PathBuf)> = state.hash_entries().collect();
        if entries.is_empty() {
            return Output::out("hash: hash table empty\n".to_owned());
        }
        entries.sort_by_key(|(a, _)| *a);
        let mut out = String::new();
        for (name, path) in entries {
            let _ = writeln!(out, "{name}={}", path.display());
        }
        return Output::out(out);
    }
    let mut delete = false;
    let mut clear = false;
    let mut names = Vec::new();
    for a in args {
        match a.as_str() {
            "-r" => clear = true,
            "-d" => delete = true,
            "-l" | "-t" => {}
            s if s.starts_with('-') && names.is_empty() => {
                return Output::fail(2, format!("hash: {s}: invalid option"));
            }
            _ => names.push(a.as_str()),
        }
    }
    if clear {
        state.hash_clear();
        if names.is_empty() {
            return Output::default();
        }
    }
    let mut res = Output::default();
    if delete {
        for n in names {
            if !state.hash_remove(n) {
                res.error(1, format!("hash: {n}: not found"));
            }
        }
        return res;
    }
    for n in names {
        if is_builtin(n) {
            continue;
        }
        match find_program_first(n, state) {
            Some(p) => state.hash_insert(n.to_owned(), p),
            None => res.error(1, format!("hash: {n}: not found")),
        }
    }
    res
}

/// `let expr ...`: evaluates each arithmetic expression; fails when the
/// last one is 0.
fn let_cmd(args: &[String], state: &mut ShellState) -> Output {
    if args.is_empty() {
        return Output::fail(2, "let: expression expected");
    }
    let mut last = 0;
    for a in args {
        match crate::arith::eval(a, state) {
            Ok(v) => last = v,
            Err(e) => return Output::fail(1, format!("xsh: let: {e}")),
        }
    }
    Output::status(i32::from(last == 0))
}

/// `getopts optstring name [arg ...]`: parses the next option from `arg`s
/// (or the positional parameters) and advances `OPTIND`.
fn getopts(args: &[String], state: &mut ShellState) -> Output {
    let [spec, name, rest @ ..] = args else {
        return Output::fail(2, "getopts: usage: getopts optstring name [arg ...]");
    };
    if !is_var_name(name) {
        return Output::fail(2, format!("getopts: `{name}`: not a valid identifier"));
    }
    for ro in [name.as_str(), "OPTIND", "OPTARG"] {
        if state.is_readonly(ro) {
            return Output::fail(1, format!("getopts: {ro}: readonly variable"));
        }
    }
    let words: Vec<String> = if rest.is_empty() {
        state.positional().to_vec()
    } else {
        rest.to_vec()
    };
    let silent = spec.starts_with(':');
    let spec: Vec<char> = spec.trim_start_matches(':').chars().collect();
    let mut ind = state
        .var("OPTIND")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let (seen, mut offset) = state.getopts_pos();
    if seen != ind {
        offset = 0;
    }
    let finish = |state: &mut ShellState, ind: usize, offset: usize| {
        state.set_var("OPTIND", ind.to_string());
        state.set_getopts_pos(ind, offset);
    };
    let word: Vec<char> = match words.get(ind - 1) {
        Some(w) if offset > 0 => w.chars().collect(),
        Some(w) if w.len() > 1 && w.starts_with('-') && w != "--" => {
            offset = 1;
            w.chars().collect()
        }
        other => {
            if other.is_some_and(|w| w == "--") {
                ind += 1;
            }
            state.set_var(name.clone(), "?");
            state.unset_var("OPTARG");
            finish(state, ind, 0);
            return Output::status(1);
        }
    };
    let Some(&c) = word.get(offset) else {
        // The saved offset is past this word; move on to the next one.
        finish(state, ind + 1, 0);
        return getopts(args, state);
    };
    offset += 1;
    let at_end = offset >= word.len();
    let mut res = Output::default();
    let opt = c.to_string();
    match spec.iter().position(|&s| s == c && s != ':') {
        None => {
            state.set_var(name.clone(), "?");
            if silent {
                state.set_var("OPTARG", opt);
            } else {
                state.unset_var("OPTARG");
                res.stderr = format!("xsh: getopts: illegal option -- {c}\n");
            }
        }
        Some(i) if spec.get(i + 1) == Some(&':') => {
            if !at_end {
                let value: String = word.get(offset..).unwrap_or_default().iter().collect();
                state.set_var("OPTARG", value);
                state.set_var(name.clone(), opt);
            } else if let Some(value) = words.get(ind) {
                state.set_var("OPTARG", value.clone());
                state.set_var(name.clone(), opt);
                ind += 1;
            } else if silent {
                state.set_var(name.clone(), ":");
                state.set_var("OPTARG", opt);
            } else {
                state.set_var(name.clone(), "?");
                state.unset_var("OPTARG");
                res.stderr = format!("xsh: getopts: option requires an argument -- {c}\n");
            }
            // An option argument always ends the word.
            offset = word.len();
        }
        Some(_) => {
            state.set_var(name.clone(), opt);
            state.unset_var("OPTARG");
        }
    }
    if offset >= word.len() {
        ind += 1;
        offset = 0;
    }
    finish(state, ind, offset);
    res
}

fn valid_alias_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || "=/|&;<>'\"\\$`".contains(c))
}

fn alias(args: &[String], state: &mut ShellState) -> Output {
    if args.is_empty() || args.iter().all(|a| a == "-p") {
        let mut out = String::new();
        for (k, v) in state.aliases() {
            let _ = writeln!(out, "alias {k}={}", quote(v));
        }
        return Output::out(out);
    }
    let mut res = Output::default();
    for a in args {
        match a.split_once('=') {
            Some((name, value)) if valid_alias_name(name) => state.set_alias(name, value),
            Some((name, _)) => res.error(1, format!("alias: `{name}`: invalid alias name")),
            None => match state.aliases().get(a.as_str()) {
                Some(v) => {
                    let _ = writeln!(res.stdout, "alias {a}={}", quote(v));
                }
                None => res.error(1, format!("alias: {a}: not found")),
            },
        }
    }
    res
}

fn unalias(args: &[String], state: &mut ShellState) -> Output {
    if args.is_empty() {
        return Output::fail(2, "unalias: usage: unalias [-a] name ...");
    }
    let mut res = Output::default();
    for a in args {
        if a == "-a" {
            state.clear_aliases();
        } else if !state.remove_alias(a) {
            res.error(1, format!("unalias: {a}: not found"));
        }
    }
    res
}

fn history(args: &[String], state: &mut ShellState) -> Output {
    let count = match args.first().map(String::as_str) {
        Some("-c") => {
            state.clear_history();
            return Output::default();
        }
        Some(n) => match n.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Output::fail(2, format!("history: {n}: numeric argument required")),
        },
        None => usize::MAX,
    };
    let entries = state.history();
    let mut out = String::new();
    for (i, cmd) in entries
        .iter()
        .enumerate()
        .skip(entries.len().saturating_sub(count))
    {
        let _ = writeln!(out, "{:>5}  {cmd}", i + 1);
    }
    Output::out(out)
}

fn render_job(out: &mut String, job: &JobInfo, long: bool, pids_only: bool) {
    if pids_only {
        if let Some(pid) = job.pgid.or_else(|| job.pids.first().copied()) {
            let _ = writeln!(out, "{pid}");
        }
        return;
    }
    let state = match job.state {
        JobState::Running => "Running".to_owned(),
        JobState::Stopped => "Stopped".to_owned(),
        JobState::Done(0) => "Done".to_owned(),
        JobState::Done(c) => format!("Exit {c}"),
    };
    if long {
        let pid = job
            .pgid
            .or_else(|| job.pids.first().copied())
            .map_or_else(String::new, |p| p.to_string());
        let _ = writeln!(out, "[{}]  {pid:<6} {state:<10}{}", job.id, job.command);
    } else {
        let _ = writeln!(out, "[{}]  {state:<10}{}", job.id, job.command);
    }
}

fn list_jobs(args: &[String], jobs: &mut JobTable) -> Output {
    let (mut long, mut pids_only, mut running_only, mut stopped_only) =
        (false, false, false, false);
    let mut specs = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() >= 2 && specs.is_empty() {
            if a == "--" {
                continue;
            }
            for c in a.chars().skip(1) {
                match c {
                    'l' => long = true,
                    'p' => pids_only = true,
                    'r' => running_only = true,
                    's' => stopped_only = true,
                    _ => return Output::fail(2, format!("jobs: -{c}: invalid option")),
                }
            }
        } else {
            specs.push(a.as_str());
        }
    }
    let mut res = Output::default();
    let filter_ids: Option<Vec<usize>> = if specs.is_empty() {
        None
    } else {
        let mut ids = Vec::new();
        for s in specs {
            match jobs.resolve(Some(s)) {
                Some(id) => ids.push(id),
                None => res.error(1, format!("jobs: {s}: no such job")),
            }
        }
        Some(ids)
    };
    let mut all = jobs.reap();
    all.extend(jobs.list());
    all.sort_by_key(|j| j.id);
    for job in &all {
        if let Some(ids) = &filter_ids
            && !ids.contains(&job.id)
        {
            continue;
        }
        if running_only && !matches!(job.state, JobState::Running) {
            continue;
        }
        if stopped_only && !matches!(job.state, JobState::Stopped) {
            continue;
        }
        render_job(&mut res.stdout, job, long, pids_only);
    }
    res
}

/// Sends `SIGCONT` directly to a job's process group (or processes).
fn resume(jobs: &mut JobTable, id: usize) {
    let _ = jobs.signal_job(id, Some(Signal::CONT));
    jobs.set_running(id);
}

fn bg(args: &[String], jobs: &mut JobTable) -> Output {
    let Some(id) = jobs.resolve(args.first().map(String::as_str)) else {
        return Output::fail(1, "bg: no such job");
    };
    resume(jobs, id);
    Output::out(format!(
        "[{id}] {} &\n",
        jobs.command(id).unwrap_or_default()
    ))
}

/// Resumes a job in the foreground, transfers terminal control when job
/// control is active, and waits for it to finish or stop again.
async fn fg(args: &[String], state: &mut ShellState, jobs: &mut JobTable) -> Output {
    let Some(id) = jobs.resolve(args.first().map(String::as_str)) else {
        return Output::fail(1, "fg: no such job");
    };
    let cmd = jobs.command(id).unwrap_or_default();
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{cmd}");
        let _ = out.flush();
    }
    let pgid = jobs.pgid(id);
    let jc = state.job_control();
    let interactive = state.interactive();
    // Transfer terminal foreground before sending SIGCONT so a resumed job
    // that immediately reads/writes the terminal does not receive SIGTTIN/TTOU,
    // and hold the guard across `jobs.wait` so there is no ownership gap.
    let tty_guard = crate::jobs::TerminalGuard::transfer(jc, interactive, pgid);
    resume(jobs, id);
    let fgh = state.foreground();
    let waited = jobs.wait(id, &fgh, false, false).await;
    drop(tty_guard);
    match waited {
        Ok(Some(WaitOutcome::Stopped { command, status })) => {
            Output::fail(status, format!("\n[{id}]+  Stopped    {command}"))
        }
        Ok(Some(WaitOutcome::Finished { status, readers })) => {
            drain_readers(readers, state).await;
            Output::status(status)
        }
        Ok(None) => Output::fail(1, "fg: no such job"),
        Err(e) => Output::fail(1, format!("fg: {e}")),
    }
}

fn disown(args: &[String], jobs: &mut JobTable) -> Output {
    let (mut all, mut nohup, mut running_only) = (false, false, false);
    let mut specs: Vec<&str> = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() >= 2 && specs.is_empty() {
            if a == "--" {
                continue;
            }
            for c in a.chars().skip(1) {
                match c {
                    'a' => all = true,
                    'h' => nohup = true,
                    'r' => running_only = true,
                    _ => return Output::fail(2, format!("disown: -{c}: invalid option")),
                }
            }
        } else {
            specs.push(a.as_str());
        }
    }
    if all || (running_only && specs.is_empty()) {
        for id in jobs.ids() {
            if running_only && !jobs.is_running(id) {
                continue;
            }
            if nohup {
                jobs.set_nohup(id);
            } else {
                jobs.remove(id);
            }
        }
        return Output::default();
    }
    let targets: Vec<Option<&str>> = if specs.is_empty() {
        vec![None]
    } else {
        specs.into_iter().map(Some).collect()
    };
    let mut res = Output::default();
    for spec in targets {
        match jobs.resolve(spec) {
            Some(id) => {
                if running_only && !jobs.is_running(id) {
                    continue;
                }
                if nohup {
                    jobs.set_nohup(id);
                } else {
                    jobs.remove(id);
                }
            }
            None => res.error(
                1,
                format!("disown: {}: no such job", spec.unwrap_or("current")),
            ),
        }
    }
    res
}

/// `wait [-n] [%job|pid ...]`.
async fn wait(args: &[String], jobs: &mut JobTable) -> Output {
    let none = crate::ForegroundHandle::default();
    let mut any_mode = false;
    let mut targets = Vec::new();
    for a in args {
        if a == "-n" && targets.is_empty() {
            any_mode = true;
        } else if a == "--" && targets.is_empty() {
            // End of options.
        } else {
            targets.push(a.as_str());
        }
    }
    if any_mode {
        let filter = if targets.is_empty() {
            None
        } else {
            let mut ids = Vec::new();
            for a in &targets {
                let id = if a.starts_with('%') {
                    jobs.resolve(Some(a))
                } else {
                    a.parse::<u32>().ok().and_then(|pid| jobs.by_pid(pid))
                };
                if let Some(id) = id {
                    ids.push(id);
                }
            }
            Some(ids)
        };
        return match jobs.wait_any(filter.as_deref()).await {
            Ok(Some(code)) => Output::status(code),
            Ok(None) => Output::status(127),
            Err(e) => Output::fail(1, format!("wait: {e}")),
        };
    }
    if targets.is_empty() {
        for id in jobs.ids() {
            let _ = jobs.wait(id, &none, false, false).await;
        }
        return Output::default();
    }
    let mut res = Output::default();
    for a in targets {
        let id = if a.starts_with('%') {
            jobs.resolve(Some(a))
        } else {
            a.parse::<u32>().ok().and_then(|pid| jobs.by_pid(pid))
        };
        let Some(id) = id else {
            res.error(127, format!("wait: {a}: no such job"));
            continue;
        };
        match jobs.wait(id, &none, false, false).await {
            Ok(Some(
                WaitOutcome::Finished { status, .. } | WaitOutcome::Stopped { status, .. },
            )) => {
                res.status = status;
            }
            Ok(None) => res.error(127, format!("wait: {a}: no such job")),
            Err(e) => res.error(1, format!("wait: {e}")),
        }
    }
    res
}

async fn system(program: &str, args: &[String], state: &ShellState) -> Output {
    let res = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(state.env_vars())
        .current_dir(state.cwd())
        .output()
        .await;
    match res {
        Ok(o) => Output {
            status: exit_code(o.status),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            exit: None,
        },
        Err(e) => Output::fail(1, format!("{program}: {e}")),
    }
}

fn kill_list(arg: Option<&str>) -> Output {
    if let Some(arg) = arg {
        if let Ok(n) = arg.parse::<u32>() {
            let sig_num = if n > 128 { n - 128 } else { n };
            return match SIGNALS.iter().find(|(k, _)| *k == sig_num) {
                Some((_, name)) => Output::out(format!("{name}\n")),
                None => Output::fail(1, format!("kill: {arg}: invalid signal specification")),
            };
        }
        return match signal_name(arg).and_then(|s| SIGNALS.iter().find(|(_, n)| *n == s)) {
            Some((num, _)) => Output::out(format!("{num}\n")),
            None => Output::fail(1, format!("kill: {arg}: invalid signal specification")),
        };
    }
    let mut out = String::new();
    for (n, s) in SIGNALS {
        let _ = writeln!(out, "{n:>2}) SIG{s}");
    }
    Output::out(out)
}

fn kill(args: &[String], jobs: &mut JobTable) -> Output {
    if args.is_empty() {
        return Output::fail(
            2,
            "kill: usage: kill [-s sigspec | -signum | -sigspec] [pid | jobspec] ... or kill -l [exitstatus]",
        );
    }
    if args[0] == "-l" || args[0] == "-L" {
        return kill_list(args.get(1).map(String::as_str));
    }
    let mut sig: Option<Signal> = Some(Signal::TERM);
    let mut idx = 0;
    if let Some(first) = args.first() {
        if first == "-s" || first == "-n" {
            let Some(spec) = args.get(1) else {
                return Output::fail(2, format!("kill: {first}: option requires an argument"));
            };
            let Some(parsed) = parse_signal(spec) else {
                return Output::fail(1, format!("kill: {spec}: invalid signal specification"));
            };
            sig = parsed.as_option();
            idx = 2;
        } else if first == "--" {
            idx = 1;
        } else if let Some(rest) = first.strip_prefix('-')
            && !rest.is_empty()
            && !rest.starts_with('-')
        {
            if let Some(parsed) = parse_signal(rest) {
                sig = parsed.as_option();
                idx = 1;
            } else {
                return Output::fail(1, format!("kill: {rest}: invalid signal specification"));
            }
        }
    }
    if args.get(idx).is_some_and(|a| a == "--") {
        idx += 1;
    }
    let targets = args.get(idx..).unwrap_or_default();
    if targets.is_empty() {
        return Output::fail(2, "kill: usage: kill [-SIGNAL] %job|pid ...");
    }
    let mut res = Output::default();
    for a in targets {
        if a.starts_with('%') {
            let Some(id) = jobs.resolve(Some(a)) else {
                res.error(1, format!("kill: {a}: no such job"));
                continue;
            };
            if !jobs.signal_job(id, sig) {
                res.error(1, format!("kill: {a}: no such job"));
            }
            continue;
        }
        let Ok(raw) = a.parse::<i32>() else {
            res.error(
                1,
                format!("kill: {a}: arguments must be process or job IDs"),
            );
            continue;
        };
        let r = if raw > 0 {
            let Some(pid) = rustix::process::Pid::from_raw(raw) else {
                res.error(1, format!("kill: ({raw}) - No such process"));
                continue;
            };
            match sig {
                Some(s) => kill_process(pid, s),
                None => test_kill_process(pid),
            }
        } else if raw == 0 {
            match sig {
                Some(s) => kill_current_process_group(s),
                None => test_kill_current_process_group(),
            }
        } else if raw < -1 {
            let Some(pgid) = raw.checked_neg().and_then(rustix::process::Pid::from_raw) else {
                res.error(1, format!("kill: ({raw}) - No such process"));
                continue;
            };
            match sig {
                Some(s) => kill_process_group(pgid, s),
                None => test_kill_process_group(pgid),
            }
        } else {
            res.error(1, "kill: (-1) - Operation not permitted");
            continue;
        };
        if let Err(e) = r {
            res.error(1, format!("kill: ({raw}) - {}", std::io::Error::from(e)));
        }
    }
    res
}

fn help(args: &[String]) -> Output {
    if !args.is_empty() {
        let mut res = Output::default();
        for a in args {
            match BUILTINS.iter().find(|(n, _)| n == a) {
                Some((name, desc)) => {
                    let _ = writeln!(res.stdout, "{name}: {desc}");
                }
                None => res.error(1, format!("help: no help topics match `{a}`")),
            }
        }
        return res;
    }
    let mut out = String::from("xsh built-in commands:\n");
    for (name, desc) in BUILTINS {
        let _ = writeln!(out, "  {name:<10}{desc}");
    }
    Output::out(out)
}

/// Decodes backslash escapes. In `echo` mode octal needs a leading `0`.
/// Returns the text and whether `\c` asked to stop output.
pub(crate) fn unescape(s: &str, echo: bool) -> (String, bool) {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let num = |i: &mut usize, radix: u32, max: usize| -> Option<u32> {
        let start = *i;
        while *i - start < max && chars.get(*i).is_some_and(|c| c.is_digit(radix)) {
            *i += 1;
        }
        let text: String = chars.get(start..*i)?.iter().collect();
        u32::from_str_radix(&text, radix).ok()
    };
    while let Some(&c) = chars.get(i) {
        i += 1;
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(&e) = chars.get(i) else {
            out.push('\\');
            break;
        };
        i += 1;
        let ch = match e {
            'a' => '\x07',
            'b' => '\x08',
            'e' | 'E' => '\x1b',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            '\\' => '\\',
            '\'' if !echo => '\'',
            '"' if !echo => '"',
            '?' if !echo => '?',
            'c' => return (out, true),
            '0' if echo => num(&mut i, 8, 3).and_then(char::from_u32).unwrap_or('\0'),
            '0'..='7' if !echo => {
                i -= 1;
                num(&mut i, 8, 3).and_then(char::from_u32).unwrap_or('\0')
            }
            'x' => {
                if let Some(c) = num(&mut i, 16, 2).and_then(char::from_u32) {
                    c
                } else {
                    out.push_str("\\x");
                    continue;
                }
            }
            'u' | 'U' => {
                let max = if e == 'u' { 4 } else { 8 };
                if let Some(c) = num(&mut i, 16, max).and_then(char::from_u32) {
                    c
                } else {
                    out.push('\\');
                    out.push(e);
                    continue;
                }
            }
            _ => {
                out.push('\\');
                e
            }
        };
        out.push(ch);
    }
    (out, false)
}

fn echo(args: &[String]) -> Output {
    let (mut newline, mut escapes) = (true, false);
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let Some(flags) = a.strip_prefix('-') else {
            break;
        };
        if flags.is_empty() || !flags.chars().all(|c| "neE".contains(c)) {
            break;
        }
        for c in flags.chars() {
            match c {
                'n' => newline = false,
                'e' => escapes = true,
                _ => escapes = false,
            }
        }
        i += 1;
    }
    let rest = args.get(i..).unwrap_or_default();
    if escapes {
        let text = rest.join(" ");
        let (mut s, stop) = unescape(&text, true);
        if !stop && newline {
            s.push('\n');
        }
        return Output::out(s);
    }
    let cap = rest.iter().map(String::len).sum::<usize>()
        + rest.len().saturating_sub(1)
        + usize::from(newline);
    let mut out = String::with_capacity(cap);
    for (k, part) in rest.iter().enumerate() {
        if k > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    if newline {
        out.push('\n');
    }
    Output::out(out)
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag per printf modifier"
)]
struct Spec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    alt: bool,
    width: Option<usize>,
    prec: Option<usize>,
}

const MAX_PRINTF_PAD: usize = 1_048_576;

fn pad(s: String, spec: &Spec, numeric: bool) -> String {
    let w = spec.width.unwrap_or(0).min(MAX_PRINTF_PAD);
    let len = s.chars().count();
    if len >= w {
        return s;
    }
    let fill = (w - len).min(MAX_PRINTF_PAD);
    if spec.left {
        format!("{s}{}", " ".repeat(fill))
    } else if spec.zero && numeric {
        let (sign, rest) = match s.chars().next() {
            Some(c @ ('-' | '+' | ' ')) => (c.to_string(), s[1..].to_owned()),
            _ => (String::new(), s),
        };
        format!("{sign}{}{rest}", "0".repeat(fill))
    } else {
        format!("{}{s}", " ".repeat(fill))
    }
}

fn int_arg(a: &str) -> Result<i64, String> {
    let t = a.trim();
    if let Some(c) = t.strip_prefix('\'').or_else(|| t.strip_prefix('"')) {
        return Ok(c.chars().next().map_or(0, |c| i64::from(u32::from(c))));
    }
    if t.is_empty() {
        return Ok(0);
    }
    let (sign, body) = if let Some(b) = t.strip_prefix('-') {
        ("-", b)
    } else if let Some(b) = t.strip_prefix('+') {
        ("", b)
    } else {
        ("", t)
    };
    let parsed = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if h.starts_with(['+', '-']) {
            return Err(format!("printf: {a}: invalid number"));
        }
        i64::from_str_radix(&format!("{sign}{h}"), 16)
    } else if body.len() > 1 && body.starts_with('0') {
        if body[1..].starts_with(['+', '-']) {
            return Err(format!("printf: {a}: invalid number"));
        }
        i64::from_str_radix(&format!("{sign}{}", &body[1..]), 8)
    } else {
        t.parse::<i64>()
    };
    parsed.map_err(|_| format!("printf: {a}: invalid number"))
}

fn exp_format(v: f64, prec: usize, upper: bool) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    let s = format!("{v:.prec$e}");
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if exp < 0 { '-' } else { '+' };
    let out = format!("{mant}e{sign}{:02}", exp.abs());
    if upper { out.to_uppercase() } else { out }
}

#[allow(
    clippy::many_single_char_names,
    reason = "names follow the printf %g spec"
)]
fn general_format(v: f64, prec: usize, alt: bool, upper: bool) -> String {
    let p = if prec == 0 { 1 } else { prec };
    if v == 0.0 {
        return "0".into();
    }
    let s = format!("{:.*e}", p - 1, v);
    let exp: i32 = s
        .split_once('e')
        .and_then(|(_, e)| e.parse().ok())
        .unwrap_or(0);
    let p_i = i32::try_from(p).unwrap_or(i32::MAX);
    let mut out = if exp < -4 || exp >= p_i {
        exp_format(v, p - 1, upper)
    } else {
        let decimals = usize::try_from(p_i - 1 - exp).unwrap_or(0);
        format!("{v:.decimals$}")
    };
    if !alt {
        if let Some(epos) = out.find(['e', 'E']) {
            let (m, e) = out.split_at(epos);
            let m = if m.contains('.') {
                m.trim_end_matches('0').trim_end_matches('.')
            } else {
                m
            };
            out = format!("{m}{e}");
        } else if out.contains('.') {
            out = out.trim_end_matches('0').trim_end_matches('.').to_owned();
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
fn printf(args: &[String], state: &mut ShellState) -> Output {
    let mut target_var: Option<&str> = None;
    let mut idx = 0;
    if args.get(idx).is_some_and(|a| a == "-v") {
        let Some(var) = args.get(idx + 1) else {
            return Output::fail(2, "printf: -v: option requires an argument");
        };
        target_var = Some(var.as_str());
        idx += 2;
    }
    if args.get(idx).is_some_and(|a| a == "--") {
        idx += 1;
    }
    let Some((fmt, rest)) = args.get(idx..).and_then(<[String]>::split_first) else {
        return Output::fail(2, "printf: usage: printf [-v var] format [arguments]");
    };
    let fmt: Vec<char> = fmt.chars().collect();
    let mut res = Output::default();
    let mut ai = 0;
    'outer: loop {
        let start_ai = ai;
        let mut used_conv = false;
        let mut i = 0;
        while let Some(&c) = fmt.get(i) {
            i += 1;
            if c == '\\' {
                let mut esc = String::from("\\");
                if let Some(&n) = fmt.get(i) {
                    esc.push(n);
                    i += 1;
                    let more = match n {
                        '0'..='7' | 'x' => 2,
                        'u' => 4,
                        'U' => 8,
                        _ => 0,
                    };
                    for _ in 0..more {
                        match fmt.get(i) {
                            Some(&d) if d.is_ascii_hexdigit() => {
                                esc.push(d);
                                i += 1;
                            }
                            _ => break,
                        }
                    }
                }
                let (s, stop) = unescape(&esc, false);
                res.stdout.push_str(&s);
                if stop {
                    break 'outer;
                }
                continue;
            }
            if c != '%' {
                res.stdout.push(c);
                continue;
            }
            if fmt.get(i) == Some(&'%') {
                res.stdout.push('%');
                i += 1;
                continue;
            }
            let mut spec = Spec {
                left: false,
                zero: false,
                plus: false,
                space: false,
                alt: false,
                width: None,
                prec: None,
            };
            while let Some(&f) = fmt.get(i) {
                match f {
                    '-' => spec.left = true,
                    '0' => spec.zero = true,
                    '+' => spec.plus = true,
                    ' ' => spec.space = true,
                    '#' => spec.alt = true,
                    _ => break,
                }
                i += 1;
            }
            let next_arg = |ai: &mut usize| -> String {
                let a = rest.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                a
            };
            if fmt.get(i) == Some(&'*') {
                i += 1;
                let w = int_arg(&next_arg(&mut ai)).unwrap_or(0);
                if w < 0 {
                    spec.left = true;
                }
                spec.width = Some(
                    usize::try_from(w.unsigned_abs())
                        .unwrap_or(MAX_PRINTF_PAD)
                        .min(MAX_PRINTF_PAD),
                );
            } else {
                let mut w = String::new();
                while let Some(&d) = fmt.get(i).filter(|d| d.is_ascii_digit()) {
                    w.push(d);
                    i += 1;
                }
                spec.width = (!w.is_empty()).then(|| {
                    w.parse::<usize>()
                        .unwrap_or(MAX_PRINTF_PAD)
                        .min(MAX_PRINTF_PAD)
                });
            }
            if fmt.get(i) == Some(&'.') {
                i += 1;
                if fmt.get(i) == Some(&'*') {
                    i += 1;
                    spec.prec = usize::try_from(int_arg(&next_arg(&mut ai)).unwrap_or(0))
                        .ok()
                        .map(|p| p.min(MAX_PRINTF_PAD));
                } else {
                    let mut p = String::new();
                    while let Some(&d) = fmt.get(i).filter(|d| d.is_ascii_digit()) {
                        p.push(d);
                        i += 1;
                    }
                    spec.prec = Some(if p.is_empty() {
                        0
                    } else {
                        p.parse::<usize>()
                            .unwrap_or(MAX_PRINTF_PAD)
                            .min(MAX_PRINTF_PAD)
                    });
                }
            }
            while matches!(fmt.get(i), Some('l' | 'h' | 'q' | 'j' | 'z' | 't' | 'L'))
                && fmt.get(i) != Some(&'q')
            {
                i += 1;
            }
            let Some(&conv) = fmt.get(i) else {
                res.error(1, "printf: missing format character");
                return res;
            };
            i += 1;
            used_conv = true;
            let arg = next_arg(&mut ai);
            let sign = |v: String, neg: bool| {
                if neg {
                    v
                } else if spec.plus {
                    format!("+{v}")
                } else if spec.space {
                    format!(" {v}")
                } else {
                    v
                }
            };
            let text = match conv {
                's' => {
                    let s = match spec.prec {
                        Some(p) => arg.chars().take(p).collect(),
                        None => arg,
                    };
                    pad(s, &spec, false)
                }
                'b' => {
                    let (s, stop) = unescape(&arg, true);
                    res.stdout.push_str(&pad(s, &spec, false));
                    if stop {
                        break 'outer;
                    }
                    continue;
                }
                'q' => pad(quote_if_needed(&arg), &spec, false),
                'c' => pad(
                    arg.chars().next().map(String::from).unwrap_or_default(),
                    &spec,
                    false,
                ),
                'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
                    let v = match int_arg(&arg) {
                        Ok(v) => v,
                        Err(e) => {
                            res.error(1, e);
                            0
                        }
                    };
                    let mut digits = match conv {
                        'o' => format!("{v:o}"),
                        'x' => format!("{v:x}"),
                        'X' => format!("{v:X}"),
                        'u' if v < 0 => u64::from_ne_bytes(v.to_ne_bytes()).to_string(),
                        _ => v.unsigned_abs().to_string(),
                    };
                    if let Some(p) = spec.prec
                        && digits.len() < p
                    {
                        digits = format!("{}{digits}", "0".repeat(p - digits.len()));
                    }
                    if spec.alt && conv == 'o' && !digits.starts_with('0') {
                        digits.insert(0, '0');
                    }
                    if spec.alt && v != 0 && (conv == 'x' || conv == 'X') {
                        digits.insert_str(0, if conv == 'x' { "0x" } else { "0X" });
                    }
                    let neg = v < 0 && matches!(conv, 'd' | 'i');
                    let s = if neg {
                        format!("-{digits}")
                    } else {
                        sign(digits, false)
                    };
                    pad(s, &spec, spec.prec.is_none())
                }
                'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                    let v: f64 = if arg.trim().is_empty() {
                        0.0
                    } else if let Ok(v) = arg.trim().parse() {
                        v
                    } else {
                        res.error(1, format!("printf: {arg}: invalid number"));
                        0.0
                    };
                    let p = spec.prec.unwrap_or(6);
                    let s = match conv {
                        'f' | 'F' => format!("{v:.p$}"),
                        'e' | 'E' => exp_format(v, p, conv == 'E'),
                        _ => general_format(v, p, spec.alt, conv == 'G'),
                    };
                    let neg = s.starts_with('-');
                    pad(sign(s, neg), &spec, true)
                }
                other => {
                    res.error(1, format!("printf: `{other}': invalid format character"));
                    return res;
                }
            };
            res.stdout.push_str(&text);
        }
        if !used_conv || ai >= rest.len() || ai == start_ai {
            break;
        }
    }
    if let Some(var) = target_var {
        let formatted = std::mem::take(&mut res.stdout);
        if let Some((name, key)) = split_array_spec(var) {
            if state.is_readonly(name) {
                res.error(1, format!("printf: {name}: readonly variable"));
            } else if matches!(state.array(name), Some(ArrayKind::Assoc(_))) {
                state.set_assoc_elem(name, key.to_owned(), formatted);
            } else {
                match crate::arith::eval(key, state).and_then(|n| {
                    usize::try_from(n).map_err(|_| format!("{name}: bad array subscript"))
                }) {
                    Ok(i) => state.set_indexed_elem(name, i, formatted),
                    Err(e) => res.error(1, format!("printf: {e}")),
                }
            }
        } else if !is_var_name(var) {
            res.error(2, format!("printf: `{var}': not a valid identifier"));
        } else if state.is_readonly(var) {
            res.error(1, format!("printf: {var}: readonly variable"));
        } else {
            state.set_var_str(var, &formatted);
        }
    }
    res
}

fn set(args: &[String], state: &mut ShellState) -> Output {
    if args.is_empty() {
        let mut out = String::new();
        for (k, v) in state.merged_vars() {
            let _ = writeln!(out, "{k}={}", quote_if_needed(&v));
        }
        return Output::out(out);
    }
    let mut res = Output::default();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" {
            state.replace_positional(args.get(i + 1..).unwrap_or_default().to_vec());
            return res;
        }
        if a == "-" {
            state.options_mut().xtrace = false;
            state.replace_positional(args.get(i + 1..).unwrap_or_default().to_vec());
            return res;
        }
        let on = a.starts_with('-');
        if !(on || a.starts_with('+')) || a.len() < 2 {
            state.replace_positional(args.get(i..).unwrap_or_default().to_vec());
            return res;
        }
        if a == "-o" || a == "+o" {
            if let Some(name) = args.get(i + 1) {
                if !SET_OPTIONS.contains(&name.as_str()) || !state.set_option(name, on) {
                    res.error(2, format!("set: {name}: invalid option name"));
                }
                i += 2;
            } else {
                for name in SET_OPTIONS {
                    let v = state.options().get(name).unwrap_or(false);
                    let _ = if on {
                        writeln!(res.stdout, "{name:<15}{}", if v { "on" } else { "off" })
                    } else {
                        writeln!(res.stdout, "set {}o {name}", if v { '-' } else { '+' })
                    };
                }
                i += 1;
            }
            continue;
        }
        let mut chars = a.chars().skip(1);
        while let Some(c) = chars.next() {
            if c == 'o' {
                let inline: String = chars.collect();
                let opt_name = if !inline.is_empty() {
                    Some(inline)
                } else if let Some(next) = args.get(i + 1) {
                    i += 1;
                    Some(next.clone())
                } else {
                    None
                };
                if let Some(name) = opt_name {
                    if !SET_OPTIONS.contains(&name.as_str()) || !state.set_option(&name, on) {
                        res.error(2, format!("set: {name}: invalid option name"));
                    }
                } else {
                    for name in SET_OPTIONS {
                        let v = state.options().get(name).unwrap_or(false);
                        let _ = if on {
                            writeln!(res.stdout, "{name:<15}{}", if v { "on" } else { "off" })
                        } else {
                            writeln!(res.stdout, "set {}o {name}", if v { '-' } else { '+' })
                        };
                    }
                }
                break;
            }
            let name = match c {
                'e' => "errexit",
                'x' => "xtrace",
                'u' => "nounset",
                'f' => "noglob",
                'C' => "noclobber",
                'n' => "noexec",
                _ => {
                    res.error(2, format!("set: -{c}: invalid option"));
                    continue;
                }
            };
            state.set_option(name, on);
        }
        i += 1;
    }
    res
}

fn shift(args: &[String], state: &mut ShellState) -> Output {
    let n = match args.first().map(|a| a.parse::<usize>()) {
        None => 1,
        Some(Ok(n)) => n,
        Some(Err(_)) => return Output::fail(1, "shift: numeric argument required"),
    };
    let mut pos = state.positional().to_vec();
    if n > pos.len() {
        return Output::status(1);
    }
    pos.drain(..n);
    state.replace_positional(pos);
    Output::default()
}

fn shopt(args: &[String], state: &mut ShellState) -> Output {
    let mut mode = None;
    let mut names = Vec::new();
    for a in args {
        match a.as_str() {
            "-s" | "-u" | "-q" | "-p" => mode = Some(a.as_str()),
            _ => names.push(a.as_str()),
        }
    }
    let all: Vec<&str> = if names.is_empty() {
        SHOPT_OPTIONS.to_vec()
    } else {
        names.clone()
    };
    let mut res = Output::default();
    for name in &all {
        if !SHOPT_OPTIONS.contains(name) {
            res.error(1, format!("shopt: {name}: invalid shell option name"));
            continue;
        }
        let v = state.options().get(name).unwrap_or(false);
        match mode {
            Some("-s") if !names.is_empty() => {
                state.set_option(name, true);
            }
            Some("-u") if !names.is_empty() => {
                state.set_option(name, false);
            }
            Some("-q") => {
                if !v {
                    res.status = 1;
                }
            }
            Some("-s") if !v => {}
            Some("-u") if v => {}
            Some("-p" | "-s" | "-u") => {
                let _ = writeln!(res.stdout, "shopt {} {name}", if v { "-s" } else { "-u" });
            }
            _ => {
                let _ = writeln!(res.stdout, "{name:<15}{}", if v { "on" } else { "off" });
            }
        }
    }
    res
}

fn test_cmd(args: &[String], state: &ShellState) -> Output {
    let is_set = |n: &str| state.is_set_spec(n);
    let res = match args {
        [a] => test::eval(
            &[Tok::plain(a)],
            false,
            state.cwd(),
            state.options(),
            &is_set,
        ),
        [a, b] => test::eval(
            &[Tok::plain(a), Tok::plain(b)],
            false,
            state.cwd(),
            state.options(),
            &is_set,
        ),
        [a, b, c] => test::eval(
            &[Tok::plain(a), Tok::plain(b), Tok::plain(c)],
            false,
            state.cwd(),
            state.options(),
            &is_set,
        ),
        _ => {
            let toks: Vec<Tok<'_>> = args.iter().map(|a| Tok::plain(a)).collect();
            test::eval(&toks, false, state.cwd(), state.options(), &is_set)
        }
    };
    match res {
        Ok(true) => Output::default(),
        Ok(false) => Output::status(1),
        Err(e) => Output::fail(2, format!("test: {e}")),
    }
}

/// The canonical trap condition for `name` (`INT` for `SIGINT`, `2`, ...).
pub(crate) fn signal_name(name: &str) -> Option<String> {
    let up = name.to_ascii_uppercase();
    let up = up.strip_prefix("SIG").unwrap_or(&up);
    if let Ok(n) = up.parse::<u32>() {
        if n == 0 {
            return Some("EXIT".into());
        }
        return SIGNALS
            .iter()
            .find(|(k, _)| *k == n)
            .map(|(_, s)| (*s).to_owned());
    }
    (matches!(up, "EXIT" | "ERR" | "DEBUG" | "RETURN") || SIGNALS.iter().any(|(_, s)| *s == up))
        .then(|| up.to_owned())
}

fn trap(args: &[String], state: &mut ShellState) -> Output {
    match args.first().map(String::as_str) {
        None | Some("-p") => {
            let mut out = String::new();
            for (sig, cmd) in state.traps() {
                let _ = writeln!(out, "trap -- {} {sig}", quote(cmd));
            }
            return Output::out(out);
        }
        Some("-l") => {
            let mut out = String::new();
            for (n, s) in SIGNALS {
                let _ = writeln!(out, "{n:>2}) SIG{s}");
            }
            return Output::out(out);
        }
        _ => {}
    }
    let (action, sigs) = match args.split_first() {
        Some((a, [])) => {
            if signal_name(a).is_some() {
                (None, std::slice::from_ref(a))
            } else {
                return Output::fail(2, "trap: usage: trap [-lp] [command] [signal ...]");
            }
        }
        Some((a, rest)) if a == "-" => (None, rest),
        Some((a, rest)) => (Some(a.clone()), rest),
        None => return Output::default(),
    };
    let mut res = Output::default();
    for s in sigs {
        let Some(name) = signal_name(s) else {
            res.error(1, format!("trap: {s}: invalid signal specification"));
            continue;
        };
        match &action {
            Some(cmd) => {
                state.traps_mut().insert(name, cmd.clone());
            }
            None => {
                state.traps_mut().remove(&name);
            }
        }
    }
    res
}

pub(crate) fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0
}

/// First executable named `name` on `PATH` (or `name` itself if it has a
/// slash), short-circuiting as soon as a match is found.
pub(crate) fn find_program_first(name: &str, state: &ShellState) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = state.resolve(name);
        return is_executable(&p).then_some(p);
    }
    let path = state.var("PATH").unwrap_or_default();
    std::env::split_paths(path)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

/// Whether any executable named `name` exists on `PATH`.
pub(crate) fn has_program(name: &str, state: &ShellState) -> bool {
    find_program_first(name, state).is_some()
}

/// Every executable named `name` on `PATH` (or `name` itself if it has a
/// slash), in search order.
pub(crate) fn find_programs(name: &str, state: &ShellState) -> Vec<PathBuf> {
    if name.is_empty() {
        return Vec::new();
    }
    if name.contains('/') {
        let p = state.resolve(name);
        return if is_executable(&p) {
            vec![p]
        } else {
            Vec::new()
        };
    }
    let path = state.var("PATH").unwrap_or_default();
    std::env::split_paths(path)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(name))
        .filter(|p| is_executable(p))
        .collect()
}

fn type_cmd(args: &[String], state: &ShellState) -> Output {
    let mut flags = String::new();
    let mut names = Vec::new();
    for a in args {
        match a.strip_prefix('-') {
            Some(f) if !f.is_empty() && names.is_empty() => flags.push_str(f),
            _ => names.push(a.as_str()),
        }
    }
    let (all, tonly, ponly, force_path, no_func) = (
        flags.contains('a'),
        flags.contains('t'),
        flags.contains('p'),
        flags.contains('P'),
        flags.contains('f'),
    );
    let mut res = Output::default();
    for name in names {
        let mut found: Vec<(&str, String)> = Vec::new();
        if !force_path {
            if let Some(v) = state.aliases().get(name) {
                found.push(("alias", format!("{name} is aliased to `{v}'")));
            }
            if KEYWORDS.contains(&name) {
                found.push(("keyword", format!("{name} is a shell keyword")));
            }
            if !no_func && state.functions().contains_key(name) {
                found.push(("function", format!("{name} is a function")));
            }
            if is_builtin(name) {
                found.push(("builtin", format!("{name} is a shell builtin")));
            }
        }
        let skip_path = !all && !found.is_empty() && !force_path;
        if !skip_path {
            if all {
                for p in find_programs(name, state) {
                    found.push(("file", p.display().to_string()));
                }
            } else if let Some(p) = find_program_first(name, state) {
                found.push(("file", p.display().to_string()));
            }
        }
        if found.is_empty() {
            if !tonly && !ponly {
                res.error(1, format!("xsh: type: {name}: not found"));
            } else {
                res.status = 1;
            }
            continue;
        }
        for (kind, text) in found.iter().take(if all { usize::MAX } else { 1 }) {
            let line = if tonly {
                (*kind).to_owned()
            } else if ponly || force_path {
                if *kind != "file" {
                    continue;
                }
                text.clone()
            } else if *kind == "file" {
                format!("{name} is {text}")
            } else {
                text.clone()
            };
            let _ = writeln!(res.stdout, "{line}");
        }
    }
    res
}

fn which(args: &[String], state: &ShellState) -> Output {
    let all = args.iter().any(|a| a == "-a");
    let mut res = Output::default();
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if names.is_empty() {
        return Output::fail(1, "which: usage: which [-a] name ...");
    }
    for name in names {
        let mut lines = Vec::new();
        if let Some(v) = state.aliases().get(name.as_str()) {
            lines.push(format!("{name}: aliased to {v}"));
        }
        if state.functions().contains_key(name.as_str()) {
            lines.push(format!("{name}: shell function"));
        }
        if is_builtin(name) {
            lines.push(format!("{name}: shell built-in command"));
        }
        if all {
            for p in find_programs(name, state) {
                lines.push(p.display().to_string());
            }
        } else if lines.is_empty()
            && let Some(p) = find_program_first(name, state)
        {
            lines.push(p.display().to_string());
        }
        if lines.is_empty() {
            res.error(1, format!("{name} not found"));
            continue;
        }
        for l in lines.iter().take(if all { usize::MAX } else { 1 }) {
            let _ = writeln!(res.stdout, "{l}");
        }
    }
    res
}

fn symbolic_umask(mask: u32) -> String {
    let part = |shift: u32| {
        let bits = !(mask >> shift) & 7;
        let mut s = String::new();
        for (b, c) in [(4, 'r'), (2, 'w'), (1, 'x')] {
            if bits & b != 0 {
                s.push(c);
            }
        }
        s
    };
    format!("u={},g={},o={}", part(6), part(3), part(0))
}

fn parse_symbolic(spec: &str, mut mask: u32) -> Option<u32> {
    for clause in spec.split(',') {
        let pos = clause.find(['=', '+', '-'])?;
        let (who, rest) = clause.split_at(pos);
        let op = rest.chars().next()?;
        let mut perm = 0;
        for c in rest.chars().skip(1) {
            perm |= match c {
                'r' => 4,
                'w' => 2,
                'x' => 1,
                _ => return None,
            };
        }
        let shifts: Vec<u32> = if who.is_empty() || who.contains('a') {
            vec![6, 3, 0]
        } else {
            who.chars()
                .map(|c| match c {
                    'u' => Some(6),
                    'g' => Some(3),
                    'o' => Some(0),
                    _ => None,
                })
                .collect::<Option<_>>()?
        };
        for s in shifts {
            let allowed = !(mask >> s) & 7;
            let next = match op {
                '=' => perm,
                '+' => allowed | perm,
                _ => allowed & !perm,
            };
            mask = (mask & !(7 << s)) | ((!next & 7) << s);
        }
    }
    Some(mask)
}

fn current_umask(state: &mut ShellState) -> u32 {
    if let Some(m) = state.umask() {
        return m;
    }
    let old = rustix::process::umask(Mode::empty());
    let _ = rustix::process::umask(old);
    let m = u32::from(old.bits()) & 0o777;
    state.set_umask(m);
    m
}

fn umask(args: &[String], state: &mut ShellState) -> Output {
    let symbolic = args.iter().any(|a| a == "-S");
    let mode = args.iter().find(|a| *a != "-S" && *a != "-p");
    let cur = current_umask(state);
    match mode {
        None => Output::out(if symbolic {
            format!("{}\n", symbolic_umask(cur))
        } else {
            format!("{cur:04o}\n")
        }),
        Some(m) => {
            let new = if m.chars().all(|c| c.is_digit(8)) {
                u32::from_str_radix(m, 8).ok().filter(|v| *v <= 0o777)
            } else {
                parse_symbolic(m, cur)
            };
            match new {
                Some(v) => {
                    let bits = u16::try_from(v & 0o777).unwrap_or(0o022);
                    let _ = rustix::process::umask(Mode::from_bits_truncate(bits));
                    state.set_umask(v);
                    Output::default()
                }
                None => Output::fail(1, format!("umask: {m}: invalid mode")),
            }
        }
    }
}

async fn ulimit(args: &[String], state: &ShellState) -> Output {
    if let Some(v) = args.iter().find(|a| !a.starts_with('-')) {
        return Output::fail(
            1,
            format!("ulimit: {v}: xsh cannot change resource limits of its own process"),
        );
    }
    let script = std::iter::once("ulimit".to_owned())
        .chain(args.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    system("sh", &["-c".to_owned(), script], state).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> ShellState {
        ShellState::new(PathBuf::from("/"), Vec::new())
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn builtins_table_is_sorted() {
        for pair in BUILTINS.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "BUILTINS not sorted: {} >= {}",
                pair[0].0,
                pair[1].0
            );
        }
        assert!(is_builtin("hash"));
        assert!(is_builtin("declare"));
        assert!(is_builtin("typeset"));
    }

    #[test]
    fn echo_handles_flags_and_escapes() {
        assert_eq!(echo(&args(&["a", "b"])).stdout, "a b\n");
        assert_eq!(echo(&args(&["-n", "a"])).stdout, "a");
        assert_eq!(echo(&args(&["-e", "a\\tb\\n"])).stdout, "a\tb\n\n");
        assert_eq!(echo(&args(&["-e", "a\\cb"])).stdout, "a");
        assert_eq!(echo(&args(&["-x"])).stdout, "-x\n");
        assert_eq!(echo(&args(&["-e", "\\0101\\x42"])).stdout, "AB\n");
    }

    #[test]
    fn printf_formats() {
        let mut s = st();
        for (a, want) in [
            (vec!["%s-%s\\n", "a", "b"], "a-b\n"),
            (vec!["%5s|%-5s|", "ab", "cd"], "   ab|cd   |"),
            (
                vec!["%d %i %x %X %o", "42", "-7", "255", "255", "8"],
                "42 -7 ff FF 10",
            ),
            (vec!["%05d|%+d|% d", "42", "5", "5"], "00042|+5| 5"),
            (vec!["%.2f %e", "3.14159", "1234.5"], "3.14 1.234500e+03"),
            (
                vec!["%g %g %g", "0.0001", "100000", "1e10"],
                "0.0001 100000 1e+10",
            ),
            (vec!["%s\\n", "a", "b", "c"], "a\nb\nc\n"),
            (vec!["%c%c", "hello", "world"], "hw"),
            (vec!["%b", "a\\tb"], "a\tb"),
            (vec!["%%|%.3s", "abcdef"], "%|abc"),
            (vec!["%d", "'A"], "65"),
            (vec!["%*d|%-*d|", "4", "7", "3", "1"], "   7|1  |"),
            (vec!["%q", "a b"], "'a b'"),
            (vec!["no args\\n"], "no args\n"),
        ] {
            assert_eq!(printf(&args(&a), &mut s).stdout, want, "{a:?}");
        }
        assert_eq!(printf(&args(&["%d", "x"]), &mut s).status, 1);
        assert_eq!(printf(&[], &mut s).status, 2);
        assert_eq!(
            printf(&args(&["%d", "-9223372036854775808"]), &mut s).stdout,
            "-9223372036854775808"
        );
        assert_eq!(
            printf(&args(&["%999999999999s", "a"]), &mut s).stdout.len(),
            MAX_PRINTF_PAD
        );
        let out = printf(&args(&["-v", "outvar", "%04d", "7"]), &mut s);
        assert_eq!(out.status, 0);
        assert!(out.stdout.is_empty());
        assert_eq!(s.var("outvar"), Some("0007"));
    }

    #[test]
    fn set_and_shopt_change_options() {
        let mut s = st();
        set(&args(&["-eu", "-o", "pipefail"]), &mut s);
        assert!(s.options().errexit && s.options().nounset && s.options().pipefail);
        set(&args(&["+euo", "pipefail"]), &mut s);
        assert!(!s.options().errexit && !s.options().nounset && !s.options().pipefail);
        let combined = set(&args(&["-euo", "pipefail"]), &mut s);
        assert_eq!(combined.status, 0);
        assert!(s.options().errexit && s.options().nounset && s.options().pipefail);
        set(&args(&["+e", "--", "a", "b"]), &mut s);
        assert!(!s.options().errexit);
        assert_eq!(s.positional(), ["a", "b"]);
        assert_eq!(set(&args(&["-o", "bogus"]), &mut s).status, 2);
        shopt(&args(&["-s", "autocd", "nullglob", "nocasematch"]), &mut s);
        assert!(s.options().autocd && s.options().nullglob && s.options().nocasematch);
        assert_eq!(shopt(&args(&["-q", "dotglob"]), &mut s).status, 1);
        assert_eq!(shopt(&args(&["-s", "bogus"]), &mut s).status, 1);
        shift(&args(&["1"]), &mut s);
        assert_eq!(s.positional(), ["b"]);
        assert_eq!(shift(&args(&["5"]), &mut s).status, 1);
    }

    #[test]
    fn trap_stores_and_lists() {
        let mut s = st();
        trap(&args(&["echo bye", "EXIT", "SIGINT", "15"]), &mut s);
        assert_eq!(s.trap("EXIT"), Some("echo bye"));
        assert_eq!(s.trap("INT"), Some("echo bye"));
        assert_eq!(s.trap("TERM"), Some("echo bye"));
        assert!(trap(&[], &mut s).stdout.contains("trap -- 'echo bye' EXIT"));
        trap(&args(&["-", "INT"]), &mut s);
        assert_eq!(s.trap("INT"), None);
        assert_eq!(trap(&args(&["x", "NOPE"]), &mut s).status, 1);
    }

    #[test]
    fn type_and_which_describe_commands() {
        let mut s = st();
        s.set_alias("ll", "ls -l");
        assert!(type_cmd(&args(&["ll"]), &s).stdout.contains("aliased"));
        assert_eq!(
            type_cmd(&args(&["-t", "if", "cd", "time", "select"]), &s).stdout,
            "keyword\nbuiltin\nkeyword\nkeyword\n"
        );
        assert_eq!(type_cmd(&args(&["no-such-cmd-xyz"]), &s).status, 1);
        assert!(which(&args(&["cd"]), &s).stdout.contains("built-in"));
    }

    #[test]
    fn umask_parses_modes() {
        assert_eq!(symbolic_umask(0o022), "u=rwx,g=rx,o=rx");
        assert_eq!(parse_symbolic("g-x,o=", 0o022), Some(0o037));
        assert_eq!(parse_symbolic("a+rwx", 0o077), Some(0));
        assert_eq!(parse_symbolic("z=r", 0), None);
    }

    #[test]
    fn signal_names_are_canonical() {
        assert_eq!(signal_name("sigint").as_deref(), Some("INT"));
        assert_eq!(signal_name("0").as_deref(), Some("EXIT"));
        assert_eq!(signal_name("bogus"), None);
    }
}
