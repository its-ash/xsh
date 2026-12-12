//! Background job tracking, terminal process-group transfer, and job control.

use std::io::{self, IsTerminal as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix::sys::signal::{SigSet, SigmaskHow, Signal as NixSignal, pthread_sigmask};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getpgrp, kill_process, kill_process_group,
    test_kill_process, test_kill_process_group, waitid,
};
use rustix::termios::tcsetpgrp;
use tokio::process::Child;
use tokio::signal::unix::{SignalKind, signal as unix_signal};
use tokio::task::JoinHandle;

use crate::exec::{Reader, exit_code};
use crate::state::{ForegroundHandle, to_pid};

/// Exit status reported when a foreground job is stopped by `Ctrl-Z`
/// (`128 + SIGTSTP`, where `SIGTSTP = 18` on macOS).
pub(crate) const STOPPED_STATUS: i32 = 128 + 18;

/// Calls `tcsetpgrp` while temporarily blocking `SIGTTOU` and `SIGTTIN` on the
/// current thread.
///
/// POSIX and XNU (`tiocspgrp`) require `SIGTTOU` to be ignored or blocked when
/// a background process group reclaims the controlling terminal; catching
/// `SIGTTOU` with a handler instead returns `EIO` for orphaned session leaders.
/// Blocking strictly around the syscall also ensures spawned children never
/// inherit masked or ignored `SIGTTOU`/`SIGTTIN`.
fn tcsetpgrp_masked(target: Pid) -> rustix::io::Result<()> {
    let mut block = SigSet::empty();
    block.add(NixSignal::SIGTTOU);
    block.add(NixSignal::SIGTTIN);
    let mut prev = SigSet::empty();
    let masked = pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&block), Some(&mut prev)).is_ok();
    let res = tcsetpgrp(io::stdin(), target);
    if masked {
        let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&prev), None);
    }
    res
}

/// RAII guard that transfers the controlling terminal foreground process group
/// to a job and restores the shell's process group when dropped.
pub(crate) struct TerminalGuard {
    saved_pgid: Option<Pid>,
}

impl TerminalGuard {
    pub(crate) fn transfer(job_control: bool, interactive: bool, pgid: Option<u32>) -> Self {
        if !job_control || !interactive || !io::stdin().is_terminal() {
            return Self { saved_pgid: None };
        }
        let Some(target) = pgid.and_then(to_pid) else {
            return Self { saved_pgid: None };
        };
        let shell_pgid = getpgrp();
        if target == shell_pgid {
            return Self { saved_pgid: None };
        }
        if tcsetpgrp_masked(target).is_ok() {
            Self {
                saved_pgid: Some(shell_pgid),
            }
        } else {
            Self { saved_pgid: None }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.saved_pgid {
            let _ = tcsetpgrp_masked(pgid);
        }
    }
}

/// Non-blocking check for whether child `pid` has stopped, without reaping
/// exited children (leaving exit collection to `tokio::process::Child`).
pub(crate) fn child_stopped(pid: u32) -> Option<i32> {
    let p = to_pid(pid)?;
    match waitid(
        WaitId::Pid(p),
        WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
    ) {
        Ok(Some(st)) if st.stopped() => {
            Some(st.stopping_signal().map_or(STOPPED_STATUS, |s| 128 + s))
        }
        _ => None,
    }
}

/// Non-blocking check for whether a stopped child `pid` has continued.
fn child_continued(pid: u32) -> bool {
    let Some(p) = to_pid(pid) else {
        return false;
    };
    matches!(
        waitid(
            WaitId::Pid(p),
            WaitIdOptions::CONTINUED | WaitIdOptions::NOHANG
        ),
        Ok(Some(st)) if st.continued()
    )
}

/// Lifecycle state of a background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// At least one process is still running.
    Running,
    /// Stopped by `Ctrl-Z` or a stop signal; `fg` or `bg` resumes it.
    Stopped,
    /// All processes finished; holds the exit status of the last one.
    Done(i32),
}

/// Snapshot of a background job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    /// Job number, referenced as `%N`.
    pub id: usize,
    /// Command line that started the job.
    pub command: String,
    /// Current state.
    pub state: JobState,
    /// Process ids belonging to this job.
    pub pids: Vec<u32>,
    /// Process group id of this job, if assigned.
    pub pgid: Option<u32>,
}

/// Outcome of waiting for a job in the foreground.
pub(crate) enum WaitOutcome {
    Finished { status: i32, readers: Vec<Reader> },
    Stopped { command: String, status: i32 },
}

#[derive(Debug)]
enum Kind {
    Child(Child),
    Task {
        handle: JoinHandle<i32>,
        result: Arc<Mutex<Option<i32>>>,
    },
}

