//! `git ai notes status` / `git ai notes sync` — inspect and flush the
//! unsynced git-notes push queue.

use crate::daemon::notes_sync_worker;
use crate::error::GitAiError;
use crate::notes::sync_queue::{NotesSyncQueue, SyncQueueStatus};
use serde::Serialize;

#[derive(Debug, Serialize)]
struct NotesStatusJson {
    counts: SyncQueueStatus,
    problems: Vec<ProblemRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Serialize)]
struct ProblemRow {
    repo_path: String,
    remote_name: String,
    status: String,
    attempts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}

pub fn handle_notes_status(args: &[String]) {
    let json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("git ai notes status - Show unsynced authorship notes push queue");
        eprintln!();
        eprintln!("Usage: git ai notes status [--json]");
        eprintln!();
        eprintln!("Shows pending/failed/conflict rows from ~/.git-ai/internal/notes-sync-queue.");
        eprintln!("These are repos whose refs/notes/ai push failed after a code push;");
        eprintln!("the daemon retries them automatically.");
        return;
    }

    if let Err(e) = run_status(json) {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

pub fn handle_notes_sync(args: &[String]) {
    let json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("git ai notes sync - Immediately retry due notes push queue rows");
        eprintln!();
        eprintln!("Usage: git ai notes sync [--json]");
        eprintln!();
        eprintln!("Runs one drain cycle of the notes sync worker (same as the daemon tick).");
        return;
    }

    if let Err(e) = run_sync(json) {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

fn run_status(json: bool) -> Result<(), GitAiError> {
    let db = NotesSyncQueue::global()?;
    let guard = db
        .lock()
        .map_err(|_| GitAiError::Generic("notes sync queue lock poisoned".to_string()))?;
    let counts = guard.status_counts()?;
    let problems = guard.list_problems(50)?;
    drop(guard);

    let payload = NotesStatusJson {
        note: if counts.conflict > 0 || counts.failed > 0 {
            Some(
                "conflict/failed rows need attention: resolve local notes then run `git ai notes sync`, or push again."
                    .to_string(),
            )
        } else {
            None
        },
        counts,
        problems: problems
            .into_iter()
            .map(|p| ProblemRow {
                repo_path: p.repo_path,
                remote_name: p.remote_name,
                status: p.status,
                attempts: p.attempts,
                last_error: p.last_error,
            })
            .collect(),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "notes sync queue: pending={} pushing={} conflict={} failed={} pushed={}",
            payload.counts.pending,
            payload.counts.pushing,
            payload.counts.conflict,
            payload.counts.failed,
            payload.counts.pushed
        );
        for p in &payload.problems {
            println!(
                "  [{}] {} @{} attempts={}{}",
                p.status,
                p.repo_path,
                p.remote_name,
                p.attempts,
                p.last_error
                    .as_ref()
                    .map(|e| format!(" err={}", truncate(e, 120)))
                    .unwrap_or_default()
            );
        }
        if let Some(note) = &payload.note {
            println!("{note}");
        }
    }
    Ok(())
}

fn run_sync(json: bool) -> Result<(), GitAiError> {
    let processed = notes_sync_worker::run_sync_tick()?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "processed": processed })
        );
    } else {
        println!("notes sync: processed {processed} queue row(s)");
    }
    // Print status after sync for a one-shot view.
    run_status(json)?;
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}
