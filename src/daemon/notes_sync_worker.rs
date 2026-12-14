//! Background worker that retries failed `refs/notes/ai` pushes.
//!
//! Spawned once at daemon start. Every few seconds it drains due rows from
//! `notes::sync_queue`, runs `push_authorship_notes`, and updates status.
//! Conflicts are parked (no blind overwrite); transient errors back off.

use crate::error::GitAiError;
use crate::git::repository::find_repository_in_path;
use crate::git::sync_authorship::push_authorship_notes;
use crate::notes::sync_queue::{NotesSyncQueue, PendingSync};
use std::time::Duration;

/// How often the worker wakes to look for due rows.
const TICK_INTERVAL: Duration = Duration::from_secs(15);
/// Max rows processed per tick (keeps a tick short).
const BATCH_LIMIT: usize = 8;
/// Give up auto-retry after this many transient failures.
const MAX_ATTEMPTS: i64 = 12;
/// Re-arm `pushing` rows older than this (daemon crash mid-flight).
const STALE_PUSHING_SECS: i64 = 15 * 60;

/// Spawn the notes-sync loop on the current tokio runtime. Fire-and-forget.
pub fn spawn_notes_sync_worker() {
    tokio::spawn(async move {
        // Initial flush shortly after start so backlog from a previous
        // daemon lifetime is not stuck waiting for the first full tick.
        tokio::time::sleep(Duration::from_secs(2)).await;
        loop {
            if let Err(e) = tokio::task::spawn_blocking(run_sync_tick).await {
                tracing::warn!(%e, "notes sync worker tick join failed");
            }
            tokio::time::sleep(TICK_INTERVAL).await;
        }
    });
    tracing::info!("notes sync worker started");
}

/// One drain cycle. Also used by `git-ai notes sync` / tests.
pub fn run_sync_tick() -> Result<usize, GitAiError> {
    let db = NotesSyncQueue::global()?;
    let guard = db
        .lock()
        .map_err(|_| GitAiError::Generic("notes sync queue lock poisoned".to_string()))?;

    let recovered = guard.recover_stale_pushing(STALE_PUSHING_SECS).unwrap_or(0);
    if recovered > 0 {
        tracing::info!(recovered, "re-armed stale notes sync pushing rows");
    }

    let batch = guard.dequeue_due(BATCH_LIMIT)?;
    drop(guard);

    let mut done = 0usize;
    for item in batch {
        process_one(&item);
        done += 1;
    }
    Ok(done)
}

fn process_one(item: &PendingSync) {
    let result = push_for_repo(&item.repo_path, &item.remote_name);
    let db = match NotesSyncQueue::global() {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!(%e, "cannot update notes sync queue after attempt");
            return;
        }
    };
    let Ok(guard) = db.lock() else {
        return;
    };

    match result {
        Ok(()) => {
            let _ = guard.mark_pushed(&item.repo_path, &item.remote_name);
            tracing::info!(
                repo = %item.repo_path,
                remote = %item.remote_name,
                "notes sync retry succeeded"
            );
        }
        Err(e) => {
            let msg = e.to_string();
            if is_conflict_error(&msg) {
                let _ = guard.mark_conflict(&item.repo_path, &item.remote_name, &msg);
                tracing::warn!(
                    repo = %item.repo_path,
                    remote = %item.remote_name,
                    error = %msg,
                    "notes sync parked on conflict"
                );
            } else {
                let _ = guard.mark_retry(&item.repo_path, &item.remote_name, &msg, MAX_ATTEMPTS);
                tracing::warn!(
                    repo = %item.repo_path,
                    remote = %item.remote_name,
                    error = %msg,
                    attempts = item.attempts + 1,
                    "notes sync retry failed; will back off"
                );
            }
        }
    }
}

fn push_for_repo(repo_path: &str, remote_name: &str) -> Result<(), GitAiError> {
    if crate::config::Config::get().notes_backend_kind() == crate::config::NotesBackendKind::Http {
        // HTTP backend owns its own queue; nothing to do for git notes.
        return Ok(());
    }
    let repo = find_repository_in_path(repo_path)?;
    push_authorship_notes(&repo, remote_name)?;
    verify_remote_notes_ref(&repo, remote_name)
}

/// Soft check: remote should advertise refs/notes/ai after a successful push.
/// Missing ref after push is treated as failure so the queue retries.
fn verify_remote_notes_ref(
    repo: &crate::git::repository::Repository,
    remote_name: &str,
) -> Result<(), GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.extend_from_slice(&[
        "ls-remote".to_string(),
        remote_name.to_string(),
        "refs/notes/ai".to_string(),
    ]);
    let output = crate::git::repository::exec_git(&args)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.lines().any(|l| l.contains("refs/notes/ai")) {
        Ok(())
    } else {
        Err(GitAiError::Generic(
            "notes push reported success but refs/notes/ai is missing on remote".to_string(),
        ))
    }
}

fn is_conflict_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("conflict") || lower.contains("authorship notes conflict")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_detector_matches_push_path_errors() {
        assert!(is_conflict_error(
            "authorship notes conflict on 1 commit(s) (abcdef123): the remote already has a different note"
        ));
        assert!(!is_conflict_error("fetch first"));
        assert!(!is_conflict_error("Authentication failed"));
    }
}