#[derive(Debug)]
struct Proc {
    kind: Kind,
    status: Option<i32>,
}

#[derive(Debug)]
struct Job {
    id: usize,
    command: String,
    pgid: Option<u32>,
    procs: Vec<Proc>,
    readers: Vec<Reader>,
    stopped: bool,
    disowned_hup: bool,
}

impl Job {
    fn poll(&mut self) {
        let mut saw_stopped = false;
        let mut saw_continued = false;
        for p in self.procs.iter_mut().filter(|p| p.status.is_none()) {
            match &mut p.kind {
                Kind::Child(child) => match child.try_wait() {
                    Ok(Some(status)) => p.status = Some(exit_code(status)),
                    Ok(None) => {
                        if let Some(pid) = child.id() {
                            if child_stopped(pid).is_some() {
                                saw_stopped = true;
                            } else if self.stopped && child_continued(pid) {
                                saw_continued = true;
                            }
                        }
                    }
                    Err(_) => p.status = Some(1),
                },
                Kind::Task { handle, result } => {
                    if let Some(code) = result.lock().ok().and_then(|g| *g) {
                        p.status = Some(code);
                    } else if handle.is_finished() {
                        p.status = Some(1);
                    }
                }
            }
        }
        if saw_stopped {
            self.stopped = true;
        } else if saw_continued {
            self.stopped = false;
        }
    }

    fn state(&self) -> JobState {
        if self.procs.iter().all(|p| p.status.is_some()) {
            JobState::Done(self.procs.last().and_then(|p| p.status).unwrap_or(0))
        } else if self.stopped {
            JobState::Stopped
        } else {
            JobState::Running
        }
    }

    fn live_pids(&self) -> Vec<u32> {
        self.procs
            .iter()
            .filter(|p| p.status.is_none())
            .filter_map(|p| match &p.kind {
                Kind::Child(c) => c.id(),
                Kind::Task { .. } => None,
            })
            .collect()
    }

    fn all_pids(&self) -> Vec<u32> {
        self.procs
            .iter()
            .filter_map(|p| match &p.kind {
                Kind::Child(c) => c.id(),
                Kind::Task { .. } => None,
            })
            .collect()
    }

    fn info(&self) -> JobInfo {
        JobInfo {
            id: self.id,
            command: self.command.clone(),
            state: self.state(),
            pids: self.all_pids(),
            pgid: self.pgid,
        }
    }

    fn send_signal(&mut self, sig: Option<Signal>) -> bool {
        let mut any = false;
        if let Some(pg) = self.pgid.and_then(to_pid) {
            let ok = match sig {
                Some(s) => kill_process_group(pg, s).is_ok(),
                None => test_kill_process_group(pg).is_ok(),
            };
            if ok {
                any = true;
            }
        }
        if !any {
            for pid in self.live_pids().into_iter().filter_map(to_pid) {
                let ok = match sig {
                    Some(s) => kill_process(pid, s).is_ok(),
                    None => test_kill_process(pid).is_ok(),
                };
                if ok {
                    any = true;
                }
            }
        }
        if !any {
            for p in self.procs.iter_mut().filter(|p| p.status.is_none()) {
                if let Kind::Task { handle, .. } = &p.kind {
                    if let Some(s) = sig
                        && s != Signal::CONT
                    {
                        handle.abort();
                        p.status = Some(128 + s.as_raw());
                    }
                    any = true;
                }
            }
        }
        if sig == Some(Signal::CONT) {
            self.stopped = false;
        }
        any
    }
}

/// A background tokio task together with its shared exit-status cell.
pub(crate) type BgTask = (JoinHandle<i32>, Arc<Mutex<Option<i32>>>);

#[derive(Debug, Default)]
pub(crate) struct JobTable {
    jobs: Vec<Job>,
    /// The job that the processes of the current command join when
    /// `Ctrl-Z` stops them (one job per pipeline).
    stop_group: Option<usize>,
}

impl JobTable {
    fn next_id(&self) -> usize {
        self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1
    }

    pub(crate) fn add(
        &mut self,
        command: &str,
        pgid: Option<u32>,
        children: Vec<Child>,
        tasks: Vec<BgTask>,
        readers: Vec<Reader>,
    ) -> (usize, Vec<u32>) {
        let id = self.next_id();
        let pids: Vec<u32> = children.iter().filter_map(Child::id).collect();
        let pgid = pgid.or_else(|| pids.first().copied());
        let mut procs: Vec<Proc> = children
            .into_iter()
            .map(|child| Proc {
                kind: Kind::Child(child),
                status: None,
            })
            .collect();
        for (handle, result) in tasks {
            procs.push(Proc {
                kind: Kind::Task { handle, result },
                status: None,
            });
        }
        self.jobs.push(Job {
            id,
            command: command.to_owned(),
            pgid,
            procs,
            readers,
            stopped: false,
            disowned_hup: false,
        });
        (id, pids)
    }

