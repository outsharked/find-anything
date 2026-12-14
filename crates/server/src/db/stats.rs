use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use find_content_store::{ContentKey, ContentStore};

use find_common::api::{ExtStat, FileKind, IndexingError, IndexingFailure, KindStats, ScanHistoryPoint};

// ── Hot files ─────────────────────────────────────────────────────────────────

/// How long hourly per-file change buckets are kept.
pub const FILE_CHANGE_RETENTION_HOURS: i64 = 7 * 24;

/// DDL for `file_change_buckets`; identical to the statement in `schema_v4.sql`
/// and run by `open()` so databases created before the table existed get it.
pub const FILE_CHANGE_BUCKETS_DDL: &str = "CREATE TABLE IF NOT EXISTS file_change_buckets (
    bucket  INTEGER NOT NULL,
    path    TEXT    NOT NULL,
    changes INTEGER NOT NULL,
    PRIMARY KEY (bucket, path)
) WITHOUT ROWID;";

/// A file that changed repeatedly within a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotFileRow {
    pub path:    String,
    pub changes: i64,
}

/// Add one change per occurrence of each path to the hour bucket containing
/// `now`.  Duplicate paths within a call are coalesced first so a batch costs
/// one upsert per distinct path.  Composite (`::`) paths are ignored.  Also
/// prunes buckets past the retention window.
pub fn record_file_changes(conn: &Connection, now: i64, paths: &[&str]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for p in paths {
        if !find_common::path::is_composite(p) {
            *counts.entry(p).or_insert(0) += 1;
        }
    }
    let bucket = now.div_euclid(3600);
    let mut stmt = conn.prepare_cached(
        "INSERT INTO file_change_buckets (bucket, path, changes) VALUES (?1, ?2, ?3)
         ON CONFLICT(bucket, path) DO UPDATE SET changes = changes + excluded.changes",
    )?;
    for (path, n) in counts {
        stmt.execute(params![bucket, path, n])?;
    }
    conn.prepare_cached("DELETE FROM file_change_buckets WHERE bucket < ?1")?
        .execute(params![bucket - FILE_CHANGE_RETENTION_HOURS])?;
    Ok(())
}

