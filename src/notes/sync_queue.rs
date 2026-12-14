//! Unsynced git-notes push queue at `~/.git-ai/internal/notes-sync-queue`.
//!
//! The HTTP notes backend already has its own per-commit queue in `notes/db.rs`.
//! This queue covers the **git refs/notes/ai** path: when a post-push notes
//! sync fails (network, non-fast-forward after retries, conflict), the repo is
//! enqueued so a daemon worker can retry without blocking the user's code push.
//!
//! One row per `(repo_path, remote_name)`. Status machine:
//!   pending → pushing → pushed | conflict | failed
//! `failed` means exhausted transient retries; `conflict` needs human/content merge.

use crate::error::GitAiError;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: usize = 1;

const MIGRATIONS: &[&str] = &[
    r#"
    CREATE TABLE IF NOT EXISTS notes_sync_queue (
        repo_path       TEXT NOT NULL,
        remote_name     TEXT NOT NULL,
        status          TEXT NOT NULL DEFAULT 'pending',
        attempts        INTEGER NOT NULL DEFAULT 0,
        last_error      TEXT,
        next_retry_at   INTEGER NOT NULL DEFAULT 0,
        created_at      INTEGER NOT NULL,
        updated_at      INTEGER NOT NULL,
        PRIMARY KEY (repo_path, remote_name)
    );

    CREATE INDEX IF NOT EXISTS idx_notes_sync_pending
        ON notes_sync_queue(status, next_retry_at)
        WHERE status IN ('pending', 'failed');
    "#,
];

static QUEUE_DB: OnceLock<Mutex<NotesSyncQueue>> = OnceLock::new();

/// A row ready for the worker to process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSync {
    pub repo_path: String,
    pub remote_name: String,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub status: String,
}

/// Aggregate counts for `git-ai notes status` / MCP setup status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncQueueStatus {
    pub pending: i64,
    pub pushing: i64,
    pub conflict: i64,
    pub failed: i64,
    pub pushed: i64,
}

pub struct NotesSyncQueue {
    conn: Connection,
}

