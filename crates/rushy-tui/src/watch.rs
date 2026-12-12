//! Config hot-reload: watches the config directory (and an optional project
//! directory for `.xsh.toml`) for changes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, PollWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::{Receiver, Sender, channel};

use crate::Result;

const DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_DEBOUNCE: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const PROJECT_CONFIG_FILE: &str = ".xsh.toml";

/// Whether `path` names a per-project `.xsh.toml` file.
#[must_use]
pub fn is_project_config_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(PROJECT_CONFIG_FILE))
}

/// Whether a change to `path` can affect the configuration: TOML, `.xsh.toml`,
/// `init.xsh`, bundle scripts, and README files. Databases, sockets,
/// extensionless temp/lock files, and other hidden files (such as Finder's
/// `.DS_Store`) are ignored.
#[must_use]
pub fn is_config_path(path: &Path) -> bool {
    if is_project_config_path(path) {
        return true;
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
    {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        None => false,
        Some(e) => matches!(
            e.to_ascii_lowercase().as_str(),
            "toml" | "rushy" | "xsh" | "md"
        ),
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_relevant_event_path(path: &Path, root: &Path, root_canon: &Path) -> bool {
    if path == root || path == root_canon {
        return false;
    }
    if path.starts_with(root) || path.starts_with(root_canon) {
        is_config_path(path)
    } else {
        // Events from a watched project directory should only fire on
        // `.xsh.toml`, not on unrelated repo files like `Cargo.toml` or `README.md`.
        is_project_config_path(path)
    }
}

fn handler(
    tx: Sender<()>,
    root: PathBuf,
    root_canon: PathBuf,
) -> impl FnMut(notify::Result<Event>) + Send + 'static {
    move |res| {
        if let Ok(ev) = res {
            let kind_ok = matches!(
                ev.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            );
            if kind_ok
                && ev
                    .paths
                    .iter()
                    .any(|p| is_relevant_event_path(p, &root, &root_canon))
            {
                // One pending signal is enough: `changed` drains bursts, and a
                // full queue already means "something changed".
                let _ = tx.try_send(());
            }
        }
    }
}

/// Watches the config directory recursively (and optionally a project
/// directory non-recursively for `.xsh.toml`) and reports batches of changes.
///
/// It uses `FSEvents` and falls back to polling every 500 ms when that cannot
/// start, for example when the directory is on a network filesystem.
pub struct ConfigWatcher {
    watcher: Box<dyn Watcher + Send>,
    rx: Receiver<()>,
    polling: bool,
    root_canon: PathBuf,
    watched_project: Option<PathBuf>,
}

impl std::fmt::Debug for ConfigWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigWatcher")
            .field("polling", &self.polling)
            .field("watched_project", &self.watched_project)
            .finish_non_exhaustive()
    }
}

impl ConfigWatcher {
    /// Starts watching `dir`, creating it if needed.
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be created or neither watcher can start.
    pub fn new(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let root = dir.to_path_buf();
        let root_canon = canonical_or_self(dir);
        let (tx, rx) = channel(1);
        let native =
            notify::recommended_watcher(handler(tx.clone(), root.clone(), root_canon.clone()))
                .and_then(|mut w| {
                    w.watch(dir, RecursiveMode::Recursive)?;
                    Ok(w)
                });
        let (watcher, polling): (Box<dyn Watcher + Send>, bool) = if let Ok(w) = native {
            (Box::new(w), false)
        } else {
            let mut w = PollWatcher::new(
                handler(tx, root, root_canon.clone()),
                notify::Config::default().with_poll_interval(POLL_INTERVAL),
            )?;
            w.watch(dir, RecursiveMode::Recursive)?;
            (Box::new(w), true)
        };
        Ok(Self {
            watcher,
            rx,
            polling,
            root_canon,
            watched_project: None,
        })
    }

    /// Whether the polling fallback is in use.
    #[must_use]
    pub fn is_polling(&self) -> bool {
        self.polling
    }

    /// Currently watched project directory for `.xsh.toml`, if any.
    #[must_use]
    pub fn watched_project(&self) -> Option<&Path> {
        self.watched_project.as_deref()
    }

    /// Switches the optional non-recursive project watch to `dir` (only
    /// `.xsh.toml` events inside `dir` trigger [`ConfigWatcher::changed`]).
    /// Pass `None` to stop watching any project directory.
    ///
    /// # Errors
    ///
    /// Fails if the new directory cannot be watched.
    pub fn watch_project(&mut self, dir: Option<&Path>) -> Result<()> {
        let target = dir
            .filter(|d| d.is_dir())
            .map(canonical_or_self)
            .filter(|d| !d.starts_with(&self.root_canon));

        if self.watched_project == target {
            return Ok(());
        }
        if let Some(old) = self.watched_project.take() {
            let _ = self.watcher.unwatch(&old);
        }
        if let Some(new_dir) = target {
            self.watcher.watch(&new_dir, RecursiveMode::NonRecursive)?;
            self.watched_project = Some(new_dir);
        }
        Ok(())
    }

    /// Updates the project watch for `cwd` on `cd`: watches the nearest
    /// ancestor containing `.xsh.toml`, or `cwd` itself so creating a new
    /// `.xsh.toml` is detected.
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be watched.
    pub fn watch_project_for_cwd(&mut self, cwd: &Path) -> Result<()> {
        let target = cwd
            .ancestors()
            .find(|d| d.join(PROJECT_CONFIG_FILE).is_file())
            .or(Some(cwd));
        self.watch_project(target)
    }

    /// Waits for a change, then until the directory is quiet for 200 ms (capped
    /// at 1 s total debounce wait). Returns `false` when the watcher has stopped.
    pub async fn changed(&mut self) -> bool {
        if self.rx.recv().await.is_none() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + MAX_DEBOUNCE;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = DEBOUNCE.min(remaining);
            match tokio::time::timeout(wait, self.rx.recv()).await {
                Ok(Some(())) => {}
                Ok(None) | Err(_) => break,
            }
        }
        true
    }
}