/// Files with at least `min_changes` changes in the buckets overlapping the
/// last `window_secs` (hour granularity), most-changed first.
pub fn hot_files(
    conn: &Connection,
    now: i64,
    window_secs: i64,
    min_changes: i64,
    limit: usize,
) -> Result<Vec<HotFileRow>> {
    let first_bucket = (now - window_secs).div_euclid(3600);
    let mut stmt = conn.prepare(
        "SELECT path, SUM(changes) AS n FROM file_change_buckets
         WHERE bucket >= ?1 GROUP BY path HAVING n >= ?2
         ORDER BY n DESC, path LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![first_bucket, min_changes, limit as i64], |r| {
            Ok(HotFileRow { path: r.get(0)?, changes: r.get(1)? })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Number of files with at least `min_changes` changes in the window.
pub fn count_hot_files(
    conn: &Connection,
    now: i64,
    window_secs: i64,
    min_changes: i64,
) -> Result<usize> {
    let first_bucket = (now - window_secs).div_euclid(3600);
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT path FROM file_change_buckets
         WHERE bucket >= ?1 GROUP BY path HAVING SUM(changes) >= ?2)",
        params![first_bucket, min_changes],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

// ── Stats ─────────────────────────────────────────────────────────────────────

/// Returns (total_files, total_size, by_kind) aggregated from the files table.
pub fn get_stats(conn: &Connection) -> Result<(usize, i64, HashMap<FileKind, KindStats>)> {
    let mut stmt = conn.prepare(
        "SELECT kind, COUNT(*), COALESCE(SUM(size), 0), AVG(CAST(extract_ms AS REAL))
         FROM files GROUP BY kind",
    )?;

    let rows: Vec<(String, i64, i64, Option<f64>)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut total_files = 0usize;
    let mut total_size = 0i64;
    let mut by_kind: HashMap<FileKind, KindStats> = HashMap::new();

    for (kind_str, count, size, avg_ms) in rows {
        total_files += count as usize;
        total_size += size;
        by_kind.insert(FileKind::from(kind_str.as_str()), KindStats { count: count as usize, size, avg_extract_ms: avg_ms });
    }

    // A single corrupt `files.size` value (e.g. a malformed archive header
    // whose declared size doesn't fit i64) can send this sum negative, and
    // display code that formats it as an unsigned byte count would then
    // render a nonsensical multi-exabyte figure. Clamp defensively rather
    // than propagate a value known to be wrong — the individual bad row(s)
    // still need fixing, but this keeps the aggregate sane in the meantime.
    if total_size < 0 {
        tracing::warn!("get_stats: total_size summed negative ({total_size}) — a stored file size is corrupt; clamping to 0");
        total_size = 0;
    }

    Ok((total_files, total_size, by_kind))
}

/// Returns file counts by extension for outer files (no archive members),
/// sorted by count descending, limited to 100 rows.
///
/// Uses the `file_basename` and `file_ext` custom scalar functions registered
/// in [`super::register_scalar_functions`].  Files without an extension are omitted.
pub fn get_stats_by_ext(conn: &Connection) -> Result<Vec<ExtStat>> {
    let mut stmt = conn.prepare(
        "SELECT
             file_ext(file_basename(path)) AS ext,
             COUNT(*)                      AS cnt,
             COALESCE(SUM(size), 0)        AS total_size
         FROM files
         WHERE path NOT LIKE '%::%'
           AND file_ext(file_basename(path)) != ''
         GROUP BY ext
         ORDER BY cnt DESC
         LIMIT 100",
    )?;

    let rows = stmt.query_map([], |row| {
        Ok(ExtStat {
            ext:   row.get::<_, String>(0)?,
            count: row.get::<_, i64>(1)? as usize,
            size:  row.get::<_, i64>(2)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?;

    Ok(rows)
}

/// Snapshot the current totals into the scan_history table.
pub fn append_scan_history(conn: &Connection, scanned_at: i64) -> Result<()> {
    let (total_files, total_size, by_kind) = get_stats(conn)?;
    let by_kind_json = serde_json::to_string(&by_kind).context("serialising by_kind")?;
    conn.execute(
        "INSERT INTO scan_history (scanned_at, total_files, total_size, by_kind)
         VALUES (?1, ?2, ?3, ?4)",
        params![scanned_at, total_files as i64, total_size, by_kind_json],
    )?;
    Ok(())
}

/// Count files whose content has not yet been written to the content store.
///
/// A file is "pending content" when it has a `file_hash` (i.e. content was
/// extracted) but no entry in the content store exists yet.  This is the
/// DB-level view of archive backlog, independent of how many `.gz` files
/// remain in the `to-archive/` queue.
pub fn get_files_pending_content(conn: &Connection, content_store: &dyn ContentStore) -> Result<usize> {
    // Keyset pagination over the partial `files_file_hash` index: each page is
    // a short-lived query (no read transaction held open while the content
    // store is probed, so WAL checkpoints are not pinned), memory is bounded
    // to one batch, and the content store sees keys in sorted order.
    const BATCH: i64 = 10_000;
    let mut stmt = conn.prepare(
        "SELECT DISTINCT file_hash FROM files
         WHERE file_hash > ?1
         ORDER BY file_hash
         LIMIT ?2",
    )?;

    let mut pending = 0usize;
    let mut after = String::new(); // every hash sorts after the empty string
    loop {
        let batch: Vec<String> = stmt
            .query_map(params![after, BATCH], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(last) = batch.last() else { break };
        after = last.clone();
        let full_page = batch.len() as i64 == BATCH;

        let keys: Vec<ContentKey> = batch.into_iter().map(ContentKey::new).collect();
        // A failed probe counts as "not pending" for that batch (as the former
        // per-key `contains(..).unwrap_or(true)` did), rather than failing the
        // whole stats rebuild.
        match content_store.missing_keys(&keys) {
            Ok(missing) => pending += missing.len(),
            Err(e) => tracing::warn!("files_pending_content: content store probe failed: {e:#}"),
        }
        if !full_page { break }
    }
    Ok(pending)
}

/// Return up to `limit` scan history points, oldest first.
pub fn get_scan_history(conn: &Connection, limit: usize) -> Result<Vec<ScanHistoryPoint>> {
    let mut stmt = conn.prepare(
        "SELECT scanned_at, total_files, total_size
         FROM scan_history ORDER BY scanned_at ASC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit as i64], |row| {
            Ok(ScanHistoryPoint {
                scanned_at:  row.get(0)?,
                total_files: row.get::<_, i64>(1)? as usize,
                total_size:  row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

// ── Indexing errors ───────────────────────────────────────────────────────────

/// Insert or update indexing errors. On conflict (same path), updates the error
/// message, `last_seen`, and increments `count`.
pub fn upsert_indexing_errors(
    conn: &Connection,
    failures: &[IndexingFailure],
    now: i64,
) -> Result<()> {
    if failures.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO indexing_errors (path, error, first_seen, last_seen, count)
             VALUES (?1, ?2, ?3, ?3, 1)
             ON CONFLICT(path) DO UPDATE SET
               error     = excluded.error,
               last_seen = excluded.last_seen,
               count     = count + 1",
        )?;
        for f in failures {
            stmt.execute(params![f.path, f.error, now])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Delete all error rows for the given paths.
pub fn clear_errors_for_paths(conn: &Connection, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    // SQLite doesn't support parameterised IN lists easily; use one DELETE per path.
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt =
            tx.prepare_cached("DELETE FROM indexing_errors WHERE path = ?1")?;
        for p in paths {
            stmt.execute(params![p])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Consolidate all post-write cleanup into a **single** transaction to avoid
/// the WAL POSIX lock deadlock on WSL / network mounts.
///
/// On these mount types issuing a second `BEGIN` on the same connection after a
/// previous write transaction commits can hang indefinitely because the POSIX
/// advisory lock left by the first commit is not reliably visible to the same
/// file descriptor.  Merging all cleanup into one transaction means at most one
/// extra write per request on the connection used for file/delete writes.
///
/// - `clear_paths`: indexing-error rows to delete (successfully indexed files).
///   Deleted-path errors are handled inside `delete_files` and must not be
///   passed here to avoid duplicating the DELETE.
/// - `indexing_failures`: client- and server-side failures to record.
/// - `scan_timestamp`: if set, update `last_scan` and snapshot scan history.
pub fn do_cleanup_writes(
    conn: &Connection,
    clear_paths: &[String],
    indexing_failures: &[IndexingFailure],
    now: i64,
    scan_timestamp: Option<i64>,
) -> Result<()> {
    let has_work = !clear_paths.is_empty()
        || !indexing_failures.is_empty()
        || scan_timestamp.is_some();
    if !has_work {
        return Ok(());
    }

    // Only open an inner transaction when in autocommit mode; when the caller
    // already holds one (group-coalesced phase 1), run inside it directly.
    let tx = if conn.is_autocommit() { Some(conn.unchecked_transaction()?) } else { None };

    if !clear_paths.is_empty() {
        let mut stmt = conn.prepare_cached("DELETE FROM indexing_errors WHERE path = ?1")?;
        for path in clear_paths {
            stmt.execute(params![path])?;
        }
    }

    if !indexing_failures.is_empty() {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO indexing_errors (path, error, first_seen, last_seen, count)
             VALUES (?1, ?2, ?3, ?3, 1)
             ON CONFLICT(path) DO UPDATE SET
               error     = excluded.error,
               last_seen = excluded.last_seen,
               count     = count + 1",
        )?;
        for f in indexing_failures {
            stmt.execute(params![f.path, f.error, now])?;
        }
    }

    if let Some(ts) = scan_timestamp {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('last_scan', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![ts.to_string()],
        )?;

        // Snapshot current stats into scan_history within the same transaction.
        // Reading inside an open write transaction is valid in WAL mode.
        let (total_files, total_size, by_kind) = get_stats(conn)?;
        let by_kind_json = serde_json::to_string(&by_kind).context("serialising by_kind")?;
        conn.execute(
            "INSERT INTO scan_history (scanned_at, total_files, total_size, by_kind)
             VALUES (?1, ?2, ?3, ?4)",
            params![ts, total_files as i64, total_size, by_kind_json],
        )?;
    }

    if let Some(tx) = tx { tx.commit()?; }
    Ok(())
}

/// Return a page of indexing errors ordered by `last_seen` descending.
pub fn get_indexing_errors(
    conn: &Connection,
    limit: usize,
    offset: usize,
) -> Result<Vec<IndexingError>> {
    let mut stmt = conn.prepare(
        "SELECT path, error, first_seen, last_seen, count
         FROM indexing_errors
         ORDER BY last_seen DESC
         LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt
        .query_map(params![limit as i64, offset as i64], |row| {
            Ok(IndexingError {
                path:       row.get(0)?,
                error:      row.get(1)?,
                first_seen: row.get(2)?,
                last_seen:  row.get(3)?,
                count:      row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Return the total number of rows in `indexing_errors`.
pub fn get_indexing_error_count(conn: &Connection) -> Result<usize> {
    let count: i64 =
        conn.query_row("SELECT COUNT(*) FROM indexing_errors", [], |r| r.get(0))?;
    Ok(count as usize)
}

/// Return the total number of rows in the FTS5 index.
/// Includes stale entries from re-indexed files; useful for diagnosing
/// whether the index is being populated at all.
pub fn get_fts_row_count(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM lines_fts", [], |r| r.get(0))
        .map_err(Into::into)
}

/// Return the error message for a single path, if one exists.
pub fn get_indexing_error(conn: &Connection, path: &str) -> Result<Option<String>> {
    let result = conn.query_row(
        "SELECT error FROM indexing_errors WHERE path = ?1",
        params![path],
        |row| row.get(0),
    );
    match result {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use rusqlite::Connection;
    use find_content_store::{CompactResult, ContentKey};

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(include_str!("../schema_v4.sql")).unwrap();
        crate::db::register_scalar_functions(&conn).unwrap();
        conn
    }

    #[test]
    fn hot_files_coalesces_filters_and_ranks() {
        let conn = test_conn();
        let now = 1_000_000 * 3600; // an exact hour boundary
        record_file_changes(&conn, now, &["a.log", "a.log", "a.log", "b.rs"]).unwrap();
        record_file_changes(&conn, now + 10, &["a.log", "c.db::member"]).unwrap(); // composite ignored
        let rows = hot_files(&conn, now + 20, 3600, 2, 10).unwrap();
        assert_eq!(rows, vec![HotFileRow { path: "a.log".into(), changes: 4 }]);
        // min=1 includes the single-change file, ranked after.
        let rows = hot_files(&conn, now + 20, 3600, 1, 10).unwrap();
        assert_eq!(rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["a.log", "b.rs"]);
        // limit applies.
        assert_eq!(hot_files(&conn, now + 20, 3600, 1, 1).unwrap().len(), 1);
        assert_eq!(count_hot_files(&conn, now + 20, 3600, 2).unwrap(), 1);
    }

    #[test]
    fn hot_files_window_sums_buckets_and_excludes_old_ones() {
        let conn = test_conn();
        let now = 1_000_000 * 3600;
        record_file_changes(&conn, now - 5 * 3600, &["old.txt", "old.txt", "old.txt"]).unwrap();
        record_file_changes(&conn, now - 3600, &["x.txt", "x.txt"]).unwrap();
        record_file_changes(&conn, now, &["x.txt", "x.txt"]).unwrap();
        // 2h window sees both x.txt buckets (4), not old.txt.
        let rows = hot_files(&conn, now, 2 * 3600, 2, 10).unwrap();
        assert_eq!(rows, vec![HotFileRow { path: "x.txt".into(), changes: 4 }]);
        // 6h window also sees old.txt.
        assert_eq!(hot_files(&conn, now, 6 * 3600, 2, 10).unwrap().len(), 2);
    }

    #[test]
    fn record_file_changes_prunes_past_retention() {
        let conn = test_conn();
        let now = 1_000_000 * 3600;
        record_file_changes(&conn, now - (FILE_CHANGE_RETENTION_HOURS + 2) * 3600, &["ancient"]).unwrap();
        record_file_changes(&conn, now, &["fresh"]).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM file_change_buckets", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    /// A ContentStore stub that always reports no key is present.
    struct EmptyStore;

    impl find_content_store::ContentStore for EmptyStore {
        fn put(&self, _: &ContentKey, _: &str) -> anyhow::Result<bool> { Ok(false) }
        fn delete(&self, _: &ContentKey) -> anyhow::Result<()> { Ok(()) }
        fn get_lines(&self, _: &ContentKey, _: usize, _: usize) -> anyhow::Result<Option<Vec<(usize, String)>>> { Ok(None) }
        fn contains(&self, _: &ContentKey) -> anyhow::Result<bool> { Ok(false) }
        fn compact(&self, _: &HashSet<ContentKey>, _: bool) -> anyhow::Result<CompactResult> {
            Ok(CompactResult { units_scanned: 0, units_rewritten: 0, units_deleted: 0, chunks_removed: 0, bytes_freed: 0 })
        }
        fn storage_stats(&self) -> Option<(u64, u64)> { Some((0, 0)) }
    }

    // Transaction-nesting safety (group-coalesced phase 1, plan 093): called
    // inside an already-open transaction by the group worker.
    #[test]
    fn do_cleanup_writes_works_inside_open_transaction() {
        let conn = test_conn();
        conn.execute_batch("BEGIN").unwrap();
        do_cleanup_writes(&conn, &["x.txt".to_string()], &[], 1000, Some(999)).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        let last_scan: String = conn.query_row(
            "SELECT value FROM meta WHERE key = 'last_scan'", [], |r| r.get(0)).unwrap();
        assert_eq!(last_scan, "999");
    }

    /// A single corrupt `size` value (e.g. an unsanitized malformed-archive
    /// header that made it into the DB) must not make `get_stats` report a
    /// negative total — display code downstream casts this to an unsigned
    /// byte count, and a negative total renders as a nonsensical huge figure.
    #[test]
    fn get_stats_clamps_negative_total_size_to_zero() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO files (path, mtime, kind, size) VALUES ('normal.txt', 1000, 'text', 100)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO files (path, mtime, kind, size) VALUES ('corrupt.txt', 1000, 'text', ?1)",
            params![i64::MIN],
        ).unwrap();

        let (total_files, total_size, _by_kind) = get_stats(&conn).unwrap();
        assert_eq!(total_files, 2);
        assert_eq!(total_size, 0, "negative sum must be clamped rather than propagated");
    }

    #[test]
    fn test_get_files_pending_content_counts_unarchived() {
        let conn = test_conn();

        // Insert a file with a file_hash but content not yet in the store.
        conn.execute(
            "INSERT INTO files (path, mtime, kind, file_hash) VALUES ('file.txt', 1000, 'text', 'abc123')",
            [],
        ).unwrap();

        let store = EmptyStore;
        let pending = get_files_pending_content(&conn, &store).unwrap();
        assert_eq!(pending, 1, "file with file_hash but no stored content should be pending");

        // A file without a file_hash is not pending.
        conn.execute(
            "INSERT INTO files (path, mtime, kind) VALUES ('nohash.txt', 1000, 'text')",
            [],
        ).unwrap();
        let pending2 = get_files_pending_content(&conn, &store).unwrap();
        assert_eq!(pending2, 1, "file without file_hash should not be counted as pending");
    }

    /// Present for hashes whose last hex digit is even.
    struct EvenStore;

    impl find_content_store::ContentStore for EvenStore {
        fn put(&self, _: &ContentKey, _: &str) -> anyhow::Result<bool> { Ok(false) }
        fn delete(&self, _: &ContentKey) -> anyhow::Result<()> { Ok(()) }
        fn get_lines(&self, _: &ContentKey, _: usize, _: usize) -> anyhow::Result<Option<Vec<(usize, String)>>> { Ok(None) }
        fn contains(&self, k: &ContentKey) -> anyhow::Result<bool> {
            Ok(u8::from_str_radix(&k.as_str()[63..], 16).unwrap().is_multiple_of(2))
        }
        fn compact(&self, _: &HashSet<ContentKey>, _: bool) -> anyhow::Result<CompactResult> {
            Ok(CompactResult { units_scanned: 0, units_rewritten: 0, units_deleted: 0, chunks_removed: 0, bytes_freed: 0 })
        }
    }

    /// More distinct hashes than one batch (and not a multiple of the batch
    /// size), with a mix of present and missing keys, plus duplicate hashes.
    #[test]
    fn test_get_files_pending_content_spans_batches() {
        let conn = test_conn();
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..25_003u32 {
            // Two files share each hash: DISTINCT must collapse them.
            for dup in 0..2 {
                conn.execute(
                    "INSERT INTO files (path, mtime, kind, file_hash) VALUES (?1, 1000, 'text', ?2)",
                    params![format!("f{i}_{dup}.txt"), format!("{i:064x}")],
                ).unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        let expected_missing = (0..25_003u32).filter(|i| i % 2 == 1).count();
        assert_eq!(get_files_pending_content(&conn, &EvenStore).unwrap(), expected_missing);
        assert_eq!(get_files_pending_content(&conn, &EmptyStore).unwrap(), 25_003);
    }

    #[test]
    fn test_get_stats_by_ext_excludes_archive_members() {
        let conn = test_conn();

        conn.execute(
            "INSERT INTO files (path, mtime, kind) VALUES ('script.js', 1000, 'text')",
            [],
        ).unwrap();
        // Archive member path contains '::' — should be excluded.
        conn.execute(
            "INSERT INTO files (path, mtime, kind) VALUES ('outer.zip::module.js', 1000, 'text')",
            [],
        ).unwrap();

        let by_ext = get_stats_by_ext(&conn).unwrap();
        let js_entry = by_ext.iter().find(|e| e.ext == "js");
        assert!(js_entry.is_some(), "js extension should appear");
        assert_eq!(js_entry.unwrap().count, 1, "archive member must be excluded; only 1 outer file");
    }

    #[test]
    fn test_upsert_indexing_errors_increments_count() {
        let conn = test_conn();

        let failure = IndexingFailure { path: "bad.txt".into(), error: "oops".into() };

        upsert_indexing_errors(&conn, &[failure.clone()], 1000).unwrap();
        upsert_indexing_errors(&conn, &[failure.clone()], 2000).unwrap();

        let count: i64 = conn.query_row(
            "SELECT count FROM indexing_errors WHERE path = 'bad.txt'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 2, "calling upsert twice should increment count to 2");

        let last_seen: i64 = conn.query_row(
            "SELECT last_seen FROM indexing_errors WHERE path = 'bad.txt'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(last_seen, 2000, "last_seen should be updated to the second call's timestamp");
    }

    #[test]
    fn test_get_stats_counts_files_by_kind() {
        let conn = test_conn();

        conn.execute("INSERT INTO files (path, mtime, kind) VALUES ('a.txt', 1000, 'text')", []).unwrap();
        conn.execute("INSERT INTO files (path, mtime, kind) VALUES ('b.txt', 1000, 'text')", []).unwrap();
        conn.execute("INSERT INTO files (path, mtime, kind) VALUES ('img.png', 1000, 'image')", []).unwrap();

        let (total, _size, by_kind) = get_stats(&conn).unwrap();
        assert_eq!(total, 3);
        assert_eq!(by_kind[&FileKind::Text].count, 2);
        assert_eq!(by_kind[&FileKind::Image].count, 1);
    }

    #[test]
    fn test_upsert_indexing_errors_empty_is_noop() {
        let conn = test_conn();
        // Should not panic or error on empty input.
        upsert_indexing_errors(&conn, &[], 1000).unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM indexing_errors", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }
}
