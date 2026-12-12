//! Deciding which bundles are active and applying their effects to the shell.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobMatcher};
use rushy_core::ShellState;

use crate::manifest::{HookEvent, Segment};
use crate::store::Installed;

/// Whether `name` is an executable on `path` (a `PATH`-style list).
#[must_use]
pub fn on_path(name: &str, path: &OsStr) -> bool {
    if name.is_empty() || name.contains(['/', '\\']) {
        return false;
    }
    std::env::split_paths(path).any(|dir| is_executable(&dir.join(name)))
}

fn on_path_dirs(name: &str, dirs: &[PathBuf]) -> bool {
    if name.is_empty() || name.contains(['/', '\\']) {
        return false;
    }
    dirs.iter().any(|dir| is_executable(&dir.join(name)))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn is_literal_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['*', '?', '[', ']', '{', '}', '\\', '/'])
}

fn entry_exists(dir: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok()
}

fn entry_matches(dir: &Path, m: &GlobMatcher) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| m.is_match(Path::new(&e.file_name())))
    })
}

/// Precompiled representation of a `bundle.detect` pattern.
#[derive(Debug, Clone)]
pub(crate) enum CompiledDetect {
    /// Exact entry name in `$PWD`.
    Literal(String),
    /// Exact entry name in `$PWD` or any ancestor (`**/<literal>`).
    AncestorLiteral(String),
    /// Glob matching an entry name in `$PWD`.
    Glob(GlobMatcher),
    /// Glob matching an entry name in `$PWD` or any ancestor (`**/<glob>`).
    AncestorGlob(GlobMatcher),
    /// Empty or syntactically invalid pattern; never matches.
    Invalid,
}

impl CompiledDetect {
    pub(crate) fn compile(pattern: &str) -> Self {
        if pattern.is_empty() {
            return Self::Invalid;
        }
        if let Some(rest) = pattern.strip_prefix("**/") {
            if is_literal_name(rest) {
                return Self::AncestorLiteral(rest.to_owned());
            }
            if rest.is_empty() {
                return Self::Invalid;
            }
            return Glob::new(rest)
                .ok()
                .map_or(Self::Invalid, |g| Self::AncestorGlob(g.compile_matcher()));
        }
        if is_literal_name(pattern) {
            return Self::Literal(pattern.to_owned());
        }
        Glob::new(pattern)
            .ok()
            .map_or(Self::Invalid, |g| Self::Glob(g.compile_matcher()))
    }

    pub(crate) fn compile_all(patterns: &[String]) -> Vec<Self> {
        patterns.iter().map(|p| Self::compile(p)).collect()
    }

    pub(crate) fn matches(&self, cwd: &Path) -> bool {
        match self {
            Self::Literal(name) => entry_exists(cwd, name),
            Self::AncestorLiteral(name) => cwd.ancestors().any(|d| entry_exists(d, name)),
            Self::Glob(m) => entry_matches(cwd, m),
            Self::AncestorGlob(m) => cwd.ancestors().any(|d| entry_matches(d, m)),
            Self::Invalid => false,
        }
    }
}

/// Whether one `detect` pattern matches for `cwd`.
#[must_use]
pub fn detect(pattern: &str, cwd: &Path) -> bool {
    CompiledDetect::compile(pattern).matches(cwd)
}

/// Whether `bundle` should be active in `cwd` with the given `PATH`.
#[must_use]
pub fn is_active(bundle: &Installed, cwd: &Path, path: &OsStr) -> bool {
    let rules = &bundle.manifest.bundle;
    bundle.detectors.iter().all(|d| d.matches(cwd))
        && rules.requires_commands.iter().all(|c| on_path(c, path))
}

/// Everything the active bundles contribute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Effects {
    /// Names of active bundles, sorted.
    pub active: BTreeSet<String>,
    /// Merged aliases (later bundles win).
    pub aliases: BTreeMap<String, String>,
    /// Merged variables.
    pub env: BTreeMap<String, String>,
    /// Prompt segments by name.
    pub segments: BTreeMap<String, Segment>,
    /// Commands with bundle completions.
    pub completions: BTreeMap<String, Vec<String>>,
}

