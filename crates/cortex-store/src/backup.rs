//! Backups of the store, taken while the daemon runs.
//!
//! R2 says the index is a cache: everything in it can be rebuilt from the filesystem and the
//! append-only `episodes` table. That makes two backups worth having, and they are different in
//! kind rather than in size:
//!
//! - **light** — the tables nothing else can reproduce: the episode log, the store's identity and
//!   sync origin (`meta`), the audit log, the undo journal and the handful of small tables a
//!   person made by hand (zones they recoloured, notes, sessions, packs and their outcomes). A few
//!   megabytes, taken in well under a second, so it can run at every boot and every shutdown.
//!   Restoring it means a rebuild: the files are re-read and the episodes replayed (R10).
//! - **full** — `VACUUM INTO`: a consistent, compacted copy of the whole database, vectors and
//!   all, restorable by copying it back. Gigabytes, and seconds to write, so it is taken rarely.
//!
//! Both are ordinary SQLite files, written next to their final name and renamed into place, so a
//! backup directory never holds a half-written file under a finished name. A write that fails
//! takes its partial file with it, and one left by a process that was killed is swept by the next
//! backup once nothing has touched it for an hour. A backup the disk cannot hold, with a reserve
//! left for everything else on it, is refused before it writes a byte (D133).

use std::path::{Path, PathBuf};
use std::time::Duration;

use cortex_core::tools::Capacity;

use crate::error::{Result, StoreError};
use crate::Store;

/// The least a backup leaves free on its disk: 1 GiB, or a hundredth of the volume when that is
/// more. The disk is shared; a backup that takes the last byte breaks every other program that
/// writes to it, the store's own WAL among them (D133).
pub const MIN_RESERVE_BYTES: u64 = 1 << 30;

/// A partial file nothing has written to for this long belongs to a backup that was killed.
/// A running full backup writes continuously, so its file is never this old.
pub const STALE_PARTIAL: Duration = Duration::from_secs(3600);

/// What a backup must leave free on a volume of `total_bytes`.
pub fn reserve_for(total_bytes: u64) -> u64 {
    MIN_RESERVE_BYTES.max(total_bytes / 100)
}

/// What a light backup keeps. Everything else is derived and comes back through a rebuild.
pub const LIGHT_TABLES: &[&str] = &[
    "episodes",
    "meta",
    "audit_log",
    "undo_journal",
    "annotations",
    "zones",
    "memories",
    "agent_sessions",
    "context_packs",
    "context_pack_items",
    "sync_state",
];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupKind {
    Light,
    Full,
}

impl BackupKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BackupKind::Light => "light",
            BackupKind::Full => "full",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackupReport {
    pub path: PathBuf,
    pub kind: BackupKind,
    pub bytes: u64,
    /// Rows per table, for a light backup; empty for a full one.
    pub rows: Vec<(String, i64)>,
    /// Older backups of the same kind removed to honour `keep`.
    pub pruned: Vec<PathBuf>,
    /// Partial files of earlier backups that were killed before they could clean up.
    #[serde(default)]
    pub swept: Vec<PathBuf>,
}

/// `cortex-<kind>-<YYYYmmdd-HHMMSS>[-<label>].db`
pub fn file_name(kind: &BackupKind, stamp: &str, label: Option<&str>) -> String {
    let label: String = label
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(24)
        .collect();
    if label.is_empty() {
        format!("cortex-{}-{stamp}.db", kind.as_str())
    } else {
        format!("cortex-{}-{stamp}-{label}.db", kind.as_str())
    }
}

/// Backups of one kind in a directory, oldest first. The name sorts by time.
pub fn existing(dir: &Path, kind: &BackupKind) -> Vec<PathBuf> {
    let prefix = format!("cortex-{}-", kind.as_str());
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".db"))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// Removes a partial backup and the journal SQLite may have opened beside it.
fn remove_partial(partial: &Path) {
    let _ = std::fs::remove_file(partial);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut name = partial.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// Removes the partial files (and their journals) of backups that were killed: those in `dir`
/// nothing has written to for at least `max_age`. A younger one may still be in use by another
/// backup and is left alone.
pub fn sweep_stale_partials(dir: &Path, max_age: Duration) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut swept: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(".cortex-") && n.contains(".db.partial"))
        })
        .filter(|e| {
            e.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= max_age)
        })
        .map(|e| e.path())
        .filter(|p| std::fs::remove_file(p).is_ok())
        .collect();
    swept.sort();
    swept
}

fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20)
}

