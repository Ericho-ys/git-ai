use crate::git::refs::{
    AI_AUTHORSHIP_PUSH_REFSPEC, abort_notes_merge, conflicting_note_commits, copy_ref,
    fallback_merge_notes_ours, merge_notes_from_ref, merge_notes_from_ref_default_strategy,
    ref_exists, tracking_ref_for_remote,
};
use crate::{
    error::GitAiError,
    git::{cli_parser::ParsedGitInvocation, repository::exec_git},
};

use super::repository::Repository;

#[cfg(windows)]
fn disabled_hooks_config() -> &'static str {
    "core.hooksPath=NUL"
}

#[cfg(not(windows))]
fn disabled_hooks_config() -> &'static str {
    "core.hooksPath=/dev/null"
}

/// Result of checking for authorship notes on a remote
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotesExistence {
    /// Notes were found and fetched from the remote
    Found,
    /// Confirmed that no notes exist on the remote
    NotFound,
}

pub fn fetch_remote_from_args(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
) -> Result<String, GitAiError> {
    let remotes = repository.remotes().ok();
    let remote_names: Vec<String> = remotes
        .as_ref()
        .map(|r| {
            (0..r.len())
                .filter_map(|i| r.get(i).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // 2) Fetch authorship refs from the appropriate remote
    // Try to detect remote (named remote, URL, or local path) from args first
    let positional_remote = extract_repository_arg_from_args(&parsed_args.command_args);
    let specified_remote = positional_remote.or_else(|| {
        parsed_args
            .command_args
            .iter()
            .find(|a| remote_names.iter().any(|r| r == *a))
            .cloned()
    });

    let remote = specified_remote
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten());

    remote.map(|r| r.to_string()).ok_or_else(|| {
        GitAiError::Generic(
            "Could not determine a remote for fetch/push operation. \
                 No remote was specified in args, no upstream is configured, \
                 and no default remote was found."
                .to_string(),
        )
    })
}

pub fn push_remote_from_args(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
) -> Result<String, GitAiError> {
    let remotes = repository.remotes().ok();
    let remote_names: Vec<String> = remotes
        .as_ref()
        .map(|r| {
            (0..r.len())
                .filter_map(|i| r.get(i).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let specified_remote =
        extract_repository_arg_from_args(&parsed_args.command_args).or_else(|| {
            parsed_args
                .command_args
                .iter()
                .find(|a| remote_names.iter().any(|r| r == *a))
                .cloned()
        });

    let remote = specified_remote
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten());

    remote.map(|r| r.to_string()).ok_or_else(|| {
        GitAiError::Generic(
            "Could not determine a remote for push operation. \
                 No remote was specified in args, no upstream is configured, \
                 and no default remote was found."
                .to_string(),
        )
    })
}

/// Try to fetch authorship notes from all remotes for source commits that are missing
/// local notes. Used before rewrite attribution so remote source notes are available
/// locally before we copy/shift them.
///
/// Uses the safe fetch pattern (tracking ref + merge with `-s ours`) so local notes
/// are never overwritten. If one or more fetches fail, keep trying the remaining
/// remotes; only return an error if the requested source notes are still missing
/// afterward.
pub fn fetch_missing_notes_for_commits(
    repository: &Repository,
    source_commits: &[String],
) -> Result<(), GitAiError> {
    use std::collections::HashSet;

    fn noted_commits(repository: &Repository, commit_shas: &[String]) -> HashSet<String> {
        // Backend-aware presence check: on the HTTP backend notes live in the
        // notes-db cache, not refs/notes/ai — without this, every rewrite of
        // cached-note commits triggered pointless notes fetches from all remotes.
        crate::git::notes_api::commits_with_notes(repository, commit_shas).unwrap_or_default()
    }

    let noted_before_fetch = noted_commits(repository, source_commits);

    let missing: Vec<&String> = source_commits
        .iter()
        .filter(|sha| !noted_before_fetch.contains(sha.as_str()))
        .collect();

    if missing.is_empty() {
        return Ok(());
    }

    // On the HTTP notes backend the server — not refs/notes/ai — is the
    // source of truth: pull the missing source notes straight from it into
    // the local cache first. The git refs fetch below requires working SSH
    // auth in the daemon's environment and only helps repos whose notes live
    // in refs; rewrites were stranding notes whenever that fetch failed
    // (e.g. `Permission denied (publickey)`) even though the backend held
    // every source note.
    if crate::config::Config::fresh().notes_backend_enabled() {
        let missing_owned: Vec<String> = missing.iter().map(|sha| sha.to_string()).collect();
        match crate::git::notes_api::warm_cache_for_commits(&missing_owned) {
            Ok(cached) => {
                let cached: HashSet<String> = cached.into_iter().collect();
                if missing_owned.iter().all(|sha| cached.contains(sha)) {
                    return Ok(());
                }
            }
            Err(e) => {
                tracing::debug!("HTTP backend fetch for missing source notes failed: {}", e);
            }
        }
    }

    tracing::debug!(
        "Source commits missing notes: {:?}, trying to fetch from remotes",
        missing
    );

    let mut first_fetch_error: Option<GitAiError> = None;
    if let Ok(remotes) = repository.remotes_with_urls() {
        for (remote_name, _) in remotes {
            tracing::debug!("Attempting safe notes fetch from remote {}", remote_name);
            match fetch_authorship_notes(repository, &remote_name) {
                Ok(_) => tracing::debug!("Fetched and merged notes from remote {}", remote_name),
                Err(e) => {
                    tracing::debug!("Notes fetch from remote {} failed: {}", remote_name, e);
                    if first_fetch_error.is_none() {
                        first_fetch_error = Some(e);
                    }
                }
            }
        }
    }

    if let Some(error) = first_fetch_error {
        let noted_after_fetch = noted_commits(repository, source_commits);
        let still_missing: Vec<&String> = source_commits
            .iter()
            .filter(|sha| !noted_after_fetch.contains(sha.as_str()))
            .collect();
        if !still_missing.is_empty() {
            return Err(GitAiError::Generic(format!(
                "failed to fetch authorship notes for source commits {:?}: {}",
                still_missing, error
            )));
        }
    }

    Ok(())
}

/// Best-effort variant of [`fetch_missing_notes_for_commits`] for rewrite
/// attribution. A failed fetch must not abort the note shift: sources whose
/// notes are available locally still deserve migration, and sources that stay
/// missing end up without a note either way — aborting only widens the loss
/// to every commit in the rewrite.
pub fn fetch_missing_notes_for_commits_best_effort(
    repository: &Repository,
    source_commits: &[String],
) {
    if let Err(error) = fetch_missing_notes_for_commits(repository, source_commits) {
        tracing::warn!(
            %error,
            "source-note fetch failed; shifting the notes that are available locally"
        );
    }
}

// for use with post-fetch and post-pull and post-clone hooks
// Returns Ok(NotesExistence::Found) if notes were found and fetched,
// Ok(NotesExistence::NotFound) if confirmed no notes exist on remote,
// Err(...) for actual errors (network, permissions, etc.)
pub fn fetch_authorship_notes(
    repository: &Repository,
    remote_name: &str,
) -> Result<NotesExistence, GitAiError> {
    // Generate tracking ref for this remote
    let tracking_ref = tracking_ref_for_remote(remote_name);

    tracing::info!(
        remote = %remote_name,
        backend = %"git_notes",
        tracking_ref = %tracking_ref,
        "fetching authorship notes"
    );
    tracing::debug!(
        "fetching authorship notes for remote '{}' to tracking ref '{}'",
        remote_name,
        tracking_ref
    );

    // Fetch notes to tracking ref with explicit refspec.
    // If the remote does not have refs/notes/ai yet, treat that as NotFound.
    let fetch_refspec = format!("+refs/notes/ai:{}", tracking_ref);

    // Build the internal authorship fetch with explicit flags and disabled hooks.
    // IMPORTANT: use repository.global_args_for_exec() to ensure -C flag is present for bare repos.
    let fetch_authorship = build_authorship_fetch_args(
        repository.global_args_for_exec(),
        remote_name,
        &fetch_refspec,
    );

    tracing::debug!("fetch command: {:?}", fetch_authorship);

    match exec_git(&fetch_authorship) {
        Ok(output) => {
            tracing::debug!(
                "fetch stdout: '{}'",
                String::from_utf8_lossy(&output.stdout)
            );
            tracing::debug!(
                "fetch stderr: '{}'",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(e) => {
            if is_missing_remote_notes_ref_error(&e) {
                tracing::debug!(
                    "no authorship notes found on remote '{}', nothing to sync",
                    remote_name
                );
                return Ok(NotesExistence::NotFound);
            }
            tracing::debug!("authorship fetch failed: {}", e);
            return Err(e);
        }
    }

    // After successful fetch, merge the tracking ref into refs/notes/ai
    let local_notes_ref = "refs/notes/ai";

    if crate::git::refs::ref_exists(repository, &tracking_ref) {
        if crate::git::refs::ref_exists(repository, local_notes_ref) {
            // Both exist - merge them
            tracing::debug!(
                "merging authorship notes from {} into {}",
                tracking_ref,
                local_notes_ref
            );
            if let Err(e) = merge_notes_from_ref(repository, &tracking_ref) {
                tracing::debug!("notes merge failed: {}", e);
                // Fallback: manually merge notes when git notes merge crashes
                if let Err(e2) = fallback_merge_notes_ours(repository, &tracking_ref) {
                    tracing::debug!("fallback merge also failed: {}", e2);
                    return Err(e2);
                }
            }
        } else {
            // Only tracking ref exists - copy it to local
            tracing::debug!(
                "initializing {} from tracking ref {}",
                local_notes_ref,
                tracking_ref
            );
            if let Err(e) = copy_ref(repository, &tracking_ref, local_notes_ref) {
                tracing::debug!("notes copy failed: {}", e);
                return Err(e);
            }
        }
    } else {
        tracing::debug!("tracking ref {} was not created after fetch", tracking_ref);
    }

    Ok(NotesExistence::Found)
}

fn is_missing_remote_notes_ref_error(error: &GitAiError) -> bool {
    let GitAiError::GitCliError { stderr, .. } = error else {
        return false;
    };

    let stderr_lower = stderr.to_ascii_lowercase();
    stderr_lower.contains("refs/notes/ai")
        && (stderr_lower.contains("couldn't find remote ref")
            || stderr_lower.contains("could not find remote ref")
            || stderr_lower.contains("remote ref does not exist")
            || stderr_lower.contains("not our ref"))
}
/// Maximum number of fetch-merge-push attempts before giving up.
/// On busy monorepos, concurrent pushers can cause non-fast-forward rejections
/// even after a successful merge, so we retry the full cycle.
const PUSH_NOTES_MAX_ATTEMPTS: usize = 3;

// for use with post-push hook
pub fn push_authorship_notes(repository: &Repository, remote_name: &str) -> Result<(), GitAiError> {
    // Belt-and-suspenders: when the HTTP backend is active, notes are not stored
    // in refs/notes/ai so there is nothing to push.
    if crate::config::Config::get().notes_backend_kind() == crate::config::NotesBackendKind::Http {
        tracing::debug!("push_authorship_notes: skipping refs/notes/ai push (Http backend active)");
        return Ok(());
    }

    let mut last_error = None;

    for attempt in 0..PUSH_NOTES_MAX_ATTEMPTS {
        if attempt > 0 {
            tracing::debug!(
                "retrying notes push (attempt {}/{})",
                attempt + 1,
                PUSH_NOTES_MAX_ATTEMPTS
            );
        }

        fetch_and_merge_tracking_notes(repository, remote_name)?;

        // Push notes without force (requires fast-forward)
        let push_args = build_authorship_push_args(repository.global_args_for_exec(), remote_name);

        tracing::debug!("pushing authorship refs (no force): {:?}", &push_args);

        match exec_git(&push_args) {
            Ok(_) => return Ok(()),
            Err(e) => {
                tracing::debug!("authorship push failed: {}", e);
                if is_non_fast_forward_error(&e) && attempt + 1 < PUSH_NOTES_MAX_ATTEMPTS {
                    // Another pusher updated remote notes between our merge and push.
                    // Retry the full fetch-merge-push cycle.
                    last_error = Some(e);
                    continue;
                }
                return Err(e);
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| GitAiError::Generic("notes push exhausted retries".to_string())))
}

/// Fetch remote notes into a tracking ref and merge into local refs/notes/ai.
///
/// Push direction: failures must NOT be swallowed. Previously this function
/// returned `()` — a failed fetch/merge was logged at debug level and the push
/// then went out with a diverged local ref, got rejected as non-fast-forward,
/// and after retries the notes stayed stranded locally with no signal. Every
/// failure now propagates so callers (and the unsynced-notes queue) can retry.
///
/// The merge also must not drop remote notes: `-s ours` is safe on the fetch
/// path (it keeps the note this machine just wrote) but destructive here — a
/// newer remote note for the same commit would be overwritten locally and the
/// push would publish that loss. So we run git's default merge (notes for
/// different commits merge cleanly) and fail explicitly on true conflicts.
fn fetch_and_merge_tracking_notes(
    repository: &Repository,
    remote_name: &str,
) -> Result<(), GitAiError> {
    let tracking_ref = tracking_ref_for_remote(remote_name);
    let fetch_refspec = format!("+refs/notes/ai:{}", tracking_ref);

    let fetch_args = build_authorship_fetch_args(
        repository.global_args_for_exec(),
        remote_name,
        &fetch_refspec,
    );

    tracing::debug!("pre-push authorship fetch: {:?}", &fetch_args);

    if let Err(e) = exec_git(&fetch_args) {
        // Remote has no notes ref yet: nothing to merge, local can push as-is.
        if is_missing_remote_notes_ref_error(&e) {
            return Ok(());
        }
        // Network/auth/etc.: abort this push attempt instead of pushing a
        // diverged local ref that is guaranteed to be rejected.
        return Err(e);
    }

    let local_notes_ref = "refs/notes/ai";

    if !ref_exists(repository, &tracking_ref) {
        return Ok(());
    }

    if !ref_exists(repository, local_notes_ref) {
        // Only tracking ref exists - copy it to local
        tracing::debug!(
            "pre-push: initializing {} from {}",
            local_notes_ref,
            tracking_ref
        );
        copy_ref(repository, &tracking_ref, local_notes_ref)?;
        return Ok(());
    }

    // Both exist - merge with git's default strategy (NOT `-s ours`).
    tracing::debug!(
        "pre-push: merging {} into {}",
        tracking_ref,
        local_notes_ref
    );
    if let Err(e) = merge_notes_from_ref_default_strategy(repository, &tracking_ref) {
        tracing::debug!("pre-push notes merge failed: {}", e);
        let _ = abort_notes_merge(repository);
        // Distinguish a true content conflict (same commit, different note on
        // each side) from git's fanout-merge crash seen on some platforms.
        let conflicts = conflicting_note_commits(repository, local_notes_ref, &tracking_ref)
            .unwrap_or_default();
        if !conflicts.is_empty() {
            // Refusing is what saves the remote note: pushing the local side
            // would overwrite it. Surfaced as an error so the sync queue keeps
            // the commit pending instead of silently dropping the remote note.
            let sample: Vec<String> = conflicts
                .iter()
                .take(5)
                .map(|s| s.chars().take(9).collect())
                .collect();
            return Err(GitAiError::Generic(format!(
                "authorship notes conflict on {} commit(s) ({}): the remote already has a different note for the same commit. Refusing to overwrite it. Resolve with `git notes --ref=ai merge` or wait for content-level note merge support.",
                conflicts.len(),
                sample.join(", ")
            )));
        }
        // Non-conflict failure (fanout crash): fast-import fallback. Safe here
        // because conflicts is empty, so local-wins can never drop a differing
        // remote note for the same commit.
        fallback_merge_notes_ours(repository, &tracking_ref)?;
    }
    Ok(())
}

fn is_non_fast_forward_error(error: &GitAiError) -> bool {
    let GitAiError::GitCliError { stderr, .. } = error else {
        return false;
    };
    // Git prints either "non-fast-forward" or the shorter "(fetch first)" /
    // "rejected ... remote contains work" form depending on version/context.
    // Treat all as retryable: a concurrent pusher may have updated remote notes
    // between our merge and push.
    let s = stderr.to_ascii_lowercase();
    s.contains("non-fast-forward")
        || s.contains("(fetch first)")
        || (s.contains("rejected") && s.contains("remote contains work"))
}

fn extract_repository_arg_from_args(args: &[String]) -> Option<String> {
    let mut after_double_dash = false;

    for arg in args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                continue;
            }
            if arg.starts_with('-') {
                // Option; skip
                continue;
            }
        }

        // Candidate positional arg; determine if it's a repository URL/path
        let s = arg.as_str();

        // 1) URL forms (https://, ssh://, file://, git://, etc.)
        if s.contains("://") || s.starts_with("file://") {
            return Some(arg.clone());
        }

        // 2) SCP-like syntax: user@host:path
        if s.contains('@') && s.contains(':') && !s.contains("://") {
            return Some(arg.clone());
        }

        // 3) Local path forms
        if s.starts_with('/') || s.starts_with("./") || s.starts_with("../") || s.starts_with("~/")
        {
            return Some(arg.clone());
        }

        // Heuristic: bare repo directories often end with .git
        if s.ends_with(".git") {
            return Some(arg.clone());
        }

        // 4) As a last resort, if the path exists on disk, treat as local path
        if std::path::Path::new(s).exists() {
            return Some(arg.clone());
        }

        // Otherwise, do not treat this positional token as a repository; likely a refspec
        break;
    }

    None
}

fn with_disabled_hooks(mut args: Vec<String>) -> Vec<String> {
    args.push("-c".to_string());
    args.push(disabled_hooks_config().to_string());
    args
}

fn build_authorship_fetch_args(
    global_args: Vec<String>,
    remote_name: &str,
    fetch_refspec: &str,
) -> Vec<String> {
    let mut args = with_disabled_hooks(global_args);
    args.push("fetch".to_string());
    args.push("--no-tags".to_string());
    args.push("--recurse-submodules=no".to_string());
    args.push("--no-write-fetch-head".to_string());
    args.push("--no-write-commit-graph".to_string());
    args.push("--no-auto-maintenance".to_string());
    // Empty --refmap ignores remote.*.fetch. A configured
    // +refs/notes/ai:refs/notes/ai would otherwise force the fetched notes
    // onto the live refs/notes/ai and drop the commit just fast-imported.
    args.push("--refmap=".to_string());
    args.push(remote_name.to_string());
    args.push(fetch_refspec.to_string());
    args
}

fn build_authorship_push_args(global_args: Vec<String>, remote_name: &str) -> Vec<String> {
    let mut args = with_disabled_hooks(global_args);
    args.push("push".to_string());
    args.push("--quiet".to_string());
    args.push("--no-recurse-submodules".to_string());
    args.push("--no-verify".to_string());
    args.push("--no-signed".to_string());
    args.push(remote_name.to_string());
    args.push(AI_AUTHORSHIP_PUSH_REFSPEC.to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_http_backend_env(db_path: &str, server_url: &str) {
        // Safety: test-only env var manipulation, serialized on notes_db_env.
        unsafe {
            std::env::set_var("GIT_AI_TEST_NOTES_DB_PATH", db_path);
            std::env::set_var("GIT_AI_NOTES_BACKEND_KIND", "http");
            std::env::set_var("GIT_AI_NOTES_BACKEND_URL", server_url);
            std::env::set_var("GIT_AI_API_KEY", "sync-authorship-test-key");
        }
    }

    fn clear_http_backend_env() {
        unsafe {
            std::env::remove_var("GIT_AI_TEST_NOTES_DB_PATH");
            std::env::remove_var("GIT_AI_NOTES_BACKEND_KIND");
            std::env::remove_var("GIT_AI_NOTES_BACKEND_URL");
            std::env::remove_var("GIT_AI_API_KEY");
        }
    }

    /// Regression: a rewrite's missing source notes must be fetched from the
    /// HTTP notes backend when the git refs fetch cannot succeed (e.g. the
    /// daemon's environment has no SSH auth to the remote). This path was
    /// previously refs-fetch-only, so rebases/restacks stranded authorship
    /// notes with `failed to fetch authorship notes for source commits`
    /// even though the backend held every source note.
    #[test]
    #[serial_test::serial(notes_db_env)]
    fn fetch_missing_notes_pulls_sources_from_http_backend_when_refs_fetch_fails() {
        use crate::git::test_utils::TmpRepo;
        use tempfile::NamedTempFile;

        let tmp_db = NamedTempFile::new().expect("tmp notes-db");

        let repo = TmpRepo::new().expect("TmpRepo::new");
        repo.write_file("src.txt", "content", false).expect("write");
        let sha = repo.commit_all("source commit").expect("commit");

        // A remote whose fetch always fails, standing in for broken SSH auth.
        repo.git_command(&["remote", "add", "origin", "/nonexistent/git-ai-test-remote"])
            .expect("remote add");

        // The backend holds the note the local cache and refs are missing.
        let mut server = mockito::Server::new();
        let notes_json =
            serde_json::json!({ "notes": { sha.clone(): "server-note-content" } }).to_string();
        let _mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/worker/notes/".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&notes_json)
            .create();

        set_http_backend_env(tmp_db.path().to_str().unwrap(), &server.url());

        let result = fetch_missing_notes_for_commits(repo.gitai_repo(), std::slice::from_ref(&sha));

        // The note must now be in the local cache as an already-synced row.
        let cached = {
            let db = crate::notes::db::NotesDatabase::global().expect("global db");
            let lock = db.lock().expect("lock");
            lock.get_note(&sha).expect("get_note")
        };
        clear_http_backend_env();

        assert!(
            result.is_ok(),
            "fetch_missing_notes_for_commits should succeed via the HTTP backend: {:?}",
            result
        );
        assert_eq!(cached, Some("server-note-content".to_string()));
    }

    /// The error contract is preserved: when neither the HTTP backend nor
    /// any remote can produce the missing source notes, the fetch still
    /// fails loudly with the missing SHAs.
    #[test]
    #[serial_test::serial(notes_db_env)]
    fn fetch_missing_notes_still_errors_when_backend_lacks_note() {
        use crate::git::test_utils::TmpRepo;
        use tempfile::NamedTempFile;

        let tmp_db = NamedTempFile::new().expect("tmp notes-db");

        let repo = TmpRepo::new().expect("TmpRepo::new");
        repo.write_file("src.txt", "missing content", false)
            .expect("write");
        let sha = repo.commit_all("missing source commit").expect("commit");
        repo.git_command(&["remote", "add", "origin", "/nonexistent/git-ai-test-remote"])
            .expect("remote add");

        let mut server = mockito::Server::new();
        let _mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/worker/notes/".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"notes": {}}"#)
            .create();

        set_http_backend_env(tmp_db.path().to_str().unwrap(), &server.url());
        let result = fetch_missing_notes_for_commits(repo.gitai_repo(), std::slice::from_ref(&sha));
        clear_http_backend_env();

        let err = result.expect_err("missing everywhere should still be an error");
        assert!(
            err.to_string().contains(&sha),
            "error should name the missing sha: {err}"
        );
    }

    #[test]
    fn authorship_fetch_args_always_disable_hooks() {
        let disabled_hooks = disabled_hooks_config();
        let args = build_authorship_fetch_args(
            vec!["-C".to_string(), "/tmp/repo".to_string()],
            "origin",
            "+refs/notes/ai:refs/notes/ai-remote/origin",
        );

        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == disabled_hooks)
        );
        assert!(args.contains(&"fetch".to_string()));
        assert!(
            args.iter().any(|arg| arg == "--refmap="),
            "notes fetch must ignore remote.fetch so it cannot clobber refs/notes/ai"
        );
    }

    #[test]
    fn authorship_push_args_always_disable_hooks() {
        let disabled_hooks = disabled_hooks_config();
        let args =
            build_authorship_push_args(vec!["-C".to_string(), "/tmp/repo".to_string()], "origin");

        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == disabled_hooks)
        );
        assert!(args.contains(&"push".to_string()));
    }

    #[test]
    fn repository_arg_extractor_recognizes_explicit_paths_and_urls() {
        assert_eq!(
            extract_repository_arg_from_args(&[
                "/tmp/remote.git".to_string(),
                "HEAD:refs/heads/main".to_string()
            ]),
            Some("/tmp/remote.git".to_string())
        );
        assert_eq!(
            extract_repository_arg_from_args(&[
                "https://example.com/repo.git".to_string(),
                "main".to_string()
            ]),
            Some("https://example.com/repo.git".to_string())
        );
        assert_eq!(
            extract_repository_arg_from_args(&["HEAD:refs/heads/main".to_string()]),
            None
        );
    }

    #[test]
    fn missing_remote_notes_ref_error_is_detected() {
        let err = GitAiError::GitCliError {
            code: Some(128),
            stderr: "fatal: couldn't find remote ref refs/notes/ai".to_string(),
            args: vec!["fetch".to_string(), "origin".to_string()],
        };
        assert!(is_missing_remote_notes_ref_error(&err));
    }

    #[test]
    fn missing_remote_notes_ref_error_ignores_unrelated_git_errors() {
        let err = GitAiError::GitCliError {
            code: Some(128),
            stderr: "fatal: Authentication failed for 'https://github.com/org/repo.git/'"
                .to_string(),
            args: vec!["fetch".to_string(), "origin".to_string()],
        };
        assert!(!is_missing_remote_notes_ref_error(&err));
    }

    #[test]
    fn non_fast_forward_error_detects_fetch_first_form() {
        let err = GitAiError::GitCliError {
            code: Some(1),
            stderr: " ! [rejected] refs/notes/ai -> refs/notes/ai (fetch first)\nerror: failed to push some refs\nhint: Updates were rejected because the remote contains work that you do\nhint: not have locally.\n".to_string(),
            args: vec!["push".to_string()],
        };
        assert!(is_non_fast_forward_error(&err));
    }

    // ---- push 方向合并策略：不同 commit 干净合并，同 commit 冲突拒绝覆盖 ----

    /// 建一个 bare 仓库当远端，返回临时目录句柄
    fn init_bare_remote() -> tempfile::TempDir {
        let bare = tempfile::tempdir().expect("bare remote dir");
        let status = std::process::Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(bare.path())
            .output()
            .expect("git init --bare");
        assert!(status.status.success());
        bare
    }

    fn git_in_bare(bare: &tempfile::TempDir, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(bare.path())
            .args(args)
            .output()
            .expect("git in bare");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf8")
    }

    /// 机器 A：提交 c1 并写 note，推代码 + notes 到远端
    fn machine_a_pushes(bare: &tempfile::TempDir) -> (crate::git::test_utils::TmpRepo, String) {
        use crate::git::refs::git_backend_for_tests;
        let a = crate::git::test_utils::TmpRepo::new().expect("TmpRepo a");
        a.git_command(&["remote", "add", "origin", bare.path().to_str().unwrap()])
            .unwrap();
        a.write_file("a.txt", "from a", false).unwrap();
        let c1 = a.commit_all("commit from a").unwrap();
        git_backend_for_tests::notes_add(a.gitai_repo(), &c1, "note-from-a").unwrap();
        a.git_command(&["push", "origin", "HEAD:main"]).unwrap();
        push_authorship_notes(a.gitai_repo(), "origin").unwrap();
        (a, c1)
    }

    /// 机器 B：同步到 main 最新，拿到 A 的历史
    fn machine_b(bare: &tempfile::TempDir) -> crate::git::test_utils::TmpRepo {
        let b = crate::git::test_utils::TmpRepo::new().expect("TmpRepo b");
        b.git_command(&["remote", "add", "origin", bare.path().to_str().unwrap()])
            .unwrap();
        b.git_command(&["fetch", "origin"]).unwrap();
        b.git_command(&["reset", "--hard", "origin/main"]).unwrap();
        b
    }

    #[test]
    #[serial_test::serial(notes_db_env)]
    fn push_merges_notes_from_different_commits() {
        clear_http_backend_env();
        let bare = init_bare_remote();
        let (_a, c1) = machine_a_pushes(&bare);

        // 机器 B：在 A 的基础上提交 c2 并写 note，推送 notes
        use crate::git::refs::git_backend_for_tests;
        let b = machine_b(&bare);
        b.write_file("b.txt", "from b", false).unwrap();
        let c2 = b.commit_all("commit from b").unwrap();
        git_backend_for_tests::notes_add(b.gitai_repo(), &c2, "note-from-b").unwrap();
        b.git_command(&["push", "origin", "HEAD:main"]).unwrap();
        push_authorship_notes(b.gitai_repo(), "origin").unwrap();

        // 远端 notes 上两个 commit 的 note 都必须存在（合并而非覆盖）
        let list = git_in_bare(&bare, &["notes", "--ref=ai", "list"]);
        assert!(
            list.contains(&c1),
            "remote notes must keep A's note for c1: {list}"
        );
        assert!(
            list.contains(&c2),
            "remote notes must contain B's note for c2: {list}"
        );
    }

    #[test]
    #[serial_test::serial(notes_db_env)]
    fn push_refuses_to_overwrite_conflicting_remote_note() {
        clear_http_backend_env();
        let bare = init_bare_remote();
        let (_a, c1) = machine_a_pushes(&bare);

        // 机器 B：只同步代码（不拉 notes），对同一个 c1 写了内容不同的 note
        use crate::git::refs::git_backend_for_tests;
        let b = machine_b(&bare);
        git_backend_for_tests::notes_add(b.gitai_repo(), &c1, "note-from-b").unwrap();

        // 推送必须失败且明确报冲突——不能用本地 note 覆盖远端 A 的 note
        let err = push_authorship_notes(b.gitai_repo(), "origin")
            .expect_err("conflicting notes must not be pushed");
        assert!(
            err.to_string().contains("conflict"),
            "error must name the conflict: {err}"
        );

        // 远端 c1 的 note 仍是 A 的版本，没有被覆盖
        let note = git_in_bare(&bare, &["notes", "--ref=ai", "show", &c1]);
        assert_eq!(note.trim(), "note-from-a");
    }
}