/// Active bundle effects plus saved pre-existing user values so deactivating a
/// bundle restores what the user had before instead of blindly unsetting it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveState {
    /// Currently applied bundle effects.
    pub effects: Effects,
    /// Saved pre-existing user environment variables (`None` means unset before
    /// activation).
    pub prev_env: BTreeMap<String, Option<String>>,
    /// Saved pre-existing user aliases (`None` means unset before activation).
    pub prev_aliases: BTreeMap<String, Option<String>>,
    prev_env_exported: BTreeMap<String, bool>,
}

impl ActiveState {
    /// Empty state with no active bundles.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Currently active bundle effects.
    #[must_use]
    pub fn effects(&self) -> &Effects {
        &self.effects
    }

    /// Transitions `state` from `self.effects` to `next`, saving pre-existing
    /// user env/aliases on activation, preserving user overrides made while a
    /// bundle is active, and restoring saved user values on deactivation.
    pub fn apply(&mut self, next: Effects, state: &mut ShellState) {
        for (k, prev_v) in &self.effects.aliases {
            if !next.aliases.contains_key(k) {
                let saved = self.prev_aliases.remove(k);
                if state.aliases().get(k) == Some(prev_v) {
                    match saved {
                        Some(Some(orig)) => state.set_alias(k.clone(), orig),
                        Some(None) | None => {
                            state.remove_alias(k);
                        }
                    }
                }
            }
        }
        for (k, prev_v) in &self.effects.env {
            if !next.env.contains_key(k) {
                let saved = self.prev_env.remove(k);
                let was_exported = self.prev_env_exported.remove(k).unwrap_or(true);
                if state.var(k) == Some(prev_v.as_str()) {
                    match saved {
                        Some(Some(orig)) => {
                            if was_exported {
                                state.set_env(k.clone(), orig);
                            } else {
                                state.set_var(k.clone(), orig);
                                state.set_exported(k, false);
                            }
                        }
                        Some(None) | None => state.unset_var(k),
                    }
                }
            }
        }
        for (k, v) in &next.aliases {
            if let Some(prev_v) = self.effects.aliases.get(k) {
                if prev_v != v && state.aliases().get(k) == Some(prev_v) {
                    state.set_alias(k.clone(), v.clone());
                }
            } else {
                self.prev_aliases
                    .entry(k.clone())
                    .or_insert_with(|| state.aliases().get(k).cloned());
                state.set_alias(k.clone(), v.clone());
            }
        }
        for (k, v) in &next.env {
            if is_sensitive_env(k) {
                continue;
            }
            if let Some(prev_v) = self.effects.env.get(k) {
                if prev_v != v && state.var(k) == Some(prev_v.as_str()) {
                    state.set_env(k.clone(), v.clone());
                }
            } else {
                self.prev_env
                    .entry(k.clone())
                    .or_insert_with(|| state.var(k).map(str::to_owned));
                self.prev_env_exported
                    .entry(k.clone())
                    .or_insert_with(|| state.is_exported(k));
                state.set_env(k.clone(), v.clone());
            }
        }
        self.effects = next;
    }

    /// Computes new effects for `cwd`/`path`, applies them to `state`, and
    /// returns any lifecycle hooks that should run.
    pub fn transition(
        &mut self,
        bundles: &[Installed],
        cwd: &Path,
        path: &OsStr,
        disabled: &[String],
        state: &mut ShellState,
    ) -> Vec<(String, String)> {
        let next = Effects::compute(bundles, cwd, path, disabled);
        let hooks = next.hooks(&self.effects, bundles);
        self.apply(next, state);
        hooks
    }
}

fn is_sensitive_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH" | "BASH_ENV" | "ENV" | "GIT_SSH_COMMAND" | "PYTHONSTARTUP"
    ) || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("XSH_")
        || upper.ends_with("_PROXY")
}

