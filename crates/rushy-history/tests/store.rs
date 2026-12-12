use std::error::Error;

use rushy_history::crypto::{Key, KeySource};
use rushy_history::{HistoryFilter, HistoryStore, NewEntry, now_ms};
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn Error>>;

fn entry(command: &str) -> NewEntry {
    NewEntry {
        command: command.into(),
        cwd: "/srv/project-zeta".into(),
        exit_code: Some(0),
        duration_ms: Some(12),
        host: "box".into(),
        session_id: "s1".into(),
        ts: None,
    }
}

#[test]
fn round_trip_and_dedupe() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let key = KeySource::Key(Key::from_bytes([7; 32]));
    {
        let mut store = HistoryStore::open(&path, &key)?;
        assert!(store.record(&entry("git status"))?.is_some());
        assert!(store.record(&entry("git status"))?.is_none());
        store.record(&entry("cargo test"))?;
        store.record(&entry("git status"))?;
    }
    let store = HistoryStore::open(&path, &key)?;
    let cmds: Vec<String> = store.all()?.into_iter().map(|e| e.command).collect();
    assert_eq!(cmds, ["git status", "cargo test", "git status"]);
    let found = store.search("gitst", 10)?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].command, "git status");
    assert_eq!(found[0].cwd, "/srv/project-zeta");
    Ok(())
}

#[test]
fn commands_are_encrypted_at_rest() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let mut store = HistoryStore::open(&path, &KeySource::Key(Key::generate()))?;
    store.record(&entry("echo super-secret-token-4242"))?;
    drop(store);
    let mut bytes = std::fs::read(&path)?;
    for suffix in ["-wal", "-journal"] {
        if let Ok(extra) = std::fs::read(dir.path().join(format!("h.db{suffix}"))) {
            bytes.extend(extra);
        }
    }
    let hay = String::from_utf8_lossy(&bytes);
    assert!(!hay.contains("super-secret-token-4242"));
    assert!(!hay.contains("project-zeta"));
    Ok(())
}

#[test]
fn wrong_key_is_rejected() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let pass = |p: &str| KeySource::Passphrase(Zeroizing::new(p.to_owned()));
    HistoryStore::open(&path, &pass("right"))?.record(&entry("ls"))?;
    assert!(matches!(
        HistoryStore::open(&path, &pass("wrong")),
        Err(rushy_history::Error::WrongKey)
    ));
    assert_eq!(HistoryStore::open(&path, &pass("right"))?.all()?.len(), 1);
    Ok(())
}

/// Regression: two shells opening a fresh database at once could each write
/// their own salt and check, leaving one of them encrypting with a key that
/// no longer matched the stored check.
#[test]
fn concurrent_first_open_agrees_on_one_key() -> TestResult {
    const N: usize = 6;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(N));
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || -> Result<(), String> {
                let pass = KeySource::Passphrase(Zeroizing::new("same".to_owned()));
                barrier.wait();
                let mut store = HistoryStore::open(&path, &pass).map_err(|e| e.to_string())?;
                store
                    .record(&entry(&format!("cmd {i}")))
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
        })
        .collect();
    for h in handles {
        h.join().map_err(|_| "thread panicked")??;
    }
    let pass = KeySource::Passphrase(Zeroizing::new("same".to_owned()));
    let store = HistoryStore::open(&path, &pass)?;
    assert_eq!(store.all()?.len(), N);
    Ok(())
}

#[test]
fn unicode_huge_and_blank_commands() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut store = HistoryStore::open(&dir.path().join("h.db"), &KeySource::Key(Key::generate()))?;
    assert!(store.record(&entry(""))?.is_none());
    assert!(store.record(&entry("  \t\n"))?.is_none());
    let uni = "echo '日本語 🦀 é\u{0}'";
    let huge = "x".repeat(1 << 20);
    store.record(&entry(uni))?;
    store.record(&entry(&huge))?;
    store.record(&entry("  padded  "))?;
    let cmds: Vec<String> = store.all()?.into_iter().map(|e| e.command).collect();
    assert_eq!(cmds, [uni, huge.as_str(), "padded"]);
    assert_eq!(store.recent(0)?.len(), 0);
    assert_eq!(store.recent(1)?.len(), 1);
    assert_eq!(store.search("", 0)?.len(), 0);
    assert_eq!(
        store.search("🦀", 10)?.first().map(|e| e.command.as_str()),
        Some(uni)
    );
    assert!(store.search("zzzz-nothing", 10)?.is_empty());
    Ok(())
}