impl Store {
    /// Write a backup of `kind` into `dir` and keep only the newest `keep` of that kind.
    pub fn backup(
        &self,
        dir: &Path,
        kind: BackupKind,
        stamp: &str,
        label: Option<&str>,
        keep: usize,
    ) -> Result<BackupReport> {
        self.backup_measured(dir, kind, stamp, label, keep, &crate::disk::capacity_of)
    }

    /// [`Store::backup`], with the disk measured by `measure`, so that the refusal can be tested
    /// without filling one. `measure` answering `None` means "cannot tell", and the backup goes on.
    pub fn backup_measured(
        &self,
        dir: &Path,
        kind: BackupKind,
        stamp: &str,
        label: Option<&str>,
        keep: usize,
        measure: &dyn Fn(&Path) -> Option<Capacity>,
    ) -> Result<BackupReport> {
        std::fs::create_dir_all(dir)?;
        // First, before measuring: what a killed backup left behind is space this one may need.
        let swept = sweep_stale_partials(dir, STALE_PARTIAL);
        let final_path = dir.join(file_name(&kind, stamp, label));
        let partial = dir.join(format!(
            ".{}.partial",
            final_path.file_name().and_then(|n| n.to_str()).unwrap_or("backup")
        ));
        remove_partial(&partial);
        let target = partial
            .to_str()
            .ok_or_else(|| StoreError::corrupt("backup path is not valid UTF-8"))?
            .to_string();

        let needed = self.backup_estimate(dir, &kind)?;
        if let Some(capacity) = measure(dir) {
            let reserve = reserve_for(capacity.total_bytes);
            if capacity.free_bytes < needed.saturating_add(reserve) {
                return Err(StoreError::NoSpace {
                    kind: kind.as_str(),
                    needed_mib: mib(needed),
                    reserve_mib: mib(reserve),
                    free_mib: capacity.free_bytes >> 20,
                });
            }
        }

        // Whatever fails from here on, the partial file goes with it: a full backup that ran out
        // of disk otherwise leaves gigabytes under a name no later backup ever writes again.
        let written = self.write_backup(&kind, &target).and_then(|rows| {
            // A backup holds the audit log and every note: readable by its owner only, like the store.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&partial, &final_path)?;
            Ok(rows)
        });
        let rows = match written {
            Ok(rows) => rows,
            Err(e) => {
                remove_partial(&partial);
                return Err(e);
            }
        };
        let bytes = std::fs::metadata(&final_path)?.len();

        let mut pruned = Vec::new();
        let all = existing(dir, &kind);
        if keep > 0 && all.len() > keep {
            for old in &all[..all.len() - keep] {
                if old != &final_path && std::fs::remove_file(old).is_ok() {
                    pruned.push(old.clone());
                }
            }
        }

        Ok(BackupReport {
            path: final_path,
            kind,
            bytes,
            rows,
            pruned,
            swept,
        })
    }

    /// About how many bytes a backup of `kind` writes. A full one is the database without its
    /// free pages, which is what `VACUUM INTO` copies; a light one is taken to be the size of the
    /// last light backup, and nothing when there is none yet (a few megabytes either way).
    pub fn backup_estimate(&self, dir: &Path, kind: &BackupKind) -> Result<u64> {
        match kind {
            BackupKind::Full => {
                let conn = self.conn();
                let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
                let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
                let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
                Ok(((pages - free).max(0) as u64).saturating_mul(page_size.max(0) as u64))
            }
            BackupKind::Light => Ok(existing(dir, kind)
                .last()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0)),
        }
    }

    /// Writes the backup itself to `target` and returns the rows copied per table (light only).
    fn write_backup(&self, kind: &BackupKind, target: &str) -> Result<Vec<(String, i64)>> {
        let mut rows = Vec::new();
        {
            let conn = self.conn();
            match kind {
                BackupKind::Full => {
                    conn.execute("VACUUM INTO ?1", [target])?;
                }
                BackupKind::Light => {
                    // The copied tables keep their REFERENCES clauses, and the tables they point
                    // at (`nodes`) are derived and deliberately left out; with enforcement on,
                    // the first insert would fail looking for them. Off for the copy, and put
                    // back however it ends.
                    let fk: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
                    conn.execute_batch("PRAGMA foreign_keys = OFF")?;
                    conn.execute("ATTACH DATABASE ?1 AS backup", [target])?;
                    let copied = (|| -> Result<Vec<(String, i64)>> {
                        let mut rows = Vec::new();
                        for table in LIGHT_TABLES {
                            let sql: Option<String> = conn
                                .query_row(
                                    "SELECT sql FROM main.sqlite_master WHERE type = 'table' AND name = ?1",
                                    [table],
                                    |r| r.get(0),
                                )
                                .ok();
                            // A table an older schema does not have yet is simply not in the
                            // backup; a restore into that schema would not want it either.
                            let Some(sql) = sql else { continue };
                            let create = rewrite_create(&sql, table).ok_or_else(|| {
                                StoreError::corrupt(format!("unexpected schema for {table}"))
                            })?;
                            conn.execute_batch(&create)?;
                            let n = conn.execute(
                                &format!("INSERT INTO backup.\"{table}\" SELECT * FROM main.\"{table}\""),
                                [],
                            )?;
                            rows.push((table.to_string(), n as i64));
                        }
                        Ok(rows)
                    })();
                    let detached = conn.execute("DETACH DATABASE backup", []);
                    let _ = conn.execute_batch(&format!("PRAGMA foreign_keys = {fk}"));
                    rows = copied?;
                    detached?;
                }
            }
        }
        Ok(rows)
    }
}