impl Effects {
    /// Computes the effects of `bundles` for `cwd`, skipping `disabled`.
    ///
    /// Uses each bundle's precompiled detectors and memoizes `PATH` lookups
    /// and duplicate `detect` patterns across the pass.
    #[must_use]
    pub fn compute(bundles: &[Installed], cwd: &Path, path: &OsStr, disabled: &[String]) -> Self {
        let mut fx = Self::default();
        let path_dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
        let mut cmd_cache: HashMap<&str, bool> = HashMap::new();
        let mut detect_cache: HashMap<&str, bool> = HashMap::new();

        for b in bundles {
            if disabled.iter().any(|d| d == b.name()) {
                continue;
            }
            let rules = &b.manifest.bundle;
            let matched = rules
                .detect
                .iter()
                .zip(&b.detectors)
                .all(|(pat, compiled)| {
                    *detect_cache
                        .entry(pat.as_str())
                        .or_insert_with(|| compiled.matches(cwd))
                });
            if !matched {
                continue;
            }
            let has_cmds = rules.requires_commands.iter().all(|c| {
                *cmd_cache
                    .entry(c.as_str())
                    .or_insert_with(|| on_path_dirs(c, &path_dirs))
            });
            if !has_cmds {
                continue;
            }

            let m = &b.manifest;
            fx.active.insert(b.name().to_owned());
            fx.env.extend(
                m.env
                    .iter()
                    .chain(&b.init.env)
                    .filter(|(k, _)| !is_sensitive_env(k))
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            fx.aliases.extend(m.aliases.clone());
            fx.aliases.extend(b.init.aliases.clone());
            if let Some(s) = &m.prompt {
                fx.segments.insert(s.segment.clone(), s.clone());
            }
            for c in &m.completion.commands {
                let subs = m.completion.subcommands.get(c).cloned().unwrap_or_default();
                fx.completions.entry(c.clone()).or_default().extend(subs);
            }
        }
        fx
    }

    /// Moves `state` from `prev` effects to these, leaving user-set values
    /// alone: an alias or variable is removed only if it still has the value a
    /// bundle gave it, and user overrides on already-active keys are preserved.
    ///
    /// Prefer [`ActiveState::apply`] when you also want pre-existing user
    /// values restored on deactivation.
    pub fn apply(&self, prev: &Self, state: &mut ShellState) {
        for (k, v) in &prev.aliases {
            if !self.aliases.contains_key(k) && state.aliases().get(k) == Some(v) {
                state.remove_alias(k);
            }
        }
        for (k, v) in &prev.env {
            if !self.env.contains_key(k) && state.var(k) == Some(v.as_str()) {
                state.unset_var(k);
            }
        }
        for (k, v) in &self.aliases {
            if let Some(prev_v) = prev.aliases.get(k) {
                if prev_v != v && state.aliases().get(k) == Some(prev_v) {
                    state.set_alias(k.clone(), v.clone());
                }
            } else {
                state.set_alias(k.clone(), v.clone());
            }
        }
        for (k, v) in &self.env {
            if is_sensitive_env(k) {
                continue;
            }
            if let Some(prev_v) = prev.env.get(k) {
                if prev_v != v && state.var(k) == Some(prev_v.as_str()) {
                    state.set_env(k.clone(), v.clone());
                }
            } else {
                state.set_env(k.clone(), v.clone());
            }
        }
    }

    /// Hook commands to run for bundles that started (`Activate`) or stopped
    /// (`Deactivate`) being active between `prev` and `self`, as
    /// `(bundle, command)` pairs.
    #[must_use]
    pub fn hooks(&self, prev: &Self, bundles: &[Installed]) -> Vec<(String, String)> {
        bundles
            .iter()
            .flat_map(|b| {
                let name = b.name();
                let event = match (prev.active.contains(name), self.active.contains(name)) {
                    (false, true) => Some(HookEvent::Activate),
                    (true, false) => Some(HookEvent::Deactivate),
                    _ => None,
                };
                b.manifest
                    .hooks
                    .iter()
                    .filter(move |h| Some(h.on) == event)
                    .map(move |h| (name.to_owned(), h.run.clone()))
            })
            .collect()
    }
}
