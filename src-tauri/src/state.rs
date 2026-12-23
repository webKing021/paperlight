use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard};

use crate::db::Db;
use crate::indexer::watcher::Watch;

/// Locks, also after a thread panicked while holding the lock: what is kept behind the locks of
/// this app is whole at every step, so one failed task must not stop all others.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct AppState {
    pub db: Db,
    pub scanning: AtomicBool,
    pub cancel: AtomicBool,
    /// Someone asked for a scan while one was running: run another when it ends.
    pub scan_again: AtomicBool,
    pub watch: Mutex<Option<Watch>>,
    /// Wakes the background text reader.
    pub content_wake: Mutex<Option<Sender<()>>>,
    /// Held while duplicates are being checked, so two checks never read the same files.
    pub dupes: Mutex<()>,
}

impl AppState {
    pub fn new(db: Db) -> Self {
        Self {
            db,
            scanning: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            scan_again: AtomicBool::new(false),
            watch: Mutex::new(None),
            content_wake: Mutex::new(None),
            dupes: Mutex::new(()),
        }
    }
}