    /// Starts a new foreground command: the next stopped process makes a
    /// new job.
    pub(crate) fn end_stop_group(&mut self) {
        self.stop_group = None;
    }

    /// Keeps a process that `Ctrl-Z` stopped (together with its active output
    /// readers, so PTY stderr capture survives across suspend/resume). Returns
    /// the job id and whether the job is new (so the caller reports it once).
    pub(crate) fn add_stopped(
        &mut self,
        command: &str,
        pgid: Option<u32>,
        child: Child,
        readers: Vec<Reader>,
    ) -> (usize, bool) {
        let child_pid = child.id();
        let proc = Proc {
            kind: Kind::Child(child),
            status: None,
        };
        if let Some(job) = self
            .stop_group
            .and_then(|id| self.jobs.iter_mut().find(|j| j.id == id))
        {
            if job.pgid.is_none() {
                job.pgid = pgid;
            }
            job.procs.push(proc);
            job.readers.extend(readers);
            return (job.id, false);
        }
        let id = self.next_id();
        self.jobs.push(Job {
            id,
            command: command.to_owned(),
            pgid: pgid.or(child_pid),
            procs: vec![proc],
            readers,
            stopped: true,
            disowned_hup: false,
        });
        self.stop_group = Some(id);
        (id, true)
    }