#[test]
fn import_rejects_malformed_json_and_skips_blank_commands() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut store = HistoryStore::open(&dir.path().join("h.db"), &KeySource::Key(Key::generate()))?;
    for bad in ["", "{}", "[{\"id\": 1}]", "[", "null"] {
        assert!(store.import_json(bad.as_bytes()).is_err(), "{bad:?}");
    }
    assert!(store.all()?.is_empty(), "a failed import must add nothing");
    let row = |cmd: &str| {
        format!(
            "{{\"id\":1,\"ts\":5,\"command\":{cmd:?},\"cwd\":\"/\",\"exit_code\":null,\"duration_ms\":null,\"host\":\"h\",\"session_id\":\"s\"}}"
        )
    };
    let json = format!("[{},{},{}]", row("ls"), row("   "), row(" pwd "));
    assert_eq!(store.import_json(json.as_bytes())?, 2);
    let cmds: Vec<String> = store.all()?.into_iter().map(|e| e.command).collect();
    assert_eq!(cmds, ["ls", "pwd"]);
    // `pwd` is now the last command, so it is not recorded again.
    assert!(store.record(&entry("pwd"))?.is_none());
    Ok(())
}

#[test]
fn clear_removes_everything() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let key = KeySource::Key(Key::generate());
    let mut store = HistoryStore::open(&path, &key)?;
    store.record(&entry("one"))?;
    store.clear()?;
    assert!(store.all()?.is_empty());
    // After a clear the same command may be recorded again.
    assert!(store.record(&entry("one"))?.is_some());
    drop(store);
    assert_eq!(HistoryStore::open(&path, &key)?.all()?.len(), 1);
    Ok(())
}

#[test]
fn not_a_database_is_an_error() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    std::fs::write(
        &path,
        "this is not sqlite, just some text that is long enough",
    )?;
    assert!(HistoryStore::open(&path, &KeySource::Key(Key::generate())).is_err());
    Ok(())
}

#[test]
fn pause_export_import() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = KeySource::Key(Key::generate());
    let mut store = HistoryStore::open(&dir.path().join("a.db"), &key)?;
    store.record(&entry("one"))?;
    store.pause()?;
    assert!(store.record(&entry("hidden"))?.is_none());
    store.resume()?;
    store.record(&entry("two"))?;
    let mut json = Vec::new();
    store.export_json(&mut json)?;
    let mut other = HistoryStore::open(&dir.path().join("b.db"), &key)?;
    assert_eq!(other.import_json(json.as_slice())?, 2);
    let cmds: Vec<String> = other.all()?.into_iter().map(|e| e.command).collect();
    assert_eq!(cmds, ["one", "two"]);
    Ok(())
}

#[test]
fn wal_user_version_permissions_and_argon2_meta() -> TestResult {
    let dir = tempfile::tempdir()?;
    let sub = dir.path().join("hist");
    let path = sub.join("history.db");
    let pass = KeySource::Passphrase(Zeroizing::new("secret-pass".to_owned()));
    {
        let mut store = HistoryStore::open(&path, &pass)?;
        store.record(&entry("echo hi"))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir_mode = std::fs::metadata(&sub)?.permissions().mode() & 0o777;
        let db_mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(db_mode, 0o600);
    }

    let conn = rusqlite::Connection::open(&path)?;
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(journal.to_ascii_lowercase(), "wal");
    let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert_eq!(version, 1);

    for k in ["argon2_m_cost", "argon2_t_cost", "argon2_p_cost"] {
        let v: Vec<u8> = conn.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))?;
        assert!(!v.is_empty(), "missing {k}");
    }
    // Backward compatibility: deleting argon2_* meta still opens with default params.
    conn.execute("DELETE FROM meta WHERE k LIKE 'argon2_%'", [])?;
    drop(conn);

    let store = HistoryStore::open(&path, &pass)?;
    assert_eq!(store.all()?.len(), 1);
    Ok(())
}

#[test]
fn record_with_options_respects_ignore_dups_false() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let key = KeySource::Key(Key::generate());
    let mut store = HistoryStore::open(&path, &key)?;
    assert!(store.record_with_options(&entry("ls"), false)?.is_some());
    assert!(store.record_with_options(&entry("ls"), false)?.is_some());
    assert!(store.record_with_options(&entry("ls"), true)?.is_none());
    let recent = store.recent_entries(10)?;
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].command, "ls");
    assert_eq!(recent[1].command, "ls");
    assert_eq!(recent[1].cwd, "/srv/project-zeta");
    assert_eq!(recent[1].exit_code, Some(0));
    assert_eq!(recent[1].duration_ms, Some(12));
    Ok(())
}

