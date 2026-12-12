//! SQLite history store with encrypted command and directory columns.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngCore as _;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::crypto::{Cipher, KeySource};
use crate::{Error, Result, fuzzy};

const CHECK_PLAINTEXT: &[u8] = b"rushy-history-v1";
const AAD_COMMAND: &[u8] = b"command";
const AAD_CWD: &[u8] = b"cwd";
const AAD_CHECK: &[u8] = b"check";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS history (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    command BLOB NOT NULL,
    cwd BLOB NOT NULL,
    exit_code INTEGER,
    duration_ms INTEGER,
    host TEXT NOT NULL,
    session_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS history_ts ON history (ts);
";

/// A stored history entry, decrypted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Row id.
    pub id: i64,
    /// Start time in milliseconds since the Unix epoch.
    pub ts: i64,
    /// Command line.
    pub command: String,
    /// Working directory.
    pub cwd: String,
    /// Exit status, if known.
    pub exit_code: Option<i32>,
    /// Run time in milliseconds, if known.
    pub duration_ms: Option<i64>,
    /// Host name.
    pub host: String,
    /// Shell session that ran the command.
    pub session_id: String,
}

/// A command to record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewEntry {
    /// Command line.
    pub command: String,
    /// Working directory.
    pub cwd: String,
    /// Exit status.
    pub exit_code: Option<i32>,
    /// Run time in milliseconds.
    pub duration_ms: Option<i64>,
    /// Host name.
    pub host: String,
    /// Shell session id.
    pub session_id: String,
    /// Start time; `None` means now.
    pub ts: Option<i64>,
}

/// Filter options for [`HistoryStore::search_filtered`] and
/// [`HistoryStore::search_ranked`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryFilter {
    /// Restrict matches to entries recorded in this working directory.
    pub cwd: Option<String>,
    /// Only return entries whose recorded exit code was `0`.
    pub only_success: bool,
    /// Keep at most one (newest) entry per distinct command string.
    pub deduplicate: bool,
}

/// A ranked history search match with score, frequency, and highlight indices.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// Matched history entry.
    pub entry: Entry,
    /// Combined fuzzy + frecency score (higher is better).
    pub score: f64,
    /// Sorted Unicode character indices in `entry.command` that matched `query`.
    pub positions: Vec<u32>,
    /// Number of matching occurrences of `entry.command` in history.
    pub frequency: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheMeta {
    data_version: i64,
    row_count: i64,
    max_id: i64,
    db_mtime: Option<SystemTime>,
    wal_mtime: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct EntryCache {
    meta: CacheMeta,
    entries: Vec<Entry>,
}

/// Encrypted history database.
///
/// Commands and directories are sealed with XChaCha20-Poly1305 before they
/// reach SQLite, so neither the database nor its journal ever holds them in
/// plaintext. Decrypted entries are cached lazily in memory and invalidated
/// automatically if another process modifies the database.
///
/// ```
/// use rushy_history::{HistoryStore, NewEntry, crypto::{Key, KeySource}};
/// # fn main() -> rushy_history::Result<()> {
/// let dir = tempfile::tempdir()?;
/// let mut store = HistoryStore::open(&dir.path().join("h.db"), &KeySource::Key(Key::generate()))?;
/// store.record(&NewEntry { command: "ls".into(), ..NewEntry::default() })?;
/// assert_eq!(store.recent(10)?[0].command, "ls");
/// # Ok(())
/// # }
/// ```
pub struct HistoryStore {
    conn: Connection,
    cipher: Cipher,
    db_path: PathBuf,
    last: Option<String>,
    cache: RefCell<Option<EntryCache>>,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("path", &self.conn.path())
            .field("cipher", &self.cipher)
            .finish_non_exhaustive()
    }
}

/// Milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl HistoryStore {
    /// Opens or creates the database at `path` with a key from `source`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WrongKey`] when the key differs from the one the
    /// database was created with, and database or key errors otherwise.
    pub fn open(path: &Path, source: &KeySource) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
            restrict_permissions(dir, 0o700)?;
        }
        let conn = Connection::open(path)?;
        restrict_permissions(path, 0o600)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;")?;
        conn.execute_batch(SCHEMA)?;
        let user_version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version == 0 {
            conn.execute_batch("PRAGMA user_version = 1;")?;
        }
        // Two shells can create the database at the same moment. The first
        // salt and check written win and everyone reads them back, so no
        // process keeps a key that no longer matches the stored check.
        let is_new = meta(&conn, "check")?.is_none();
        let salt = {
            let mut s = vec![0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut s);
            meta_or_insert(&conn, "salt", &s)?
        };
        let stored_params = read_argon2_params(&conn)?;
        let params = stored_params.clone().unwrap_or_default();
        let (key, used_passphrase) = source.resolve_with_params(&salt, params.clone())?;
        if is_new && used_passphrase && stored_params.is_none() {
            meta_or_insert(
                &conn,
                "argon2_m_cost",
                params.m_cost().to_string().as_bytes(),
            )?;
            meta_or_insert(
                &conn,
                "argon2_t_cost",
                params.t_cost().to_string().as_bytes(),
            )?;
            meta_or_insert(
                &conn,
                "argon2_p_cost",
                params.p_cost().to_string().as_bytes(),
            )?;
        }
        let cipher = Cipher::new(&key);
        let check = match meta(&conn, "check")? {
            Some(check) => check,
            None => meta_or_insert(&conn, "check", &cipher.seal(CHECK_PLAINTEXT, AAD_CHECK)?)?,
        };
        if cipher.open(&check, AAD_CHECK).ok().as_deref() != Some(CHECK_PLAINTEXT) {
            return Err(Error::WrongKey);
        }
        let last = fetch_last_command(&conn, &cipher)?;
        Ok(Self {
            conn,
            cipher,
            db_path: path.to_path_buf(),
            last,
            cache: RefCell::new(None),
        })
    }

    fn read_meta(&self) -> Result<CacheMeta> {
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let (row_count, max_id): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM history",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(CacheMeta {
            data_version,
            row_count,
            max_id,
            db_mtime: file_mtime(&self.db_path),
            wal_mtime: file_mtime(&wal_path(&self.db_path)),
        })
    }

    fn load_all_from_db(&self) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, ts, command, cwd, exit_code, duration_ms, host, session_id
             FROM history ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Option<i32>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, ts, command, cwd, exit_code, duration_ms, host, session_id) = row?;
            out.push(Entry {
                id,
                ts,
                command: self.cipher.open_string(&command, AAD_COMMAND)?,
                cwd: self.cipher.open_string(&cwd, AAD_CWD)?,
                exit_code,
                duration_ms,
                host,
                session_id,
            });
        }
        Ok(out)
    }

    fn with_cached<R>(&self, f: impl FnOnce(&[Entry]) -> R) -> Result<R> {
        let meta = self.read_meta()?;
        let fresh = self.cache.borrow().as_ref().is_some_and(|c| c.meta == meta);
        if !fresh {
            let entries = self.load_all_from_db()?;
            // Re-read metadata after loading so mtime/count reflect what we read.
            let post_meta = self.read_meta()?;
            *self.cache.borrow_mut() = Some(EntryCache {
                meta: post_meta,
                entries,
            });
        }
        let guard = self.cache.borrow();
        let slice = guard.as_ref().map_or(&[][..], |c| c.entries.as_slice());
        Ok(f(slice))
    }

    /// Records a command unless recording is paused or it repeats the
    /// previous command. Returns the new row id.
    ///
    /// # Errors
    ///
    /// Fails on database or encryption errors.
    pub fn record(&mut self, entry: &NewEntry) -> Result<Option<i64>> {
        self.record_with_options(entry, true)
    }

    /// Records a command unless recording is paused or (`ignore_dups` is set
    /// and it repeats the previous command). Returns the new row id.
    ///
    /// # Errors
    ///
    /// Fails on database or encryption errors.
    pub fn record_with_options(
        &mut self,
        entry: &NewEntry,
        ignore_dups: bool,
    ) -> Result<Option<i64>> {
        let command = entry.command.trim();
        if command.is_empty()
            || self.is_paused()?
            || (ignore_dups && self.last.as_deref() == Some(command))
        {
            return Ok(None);
        }
        let ts = entry.ts.unwrap_or_else(now_ms);
        let id = self.insert_at(entry, command, ts)?;
        self.last = Some(command.to_owned());
        let post_meta = self.read_meta().ok();
        let mut cache = self.cache.borrow_mut();
        if let (Some(c), Some(pm)) = (cache.as_mut(), post_meta) {
            if pm.data_version == c.meta.data_version
                && pm.row_count == c.meta.row_count + 1
                && pm.max_id == id
            {
                c.entries.push(Entry {
                    id,
                    ts,
                    command: command.to_owned(),
                    cwd: entry.cwd.clone(),
                    exit_code: entry.exit_code,
                    duration_ms: entry.duration_ms,
                    host: entry.host.clone(),
                    session_id: entry.session_id.clone(),
                });
                c.meta = pm;
            } else {
                *cache = None;
            }
        }
        Ok(Some(id))
    }

    fn insert_at(&self, entry: &NewEntry, command: &str, ts: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO history (ts, command, cwd, exit_code, duration_ms, host, session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ts,
                self.cipher.seal(command.as_bytes(), AAD_COMMAND)?,
                self.cipher.seal(entry.cwd.as_bytes(), AAD_CWD)?,
                entry.exit_code,
                entry.duration_ms,
                entry.host,
                entry.session_id,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The newest `limit` entries, oldest first.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn recent(&self, limit: usize) -> Result<Vec<Entry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.with_cached(|entries| {
            let start = entries.len().saturating_sub(limit);
            entries.get(start..).unwrap_or_default().to_vec()
        })
    }

    /// The newest `limit` entries with full metadata (`command`, `cwd`,
    /// `exit_code`, `duration_ms`, `ts`, `host`, `session_id`), oldest first.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn recent_entries(&self, limit: usize) -> Result<Vec<Entry>> {
        self.recent(limit)
    }

    /// All entries, oldest first.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn all(&self) -> Result<Vec<Entry>> {
        self.with_cached(<[Entry]>::to_vec)
    }

    /// Fuzzy search, best match first, one entry per distinct command
    /// (the newest occurrence).
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Entry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.with_cached(|entries| {
            let mut seen = HashSet::new();
            let keep: Vec<usize> = (0..entries.len())
                .rev()
                .filter(|&i| {
                    entries
                        .get(i)
                        .is_some_and(|e| seen.insert(e.command.as_str()))
                })
                .collect();
            let commands: Vec<&str> = keep
                .iter()
                .filter_map(|&i| entries.get(i).map(|e| e.command.as_str()))
                .collect();
            let order = fuzzy::rank(query, &commands);
            order
                .into_iter()
                .take(limit)
                .filter_map(|i| keep.get(i).and_then(|&j| entries.get(j).cloned()))
                .collect()
        })
    }

    /// Filtered fuzzy search with frecency weighting and highlight indices.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn search_filtered(
        &self,
        query: &str,
        filter: &HistoryFilter,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_ranked(query, None, filter, limit)
    }

    /// Like [`HistoryStore::search_filtered`], also boosting entries recorded in
    /// `prefer_cwd` (or its subdirectories) without hiding entries from other
    /// directories.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn search_ranked(
        &self,
        query: &str,
        prefer_cwd: Option<&str>,
        filter: &HistoryFilter,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let now = now_ms();
        let req_cwd = filter.cwd.as_deref().map(normalize_dir);
        let boost_cwd = prefer_cwd.map(normalize_dir);
        self.with_cached(|entries| {
            let mut cmd_stats: HashMap<&str, (f64, usize)> = HashMap::new();
            let mut candidates: Vec<&Entry> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();

            // Iterate newest-first so deduplication keeps the latest entry.
            for e in entries.iter().rev() {
                if filter.only_success && e.exit_code != Some(0) {
                    continue;
                }
                if let Some(target) = req_cwd
                    && normalize_dir(&e.cwd) != target
                {
                    continue;
                }
                let stat = cmd_stats.entry(e.command.as_str()).or_insert((0.0, 0));
                stat.0 += recency_weight(e.ts, now);
                stat.1 += 1;
                if !filter.deduplicate || seen.insert(e.command.as_str()) {
                    candidates.push(e);
                }
            }

            let mut hits: Vec<SearchHit> = if query.trim().is_empty() {
                candidates
                    .into_iter()
                    .map(|e| {
                        let (cmd_frec, freq) = cmd_stats
                            .get(e.command.as_str())
                            .copied()
                            .unwrap_or((0.0, 1));
                        let base = if filter.deduplicate {
                            cmd_frec
                        } else {
                            recency_weight(e.ts, now)
                        };
                        let mult = cwd_boost(&e.cwd, boost_cwd);
                        SearchHit {
                            entry: e.clone(),
                            score: base * mult,
                            positions: Vec::new(),
                            frequency: freq,
                        }
                    })
                    .collect()
            } else {
                let commands: Vec<&str> = candidates.iter().map(|e| e.command.as_str()).collect();
                fuzzy::rank_with_indices(query, &commands)
                    .into_iter()
                    .filter_map(|m| {
                        let e = *candidates.get(m.index)?;
                        let (cmd_frec, freq) = cmd_stats
                            .get(e.command.as_str())
                            .copied()
                            .unwrap_or((0.0, 1));
                        let base = if filter.deduplicate {
                            cmd_frec
                        } else {
                            recency_weight(e.ts, now)
                        };
                        let mult = cwd_boost(&e.cwd, boost_cwd);
                        let score = f64::from(m.score) * (1.0 + base.ln_1p() * 0.25) * mult;
                        Some(SearchHit {
                            entry: e.clone(),
                            score,
                            positions: m.positions,
                            frequency: freq,
                        })
                    })
                    .collect()
            };

            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| b.entry.id.cmp(&a.entry.id))
            });
            hits.truncate(limit);
            hits
        })
    }

    /// Computes frecency-ranked directories from recorded `cwd` and `ts`
    /// entries, optionally filtered and ranked by `query` (for a built-in `z`
    /// directory jumper).
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn top_dirs(&self, query: &str, limit: usize) -> Result<Vec<(String, f64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let now = now_ms();
        self.with_cached(|entries| {
            let mut totals: HashMap<&str, f64> = HashMap::new();
            for e in entries {
                let dir = e.cwd.trim();
                if dir.is_empty() {
                    continue;
                }
                let dir = normalize_dir(dir);
                *totals.entry(dir).or_insert(0.0) += recency_weight(e.ts, now);
            }
            let mut ranked: Vec<(String, f64)> = if query.trim().is_empty() {
                totals
                    .into_iter()
                    .map(|(dir, score)| (dir.to_owned(), score))
                    .collect()
            } else {
                let dirs: Vec<(&str, f64)> = totals.into_iter().collect();
                let paths: Vec<&str> = dirs.iter().map(|&(d, _)| d).collect();
                fuzzy::rank_with_indices(query, &paths)
                    .into_iter()
                    .filter_map(|m| {
                        let &(dir, frecency) = dirs.get(m.index)?;
                        let score = f64::from(m.score) * (1.0 + frecency.ln_1p() * 0.35);
                        Some((dir.to_owned(), score))
                    })
                    .collect()
            };
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(limit);
            ranked
        })
    }

    /// Deletes a single entry by row `id`. Returns `true` if a row was removed.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn delete_entry(&mut self, id: i64) -> Result<bool> {
        let deleted = self
            .conn
            .execute("DELETE FROM history WHERE id = ?1", [id])?;
        if deleted == 0 {
            return Ok(false);
        }
        let post_meta = self.read_meta().ok();
        let mut cache = self.cache.borrow_mut();
        let mut last_from_cache = None;
        if let (Some(c), Some(pm)) = (cache.as_mut(), post_meta) {
            if pm.data_version == c.meta.data_version
                && pm.row_count + i64::try_from(deleted).unwrap_or(0) == c.meta.row_count
            {
                c.entries.retain(|e| e.id != id);
                c.meta = pm;
                last_from_cache = Some(c.entries.last().map(|e| e.command.clone()));
            } else {
                *cache = None;
            }
        }
        drop(cache);
        self.last = match last_from_cache {
            Some(v) => v,
            None => fetch_last_command(&self.conn, &self.cipher)?,
        };
        Ok(true)
    }

    /// Deletes the oldest entries so at most `max_entries` remain. Returns the
    /// number of deleted rows.
    ///
    /// # Errors
    ///
    /// Fails on database or decryption errors.
    pub fn prune_older_than(&mut self, max_entries: usize) -> Result<usize> {
        let deleted = if max_entries == 0 {
            self.conn.execute("DELETE FROM history", [])?
        } else {
            let keep = i64::try_from(max_entries).unwrap_or(i64::MAX);
            self.conn.execute(
                "DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY id DESC LIMIT ?1)",
                [keep],
            )?
        };
        if deleted == 0 {
            return Ok(0);
        }
        let post_meta = self.read_meta().ok();
        let mut cache = self.cache.borrow_mut();
        let mut last_from_cache = None;
        if let (Some(c), Some(pm)) = (cache.as_mut(), post_meta) {
            if pm.data_version == c.meta.data_version
                && pm.row_count + i64::try_from(deleted).unwrap_or(0) == c.meta.row_count
            {
                let drop_n = c.entries.len().saturating_sub(max_entries);
                c.entries.drain(..drop_n);
                c.meta = pm;
                last_from_cache = Some(c.entries.last().map(|e| e.command.clone()));
            } else {
                *cache = None;
            }
        }
        drop(cache);
        self.last = match last_from_cache {
            Some(v) => v,
            None => fetch_last_command(&self.conn, &self.cipher)?,
        };
        Ok(deleted)
    }

    /// Writes all entries as a JSON array.
    ///
    /// # Errors
    ///
    /// Fails on database, decryption, or write errors.
    pub fn export_json(&self, out: impl std::io::Write) -> Result<()> {
        serde_json::to_writer_pretty(out, &self.all()?)?;
        Ok(())
    }

    /// Imports entries from a JSON array produced by [`HistoryStore::export_json`].
    /// Returns the number of entries added; blank commands are skipped.
    ///
    /// # Errors
    ///
    /// Fails on malformed JSON or database errors.
    pub fn import_json(&mut self, input: impl std::io::Read) -> Result<usize> {
        let entries: Vec<Entry> = serde_json::from_reader(input)?;
        let tx = self.conn.unchecked_transaction()?;
        let mut inserted = Vec::with_capacity(entries.len());
        for e in &entries {
            let command = e.command.trim();
            if command.is_empty() {
                continue;
            }
            let new = NewEntry {
                command: e.command.clone(),
                cwd: e.cwd.clone(),
                exit_code: e.exit_code,
                duration_ms: e.duration_ms,
                host: e.host.clone(),
                session_id: e.session_id.clone(),
                ts: Some(e.ts),
            };
            let id = self.insert_at(&new, command, e.ts)?;
            inserted.push(Entry {
                id,
                ts: e.ts,
                command: command.to_owned(),
                cwd: e.cwd.clone(),
                exit_code: e.exit_code,
                duration_ms: e.duration_ms,
                host: e.host.clone(),
                session_id: e.session_id.clone(),
            });
        }
        tx.commit()?;
        let added = inserted.len();
        if let Some(last) = inserted.last() {
            self.last = Some(last.command.clone());
        } else {
            self.last = fetch_last_command(&self.conn, &self.cipher)?;
        }
        let post_meta = self.read_meta().ok();
        let mut cache = self.cache.borrow_mut();
        if let (Some(c), Some(pm)) = (cache.as_mut(), post_meta) {
            if pm.data_version == c.meta.data_version
                && pm.row_count == c.meta.row_count + i64::try_from(added).unwrap_or(0)
            {
                c.entries.extend(inserted);
                c.meta = pm;
            } else {
                *cache = None;
            }
        }
        Ok(added)
    }

    /// Deletes every entry.
    ///
    /// # Errors
    ///
    /// Fails on database errors.
    pub fn clear(&mut self) -> Result<()> {
        self.conn.execute("DELETE FROM history", [])?;
        self.conn.execute_batch("VACUUM")?;
        self.last = None;
        let post_meta = self.read_meta().ok();
        let mut cache = self.cache.borrow_mut();
        *cache = post_meta.map(|meta| EntryCache {
            meta,
            entries: Vec::new(),
        });
        Ok(())
    }

    /// Stops recording until [`HistoryStore::resume`]; persists across sessions.
    ///
    /// # Errors
    ///
    /// Fails on database errors.
    pub fn pause(&self) -> Result<()> {
        set_meta(&self.conn, "paused", b"1")
    }

    /// Resumes recording.
    ///
    /// # Errors
    ///
    /// Fails on database errors.
    pub fn resume(&self) -> Result<()> {
        self.conn
            .execute("DELETE FROM meta WHERE k = 'paused'", [])?;
        Ok(())
    }

    /// Whether recording is paused.
    ///
    /// # Errors
    ///
    /// Fails on database errors.
    pub fn is_paused(&self) -> Result<bool> {
        Ok(meta(&self.conn, "paused")?.is_some())
    }
}