    /// Marks a job as running again (after `SIGCONT`).
    pub(crate) fn set_running(&mut self, id: usize) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            job.stopped = false;
        }
    }

    /// Marks a job as exempt from `SIGHUP` on shell exit (`disown -h`).
    pub(crate) fn set_nohup(&mut self, id: usize) -> bool {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            job.disowned_hup = true;
            true
        } else {
            false
        }
    }

    /// Whether job `id` is currently running (not stopped or done).
    pub(crate) fn is_running(&mut self, id: usize) -> bool {
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return false;
        };
        job.poll();
        matches!(job.state(), JobState::Running)
    }

    /// Adds a job that runs inside the shell process as a task. The task
    /// stores its status in `result` when it ends.
    pub(crate) fn add_task(
        &mut self,
        command: &str,
        handle: JoinHandle<i32>,
        result: Arc<Mutex<Option<i32>>>,
    ) -> usize {
        let id = self.next_id();
        self.jobs.push(Job {
            id,
            command: command.to_owned(),
            pgid: None,
            procs: vec![Proc {
                kind: Kind::Task { handle, result },
                status: None,
            }],
            readers: Vec::new(),
            stopped: false,
            disowned_hup: false,
        });
        id
    }

    pub(crate) fn list(&mut self) -> Vec<JobInfo> {
        self.jobs.iter_mut().for_each(Job::poll);
        self.jobs.iter().map(Job::info).collect()
    }

    pub(crate) fn reap(&mut self) -> Vec<JobInfo> {
        self.jobs.iter_mut().for_each(Job::poll);
        let (done, running): (Vec<_>, Vec<_>) = std::mem::take(&mut self.jobs)
            .into_iter()
            .partition(|j| matches!(j.state(), JobState::Done(_)));
        self.jobs = running;
        done.iter().map(Job::info).collect()
    }

    /// Jobs that were running or stopped when last checked.
    pub(crate) fn active(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| !matches!(j.state(), JobState::Done(_)))
            .count()
    }

    pub(crate) fn ids(&self) -> Vec<usize> {
        self.jobs.iter().map(|j| j.id).collect()
    }

    pub(crate) fn command(&self, id: usize) -> Option<String> {
        self.jobs
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.command.clone())
    }

    pub(crate) fn pgid(&self, id: usize) -> Option<u32> {
        self.jobs.iter().find(|j| j.id == id).and_then(|j| j.pgid)
    }

    pub(crate) fn resolve(&self, spec: Option<&str>) -> Option<usize> {
        match spec {
            None | Some("%" | "%%" | "%+") => self.jobs.last().map(|j| j.id),
            Some("%-") => self
                .jobs
                .len()
                .checked_sub(2)
                .and_then(|i| self.jobs.get(i))
                .map(|j| j.id),
            Some(s) => {
                let id = s.strip_prefix('%').unwrap_or(s).parse().ok()?;
                self.jobs.iter().any(|j| j.id == id).then_some(id)
            }
        }
    }

    /// The job that holds process `pid`.
    pub(crate) fn by_pid(&self, pid: u32) -> Option<usize> {
        self.jobs
            .iter()
            .find(|j| {
                j.procs
                    .iter()
                    .any(|p| matches!(&p.kind, Kind::Child(c) if c.id() == Some(pid)))
            })
            .map(|j| j.id)
    }

    /// Removes a job from the table without stopping it.
    pub(crate) fn remove(&mut self, id: usize) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(|j| j.id != id);
        self.jobs.len() != before
    }

    /// Sends `sig` (`None` means signal 0 existence test) to job `id`.
    pub(crate) fn signal_job(&mut self, id: usize, sig: Option<Signal>) -> bool {
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return false;
        };
        job.send_signal(sig)
    }

    /// Sends `SIGHUP` (and `SIGCONT` if stopped) to every active job that has
    /// not been exempted via `disown -h`.
    pub(crate) fn hangup_all(&mut self) {
        for job in &mut self.jobs {
            job.poll();
            if matches!(job.state(), JobState::Done(_)) || job.disowned_hup {
                continue;
            }
            let was_stopped = job.stopped;
            job.send_signal(Some(Signal::HUP));
            if was_stopped {
                job.send_signal(Some(Signal::CONT));
            }
        }
    }

    /// Waits for a job in the foreground. Transfers terminal foreground group
    /// when `job_control` is on, and detects both `Ctrl-Z` via `fg` and real
    /// child stop events via `waitid(WSTOPPED)`.
    pub(crate) async fn wait(
        &mut self,
        id: usize,
        fg: &ForegroundHandle,
        job_control: bool,
        interactive: bool,
    ) -> io::Result<Option<WaitOutcome>> {
        let Some(pos) = self.jobs.iter().position(|j| j.id == id) else {
            return Ok(None);
        };
        let mut job = self.jobs.remove(pos);
        job.stopped = false;
        fg.clear_stop();
        let pids = job.live_pids();
        fg.set_group(job.pgid, pids);
        let _tty_guard = TerminalGuard::transfer(job_control, interactive, job.pgid);
        let mut sigchld = unix_signal(SignalKind::child()).ok();
        let mut status = 0;
        for i in 0..job.procs.len() {
            let Some(p) = job.procs.get_mut(i) else {
                break;
            };
            let outcome = match (p.status, &mut p.kind) {
                (Some(s), _) => Ok(s),
                (None, Kind::Child(c)) => {
                    let pid = c.id();
                    loop {
                        let waited = tokio::select! {
                            s = c.wait() => match s {
                                Ok(st) => Some(Ok(exit_code(st))),
                                Err(e) => {
                                    fg.set(Vec::new());
                                    return Err(e);
                                }
                            },
                            () = fg.stopped() => Some(Err(STOPPED_STATUS)),
                            _ = async {
                                if let Some(s) = sigchld.as_mut() {
                                    s.recv().await
                                } else {
                                    std::future::pending::<Option<()>>().await
                                }
                            } => {
                                pid.and_then(child_stopped).map(Err)
                            }
                        };
                        if let Some(res) = waited {
                            break res;
                        }
                    }
                }
                (None, Kind::Task { handle, .. }) => Ok(handle.await.unwrap_or(1)),
            };
            match outcome {
                Ok(code) => {
                    p.status = Some(code);
                    status = code;
                }
                Err(stop_code) => {
                    fg.set(Vec::new());
                    job.stopped = true;
                    let command = job.command.clone();
                    self.jobs.push(job);
                    return Ok(Some(WaitOutcome::Stopped {
                        command,
                        status: stop_code,
                    }));
                }
            }
        }
        fg.set(Vec::new());
        Ok(Some(WaitOutcome::Finished {
            status,
            readers: job.readers,
        }))
    }

    /// Waits for any single job (optionally restricted to `filter`) to finish
    /// and returns its exit status (`wait -n`). Returns `Ok(None)` when no
    /// matching jobs exist.
    pub(crate) async fn wait_any(&mut self, filter: Option<&[usize]>) -> io::Result<Option<i32>> {
        let mut sigchld = unix_signal(SignalKind::child()).ok();
        loop {
            let mut has_match = false;
            let mut done_pos = None;
            for (idx, job) in self.jobs.iter_mut().enumerate() {
                if let Some(ids) = filter
                    && !ids.contains(&job.id)
                {
                    continue;
                }
                has_match = true;
                job.poll();
                if let JobState::Done(code) = job.state() {
                    done_pos = Some((idx, code));
                    break;
                }
            }
            if let Some((idx, code)) = done_pos {
                self.jobs.remove(idx);
                return Ok(Some(code));
            }
            if !has_match {
                return Ok(None);
            }
            tokio::select! {
                _ = async {
                    if let Some(s) = sigchld.as_mut() {
                        s.recv().await
                    } else {
                        std::future::pending::<Option<()>>().await
                    }
                } => {}
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }
}