#[test]
fn cache_updates_incrementally_and_invalidates_on_external_writes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let key = KeySource::Key(Key::from_bytes([9; 32]));
    let mut a = HistoryStore::open(&path, &key)?;
    let mut b = HistoryStore::open(&path, &key)?;

    a.record(&entry("one"))?;
    // Populate a's cache.
    assert_eq!(a.recent(10)?.len(), 1);
    // Incremental update on a.
    a.record(&entry("two"))?;
    assert_eq!(
        a.recent(10)?
            .iter()
            .map(|e| e.command.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    // External write from b must invalidate a's cache on next read.
    b.record(&entry("three"))?;
    assert_eq!(
        a.recent(10)?
            .iter()
            .map(|e| e.command.as_str())
            .collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
    Ok(())
}

#[test]
fn search_filtered_top_dirs_delete_and_prune() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("h.db");
    let key = KeySource::Key(Key::generate());
    let mut store = HistoryStore::open(&path, &key)?;
    let now = now_ms();
    let old = now - 30 * 24 * 3_600 * 1_000;

    let mut rec =
        |cmd: &str, cwd: &str, code: Option<i32>, ts: i64| -> Result<i64, Box<dyn Error>> {
            let id = store
                .record_with_options(
                    &NewEntry {
                        command: cmd.into(),
                        cwd: cwd.into(),
                        exit_code: code,
                        duration_ms: Some(5),
                        host: "mac".into(),
                        session_id: "s1".into(),
                        ts: Some(ts),
                    },
                    false,
                )?
                .ok_or("expected insert")?;
            Ok(id)
        };

    let id_fail = rec("git status", "/work/alpha", Some(1), now - 5_000)?;
    rec("git status", "/work/alpha", Some(0), now - 4_000)?;
    rec("git status", "/work/alpha", Some(0), now - 3_000)?;
    rec("git stash", "/work/beta", Some(0), old)?;
    rec("cargo test", "/work/beta", Some(0), now - 2_000)?;

    // only_success + cwd filter + deduplicate + highlight positions.
    let hits = store.search_filtered(
        "git",
        &HistoryFilter {
            cwd: Some("/work/alpha".into()),
            only_success: true,
            deduplicate: true,
        },
        10,
    )?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.command, "git status");
    assert_eq!(hits[0].entry.exit_code, Some(0));
    assert_eq!(hits[0].frequency, 2);
    assert_eq!(hits[0].positions, vec![0, 1, 2]);

    // Without deduplicate and without only_success, all 3 alpha entries appear.
    let all_alpha = store.search_filtered(
        "git",
        &HistoryFilter {
            cwd: Some("/work/alpha".into()),
            only_success: false,
            deduplicate: false,
        },
        10,
    )?;
    assert_eq!(all_alpha.len(), 3);

    // Frecency: recent + frequent "git status" beats old "git stash".
    let global_git = store.search_filtered(
        "git",
        &HistoryFilter {
            cwd: None,
            only_success: true,
            deduplicate: true,
        },
        10,
    )?;
    assert_eq!(global_git.len(), 2);
    assert_eq!(global_git[0].entry.command, "git status");

    // Directory boost prefers /work/beta without hiding /work/alpha.
    let boosted = store.search_ranked(
        "git",
        Some("/work/beta"),
        &HistoryFilter {
            cwd: None,
            only_success: true,
            deduplicate: true,
        },
        10,
    )?;
    assert_eq!(boosted.len(), 2);

    // top_dirs ranks /work/alpha above /work/beta (3 recent entries vs 1 recent + 1 old).
    let dirs = store.top_dirs("", 10)?;
    assert_eq!(dirs[0].0, "/work/alpha");
    assert!(dirs[0].1 > dirs[1].1);

    let beta = store.top_dirs("beta", 10)?;
    assert_eq!(beta.len(), 1);
    assert_eq!(beta[0].0, "/work/beta");

    // delete_entry removes a single row and keeps cache consistent.
    assert!(store.delete_entry(id_fail)?);
    assert!(!store.delete_entry(id_fail)?);
    assert_eq!(store.all()?.len(), 4);

    // prune_older_than keeps only the newest N entries.
    let pruned = store.prune_older_than(2)?;
    assert_eq!(pruned, 2);
    let remaining: Vec<String> = store.all()?.into_iter().map(|e| e.command).collect();
    assert_eq!(remaining, ["git stash", "cargo test"]);
    Ok(())
}