/// `CREATE TABLE episodes (…)` → `CREATE TABLE backup."episodes" (…)`.
fn rewrite_create(sql: &str, table: &str) -> Option<String> {
    let open = sql.find('(')?;
    let head = sql[..open].to_ascii_uppercase();
    if !head.trim_start().starts_with("CREATE TABLE") {
        return None;
    }
    Some(format!("CREATE TABLE backup.\"{table}\" {}", &sql[open..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_core::model::{Action, Actor};

    fn store_with_episodes(n: usize) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cortex.db")).unwrap();
        for i in 0..n {
            store
                .append_episode(1_000 + i as i64, &Actor::Human, Action::Search, None, None, &serde_json::json!({ "q": i }))
                .unwrap();
        }
        (dir, store)
    }

    #[test]
    fn a_light_backup_holds_the_episode_log_and_nothing_derived() {
        let (dir, store) = store_with_episodes(7);
        let out = dir.path().join("backups");
        let report = store.backup(&out, BackupKind::Light, "20260101-000000", Some("boot"), 5).unwrap();
        assert!(report.path.ends_with("cortex-light-20260101-000000-boot.db"));
        assert!(report.rows.iter().any(|(t, n)| t == "episodes" && *n == 7));

        let copy = rusqlite::Connection::open(&report.path).unwrap();
        let episodes: i64 = copy.query_row("SELECT count(*) FROM episodes", [], |r| r.get(0)).unwrap();
        assert_eq!(episodes, 7);
        let has_nodes: i64 = copy
            .query_row("SELECT count(*) FROM sqlite_master WHERE name = 'nodes'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(has_nodes, 0, "nodes are derived and must not be in a light backup");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&report.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a backup is readable by its owner only");
        }
        // No partial file is left behind under any name.
        assert!(std::fs::read_dir(&out).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".partial")));
    }

    #[test]
    fn a_full_backup_is_the_whole_database() {
        let (dir, store) = store_with_episodes(3);
        let report = store.backup(&dir.path().join("b"), BackupKind::Full, "20260101-000000", None, 2).unwrap();
        let copy = Store::open(&report.path).unwrap();
        assert_eq!(copy.stats().unwrap().episodes, store.stats().unwrap().episodes);
    }

    #[test]
    fn only_the_newest_are_kept_and_only_of_the_same_kind() {
        let (dir, store) = store_with_episodes(1);
        let out = dir.path().join("b");
        store.backup(&out, BackupKind::Full, "20260101-000000", None, 5).unwrap();
        for stamp in ["20260101-000001", "20260101-000002", "20260101-000003"] {
            store.backup(&out, BackupKind::Light, stamp, None, 2).unwrap();
        }
        let light = existing(&out, &BackupKind::Light);
        assert_eq!(light.len(), 2);
        assert!(light[0].to_string_lossy().contains("000002"));
        assert_eq!(existing(&out, &BackupKind::Full).len(), 1);
    }

    fn partials_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".partial"))
            .collect()
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_backup_the_disk_cannot_hold_is_refused_before_it_writes() {
        let (dir, store) = store_with_episodes(3);
        let out = dir.path().join("b");
        let kept = store.backup(&out, BackupKind::Full, "20260101-000000", None, 2).unwrap();

        // 200 GiB volume: the reserve is 2 GiB, and 2 GiB is all that is free.
        let full_disk = |_: &Path| Some(Capacity { total_bytes: 200 * GIB, free_bytes: 2 * GIB });
        let err = store
            .backup_measured(&out, BackupKind::Full, "20260102-000000", None, 2, &full_disk)
            .unwrap_err();
        match err {
            StoreError::NoSpace { kind, reserve_mib, free_mib, needed_mib } => {
                assert_eq!(kind, "full");
                assert_eq!(reserve_mib, 2 * 1024);
                assert_eq!(free_mib, 2 * 1024);
                assert!(needed_mib > 0);
            }
            other => panic!("expected NoSpace, got {other}"),
        }
        // Nothing was written, and the backup that was there is still there.
        assert_eq!(existing(&out, &BackupKind::Full), vec![kept.path]);
        assert!(partials_in(&out).is_empty());
    }

    #[test]
    fn a_backup_with_room_beyond_the_reserve_is_taken() {
        let (dir, store) = store_with_episodes(3);
        let roomy = |_: &Path| Some(Capacity { total_bytes: 200 * GIB, free_bytes: 3 * GIB });
        let report = store
            .backup_measured(&dir.path().join("b"), BackupKind::Full, "20260101-000000", None, 2, &roomy)
            .unwrap();
        assert!(report.bytes > 0);
        // A disk that cannot be measured does not stop a backup either.
        let unknown = |_: &Path| None;
        store
            .backup_measured(&dir.path().join("b"), BackupKind::Light, "20260101-000001", None, 2, &unknown)
            .unwrap();
    }

    #[test]
    fn the_reserve_is_a_gibibyte_or_a_hundredth_of_the_volume() {
        assert_eq!(reserve_for(0), GIB);
        assert_eq!(reserve_for(50 * GIB), GIB);
        assert_eq!(reserve_for(400 * GIB), 4 * GIB);
    }

    #[test]
    fn a_full_estimate_leaves_out_the_free_pages() {
        let (dir, store) = store_with_episodes(200);
        let before = store.backup_estimate(dir.path(), &BackupKind::Full).unwrap();
        let report = store.backup(&dir.path().join("b"), BackupKind::Full, "20260101-000000", None, 2).unwrap();
        // VACUUM INTO writes no more than the pages in use.
        assert!(report.bytes <= before, "estimate {before} below the {} written", report.bytes);
        // A light estimate is the last light backup, or nothing before the first.
        let out = dir.path().join("l");
        assert_eq!(store.backup_estimate(&out, &BackupKind::Light).unwrap(), 0);
        let light = store.backup(&out, BackupKind::Light, "20260101-000000", None, 2).unwrap();
        assert_eq!(store.backup_estimate(&out, &BackupKind::Light).unwrap(), light.bytes);
    }

    #[test]
    fn a_backup_that_fails_after_writing_leaves_no_partial_file() {
        let (dir, store) = store_with_episodes(3);
        let out = dir.path().join("b");
        // A non-empty directory under the final name: the copy is written in full, then the
        // rename into place fails, which is the latest a backup can fail.
        let blocker = out.join(file_name(&BackupKind::Full, "20260101-000000", None));
        std::fs::create_dir_all(&blocker).unwrap();
        std::fs::write(blocker.join("x"), b"x").unwrap();

        let err = store.backup(&out, BackupKind::Full, "20260101-000000", None, 2);
        assert!(err.is_err());
        assert!(partials_in(&out).is_empty(), "left behind: {:?}", partials_in(&out));
    }

    #[test]
    fn partial_files_of_killed_backups_are_swept_and_young_ones_left() {
        let (dir, store) = store_with_episodes(1);
        let out = dir.path().join("b");
        std::fs::create_dir_all(&out).unwrap();
        let old = out.join(".cortex-full-20251201-000000-daily.db.partial");
        let old_journal = out.join(".cortex-full-20251201-000000-daily.db.partial-journal");
        let young = out.join(".cortex-full-20251202-000000-daily.db.partial");
        let stranger = out.join(".something-else.partial");
        for p in [&old, &old_journal, &young, &stranger] {
            std::fs::write(p, b"half").unwrap();
        }
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
        for p in [&old, &old_journal, &stranger] {
            std::fs::File::options().write(true).open(p).unwrap().set_modified(two_hours_ago).unwrap();
        }

        let report = store.backup(&out, BackupKind::Light, "20260101-000000", None, 2).unwrap();
        assert_eq!(report.swept, vec![old.clone(), old_journal.clone()]);
        assert!(!old.exists() && !old_journal.exists());
        assert!(young.exists(), "a partial written within the hour may belong to a running backup");
        assert!(stranger.exists(), "only the store's own partial files are swept");
    }

    #[test]
    fn a_label_cannot_escape_the_directory() {
        assert_eq!(
            file_name(&BackupKind::Light, "s", Some("../../etc/passwd")),
            "cortex-light-s-etcpasswd.db"
        );
    }
}