fn fetch_last_command(conn: &Connection, cipher: &Cipher) -> Result<Option<String>> {
    let raw: Option<Vec<u8>> = conn
        .query_row(
            "SELECT command FROM history ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|bytes| cipher.open_string(&bytes, AAD_COMMAND))
        .transpose()
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn wal_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn normalize_dir(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

fn cwd_boost(entry_cwd: &str, prefer_cwd: Option<&str>) -> f64 {
    let Some(pref) = prefer_cwd else {
        return 1.0;
    };
    let norm = normalize_dir(entry_cwd);
    if norm == pref {
        1.5
    } else if pref == "/" && norm.starts_with('/')
        || norm
            .strip_prefix(pref)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        1.2
    } else {
        1.0
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "millisecond age precision is sufficient for frecency decay"
)]
fn recency_weight(ts: i64, now: i64) -> f64 {
    let age_secs = now.saturating_sub(ts).max(0) as f64 / 1_000.0;
    let age_hours = age_secs / 3_600.0;
    let decay = (-age_hours * std::f64::consts::LN_2 / 168.0).exp();
    let recent_bonus = 1.0 / (1.0 + age_hours / 4.0);
    decay + recent_bonus
}

fn meta(conn: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row("SELECT v FROM meta WHERE k = ?1", [key], |r| r.get(0))
        .optional()?)
}

/// Stores `value` under `key` unless a value is already there, and returns
/// the stored value.
fn meta_or_insert(conn: &Connection, key: &str, value: &[u8]) -> Result<Vec<u8>> {
    conn.execute(
        "INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)",
        params![key, value],
    )?;
    meta(conn, key)?.ok_or(Error::Db(rusqlite::Error::QueryReturnedNoRows))
}

#[cfg(unix)]
fn restrict_permissions(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

fn read_u32_meta(conn: &Connection, key: &str) -> Result<Option<u32>> {
    let Some(bytes) = meta(conn, key)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| Error::Crypto(format!("invalid {key} metadata: {e}")))?;
    let val = text
        .parse::<u32>()
        .map_err(|e| Error::Crypto(format!("invalid {key} metadata: {e}")))?;
    Ok(Some(val))
}

fn read_argon2_params(conn: &Connection) -> Result<Option<argon2::Params>> {
    match (
        read_u32_meta(conn, "argon2_m_cost")?,
        read_u32_meta(conn, "argon2_t_cost")?,
        read_u32_meta(conn, "argon2_p_cost")?,
    ) {
        (Some(m), Some(t), Some(p)) => Ok(Some(
            argon2::Params::new(m, t, p, None).map_err(|e| Error::Crypto(e.to_string()))?,
        )),
        (None, None, None) => Ok(None),
        _ => Err(Error::Crypto(
            "incomplete Argon2id parameters in history metadata".into(),
        )),
    }
}

fn set_meta(conn: &Connection, key: &str, value: &[u8]) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        params![key, value],
    )?;
    Ok(())
}