impl NotesSyncQueue {
    pub fn global() -> Result<&'static Mutex<NotesSyncQueue>, GitAiError> {
        let db = QUEUE_DB.get_or_init(|| match Self::new() {
            Ok(db) => Mutex::new(db),
            Err(e) => {
                eprintln!("[Error] Failed to initialize notes sync queue: {}", e);
                let temp_path = std::env::temp_dir().join("git-ai-notes-sync-queue-failed");
                let conn = crate::sqlite::open_with_memory_limits(&temp_path)
                    .expect("Failed to create temp notes-sync-queue DB");
                Mutex::new(NotesSyncQueue { conn })
            }
        });
        Ok(db)
    }

    pub fn open_at_path(path: &Path) -> Result<Self, GitAiError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = crate::sqlite::open_with_memory_limits(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA temp_store=MEMORY;
            "#,
        )?;
        let mut db = Self { conn };
        db.initialize_schema()?;
        Ok(db)
    }

    fn new() -> Result<Self, GitAiError> {
        Self::open_at_path(&Self::database_path()?)
    }

    fn database_path() -> Result<PathBuf, GitAiError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Ok(test_path) = std::env::var("GIT_AI_TEST_NOTES_SYNC_QUEUE_PATH") {
            return Ok(PathBuf::from(test_path));
        }

        let home = dirs::home_dir()
            .ok_or_else(|| GitAiError::Generic("Could not determine home directory".to_string()))?;
        Ok(home
            .join(".git-ai")
            .join("internal")
            .join("notes-sync-queue"))
    }

    fn initialize_schema(&mut self) -> Result<(), GitAiError> {
        let version_check: Result<usize, _> = self.conn.query_row(
            "SELECT value FROM schema_metadata WHERE key = 'version'",
            [],
            |row| row.get(0),
        );
        if let Ok(version) = version_check
            && version >= SCHEMA_VERSION
        {
            return Ok(());
        }

        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_metadata (
                key   TEXT PRIMARY KEY NOT NULL,
                value INTEGER NOT NULL
            );
            "#,
        )?;

        let current: usize = self
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        for (idx, sql) in MIGRATIONS.iter().enumerate() {
            if idx < current {
                continue;
            }
            self.conn.execute_batch(sql)?;
            self.conn.execute(
                "INSERT INTO schema_metadata(key, value) VALUES('version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![idx + 1],
            )?;
        }
        Ok(())
    }

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    /// Enqueue (or re-arm) a repo/remote for notes push retry.
    ///
    /// Existing `pushed` / `conflict` / `failed` rows are reset to `pending`
    /// so a fresh push failure starts the retry cycle again. `conflict` is
    /// also reset: the user may have resolved it locally.
    pub fn enqueue(
        &self,
        repo_path: &str,
        remote_name: &str,
        error: Option<&str>,
    ) -> Result<(), GitAiError> {
        let now = Self::now_secs();
        self.conn.execute(
            r#"
            INSERT INTO notes_sync_queue(
                repo_path, remote_name, status, attempts, last_error,
                next_retry_at, created_at, updated_at
            ) VALUES (?1, ?2, 'pending', 0, ?3, ?4, ?4, ?4)
            ON CONFLICT(repo_path, remote_name) DO UPDATE SET
                status = 'pending',
                last_error = excluded.last_error,
                next_retry_at = excluded.next_retry_at,
                updated_at = excluded.updated_at
            "#,
            params![repo_path, remote_name, error, now],
        )?;
        Ok(())
    }

    /// Claim up to `limit` rows that are due for retry. Marks them `pushing`.
    pub fn dequeue_due(&self, limit: usize) -> Result<Vec<PendingSync>, GitAiError> {
        let now = Self::now_secs();
        let tx = self.conn.unchecked_transaction()?;
        let mut stmt = tx.prepare(
            r#"
            SELECT repo_path, remote_name, attempts, last_error, status
            FROM notes_sync_queue
            WHERE status IN ('pending', 'failed')
              AND next_retry_at <= ?1
            ORDER BY next_retry_at ASC, updated_at ASC
            LIMIT ?2
            "#,
        )?;
        let rows: Vec<PendingSync> = stmt
            .query_map(params![now, limit as i64], |row| {
                Ok(PendingSync {
                    repo_path: row.get(0)?,
                    remote_name: row.get(1)?,
                    attempts: row.get(2)?,
                    last_error: row.get(3)?,
                    status: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        for item in &rows {
            tx.execute(
                r#"
                UPDATE notes_sync_queue
                SET status = 'pushing', updated_at = ?3
                WHERE repo_path = ?1 AND remote_name = ?2
                "#,
                params![item.repo_path, item.remote_name, now],
            )?;
        }
        tx.commit()?;
        Ok(rows)
    }

    pub fn mark_pushed(&self, repo_path: &str, remote_name: &str) -> Result<(), GitAiError> {
        let now = Self::now_secs();
        self.conn.execute(
            r#"
            UPDATE notes_sync_queue
            SET status = 'pushed', last_error = NULL, updated_at = ?3
            WHERE repo_path = ?1 AND remote_name = ?2
            "#,
            params![repo_path, remote_name, now],
        )?;
        Ok(())
    }

    pub fn mark_conflict(
        &self,
        repo_path: &str,
        remote_name: &str,
        error: &str,
    ) -> Result<(), GitAiError> {
        let now = Self::now_secs();
        self.conn.execute(
            r#"
            UPDATE notes_sync_queue
            SET status = 'conflict',
                last_error = ?3,
                attempts = attempts + 1,
                updated_at = ?4
            WHERE repo_path = ?1 AND remote_name = ?2
            "#,
            params![repo_path, remote_name, error, now],
        )?;
        Ok(())
    }

    /// Transient failure: bump attempts, schedule exponential backoff.
    /// After `max_attempts`, mark `failed` (still visible; status command can re-enqueue).
    pub fn mark_retry(
        &self,
        repo_path: &str,
        remote_name: &str,
        error: &str,
        max_attempts: i64,
    ) -> Result<(), GitAiError> {
        let now = Self::now_secs();
        let attempts: i64 = self.conn.query_row(
            "SELECT attempts FROM notes_sync_queue WHERE repo_path = ?1 AND remote_name = ?2",
            params![repo_path, remote_name],
            |row| row.get(0),
        )?;
        let next_attempts = attempts + 1;
        let status = if next_attempts >= max_attempts {
            "failed"
        } else {
            "pending"
        };
        // 5s, 10s, 20s, ... capped at 5 minutes
        let delay = (5i64 << attempts.min(6)).min(300);
        self.conn.execute(
            r#"
            UPDATE notes_sync_queue
            SET status = ?3,
                attempts = ?4,
                last_error = ?5,
                next_retry_at = ?6,
                updated_at = ?7
            WHERE repo_path = ?1 AND remote_name = ?2
            "#,
            params![
                repo_path,
                remote_name,
                status,
                next_attempts,
                error,
                now + delay,
                now
            ],
        )?;
        Ok(())
    }

    /// Reset stuck `pushing` rows (daemon crash mid-flight) back to pending.
    pub fn recover_stale_pushing(&self, stale_after_secs: i64) -> Result<usize, GitAiError> {
        let cutoff = Self::now_secs() - stale_after_secs;
        let n = self.conn.execute(
            r#"
            UPDATE notes_sync_queue
            SET status = 'pending', next_retry_at = 0, updated_at = ?1
            WHERE status = 'pushing' AND updated_at < ?2
            "#,
            params![Self::now_secs(), cutoff],
        )?;
        Ok(n)
    }

    pub fn status_counts(&self) -> Result<SyncQueueStatus, GitAiError> {
        let mut out = SyncQueueStatus::default();
        let mut stmt = self
            .conn
            .prepare("SELECT status, COUNT(*) FROM notes_sync_queue GROUP BY status")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (status, count) = row?;
            match status.as_str() {
                "pending" => out.pending = count,
                "pushing" => out.pushing = count,
                "conflict" => out.conflict = count,
                "failed" => out.failed = count,
                "pushed" => out.pushed = count,
                _ => {}
            }
        }
        Ok(out)
    }

    pub fn list_problems(&self, limit: usize) -> Result<Vec<PendingSync>, GitAiError> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT repo_path, remote_name, attempts, last_error, status
            FROM notes_sync_queue
            WHERE status IN ('pending', 'failed', 'conflict', 'pushing')
            ORDER BY
                CASE status
                    WHEN 'conflict' THEN 0
                    WHEN 'failed' THEN 1
                    WHEN 'pushing' THEN 2
                    ELSE 3
                END,
                updated_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(PendingSync {
                    repo_path: row.get(0)?,
                    remote_name: row.get(1)?,
                    attempts: row.get(2)?,
                    last_error: row.get(3)?,
                    status: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// Convenience: enqueue via the process-global queue. Best-effort — never panics.
pub fn enqueue_push_failure(repo_path: &str, remote_name: &str, error: &str) {
    match NotesSyncQueue::global() {
        Ok(db) => {
            if let Ok(guard) = db.lock() {
                if let Err(e) = guard.enqueue(repo_path, remote_name, Some(error)) {
                    tracing::warn!(%e, %repo_path, %remote_name, "failed to enqueue notes sync");
                } else {
                    tracing::warn!(
                        %repo_path,
                        %remote_name,
                        error = %error,
                        "authorship notes push failed; queued for retry"
                    );
                }
            }
        }
        Err(e) => tracing::warn!(%e, "notes sync queue unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn open_temp() -> (TempDir, NotesSyncQueue) {
        let dir = TempDir::new().unwrap();
        let db = NotesSyncQueue::open_at_path(&dir.path().join("q.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn enqueue_and_dequeue_marks_pushing() {
        let (_dir, db) = open_temp();
        db.enqueue("/repo", "origin", Some("boom")).unwrap();
        let due = db.dequeue_due(10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].repo_path, "/repo");
        assert_eq!(due[0].remote_name, "origin");

        let counts = db.status_counts().unwrap();
        assert_eq!(counts.pushing, 1);
        assert_eq!(counts.pending, 0);
    }

    #[test]
    fn mark_pushed_clears_error() {
        let (_dir, db) = open_temp();
        db.enqueue("/repo", "origin", Some("boom")).unwrap();
        let _ = db.dequeue_due(1).unwrap();
        db.mark_pushed("/repo", "origin").unwrap();
        let counts = db.status_counts().unwrap();
        assert_eq!(counts.pushed, 1);
        assert_eq!(counts.pushing, 0);
    }

    #[test]
    fn mark_retry_backs_off_then_fails() {
        let (_dir, db) = open_temp();
        db.enqueue("/repo", "origin", None).unwrap();
        let _ = db.dequeue_due(1).unwrap();
        db.mark_retry("/repo", "origin", "net", 2).unwrap();
        let counts = db.status_counts().unwrap();
        assert_eq!(counts.pending, 1);

        // Not due yet (backoff) — dequeue empty
        assert!(db.dequeue_due(1).unwrap().is_empty());

        // Force due
        db.conn
            .execute(
                "UPDATE notes_sync_queue SET next_retry_at = 0 WHERE repo_path = '/repo'",
                [],
            )
            .unwrap();
        let _ = db.dequeue_due(1).unwrap();
        db.mark_retry("/repo", "origin", "net", 2).unwrap();
        let counts = db.status_counts().unwrap();
        assert_eq!(counts.failed, 1);
    }

    #[test]
    fn mark_conflict_stops_auto_retry() {
        let (_dir, db) = open_temp();
        db.enqueue("/repo", "origin", None).unwrap();
        let _ = db.dequeue_due(1).unwrap();
        db.mark_conflict("/repo", "origin", "conflict on abc").unwrap();
        assert!(db.dequeue_due(10).unwrap().is_empty());
        let counts = db.status_counts().unwrap();
        assert_eq!(counts.conflict, 1);
    }

    #[test]
    fn recover_stale_pushing() {
        let (_dir, db) = open_temp();
        db.enqueue("/repo", "origin", None).unwrap();
        let _ = db.dequeue_due(1).unwrap();
        // Make it look stale
        db.conn
            .execute(
                "UPDATE notes_sync_queue SET updated_at = 1 WHERE repo_path = '/repo'",
                [],
            )
            .unwrap();
        let n = db.recover_stale_pushing(60).unwrap();
        assert_eq!(n, 1);
        let counts = db.status_counts().unwrap();
        assert_eq!(counts.pending, 1);
    }
}
