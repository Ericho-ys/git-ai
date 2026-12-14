//! Notes backend module.
//!
//! `notes::db` provides the dedicated `~/.git-ai/internal/notes-db` SQLite store
//! used by the HTTP notes backend as both a write queue and a local read cache.
//!
//! `notes::sync_queue` tracks failed `refs/notes/ai` pushes for the git-notes
//! backend so the daemon can retry without blocking the user's code push.
//!
//! `notes::reference_server` is an in-memory reference implementation of the
//! HTTP wire contract — used for local testing, benchmarking, and as
//! documentation of what a real backend must implement.

pub mod db;
pub mod reference_server;
pub mod sync_queue;
