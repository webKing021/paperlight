//! Live updates: turns file-system events into index changes while Paperlight runs.
//!
//! Efficiency rules:
//! * **Planned watches.** Drive roots and folders that contain excluded children (e.g. a user
//!   profile containing `AppData`) are watched *non-recursively*; everything else gets one
//!   recursive watch. So Windows, Program Files and AppData never produce a single event.
//!   On Linux a recursive watch is really one watch per folder, `node_modules` and `.git`
//!   included, so there every wanted folder gets its own and excluded trees cost nothing.
//! * **Early filtering.** Events for excluded paths or clearly irrelevant files (`.tmp`,
//!   `.log`, `.jpg`…) are dropped on notify's thread before they are queued.
//! * **Batching.** Events are applied in one transaction once the disk has been quiet for
//!   300 ms (at most every 2 s). New folders are watched first and read second, so nothing
//!   that lands in them in between is missed.
//! * **Identity-preserving.** Deletions inside a batch are deferred, so a rename, a move to
//!   another folder, or Office's "write temp file, swap names" save keeps the same row (and
//!   with it favourites, history and tags).
//! * **Honest about limits.** Linux needs one watch per folder and allows only so many. Once
//!   they run out, the folders left over are covered by a quiet rescan every 15 minutes, and
//!   the app says so. Nothing runs on a timer otherwise.

mod apply;
mod events;
mod scope;
#[cfg(test)]
mod tests;
mod watches;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{Event, RecommendedWatcher};
use tauri::{AppHandle, Emitter, Manager};

use super::filters::{Exclusions, Formats};
use super::scanner::ScanMode;
use super::{priority, spawn_scan};
use crate::db::roots;
use crate::error::{AppError, AppResult};
use crate::state::{lock, AppState};
pub use apply::Applied;
use apply::Applier;
use events::{is_relevant, to_ops};
use scope::Scope;
use watches::Watches;

const QUIET: Duration = Duration::from_millis(300);
const MAX_BATCH: Duration = Duration::from_secs(2);
/// How often everything is rescanned while some folders can't be watched, and the least time
/// between two rescans the watcher starts. The interface names this number too (StatusBar.tsx,
/// settings/Locations.tsx).
const RESCAN_GAP: Duration = Duration::from_secs(15 * 60);
/// When to try again if another scan was already running.
const RESCAN_RETRY: Duration = Duration::from_secs(60);
/// A stopped watcher gives its watches back a moment later, on its own thread.
const RELEASE_WAIT: Duration = Duration::from_millis(400);

type Events = Receiver<notify::Result<Event>>;

/// A running watcher. Dropping it stops watching and ends the event thread.
pub struct Watch {
    _watcher: Arc<Mutex<RecommendedWatcher>>,
    pub locations: usize,
    /// The system ran out of watches, so some folders are only covered by rescans.
    limited: Arc<AtomicBool>,
}

pub fn is_running(app: &AppHandle) -> bool {
    lock(&app.state::<AppState>().watch).is_some()
}

pub fn watched_locations(app: &AppHandle) -> Option<usize> {
    lock(&app.state::<AppState>().watch)
        .as_ref()
        .map(|w| w.locations)
}

/// True while the system's watch limit keeps some folders from being watched live.
pub fn is_limited(app: &AppHandle) -> bool {
    lock(&app.state::<AppState>().watch)
        .as_ref()
        .is_some_and(|w| w.limited.load(Ordering::Relaxed))
}

/// Re-plans watches after roots or exclusions changed (only if watching already).
pub fn refresh(app: &AppHandle) {
    if is_running(app) {
        if let Err(e) = restart(app) {
            eprintln!("paperlight: could not restart watcher: {e}");
        }
    }
}

/// (Re)starts watching every enabled root. The folders are looked up on the event thread, so
/// this returns at once however many there are.
pub fn restart(app: &AppHandle) -> AppResult<()> {
    let state = app.state::<AppState>();
    let mut slot = lock(&state.watch);
    slot.take(); // stops the previous watcher

    let (root_list, patterns, formats) = {
        let conn = state.db.reader();
        (
            roots::list_roots(&conn)?,
            roots::list_exclusions(&conn)?,
            Formats::load(&conn)?,
        )
    };
    let scope = Arc::new(Scope::new(root_list, Exclusions::new(&patterns), formats));
    let locations = scope.online_roots().count();
    let (watcher, rx) = listen(&scope)?;
    let watches = Watches::new(&watcher, scope);
    let limited = Arc::new(AtomicBool::new(false));

    let thread_app = app.clone();
    let thread_limited = Arc::clone(&limited);
    std::thread::Builder::new()
        .name("paperlight-watch".into())
        .spawn(move || run(thread_app, rx, watches, thread_limited))?;
    *slot = Some(Watch {
        _watcher: watcher,
        locations,
        limited,
    });
    Ok(())
}

/// Creates a watcher that watches nothing yet, and the channel its events arrive on.
fn listen(scope: &Arc<Scope>) -> AppResult<(Arc<Mutex<RecommendedWatcher>>, Events)> {
    let (tx, rx) = mpsc::channel();
    let filter = Arc::clone(scope);
    let handler = move |res: notify::Result<Event>| {
        let keep = match &res {
            Ok(ev) => is_relevant(ev, &filter),
            Err(_) => true, // trigger a background re-sync
        };
        if keep {
            let _ = tx.send(res);
        }
    };
    let watcher = notify::recommended_watcher(handler).map_err(|e| AppError::msg(e.to_string()))?;
    Ok((Arc::new(Mutex::new(watcher)), rx))
}

/// What the event loop does next.
enum Next {
    Event(notify::Result<Event>),
    Rescan,
    Stop,
}

/// Waits for the next event. With a `due` time it also wakes up for that, however many events
/// keep coming; without one it sleeps until something happens.
fn next(rx: &Receiver<notify::Result<Event>>, due: Option<Instant>) -> Next {
    let Some(due) = due else {
        return rx.recv().map_or(Next::Stop, Next::Event);
    };
    let left = due.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Next::Rescan;
    }
    match rx.recv_timeout(left) {
        Ok(event) => Next::Event(event),
        Err(RecvTimeoutError::Timeout) => Next::Rescan,
        Err(RecvTimeoutError::Disconnected) => Next::Stop,
    }
}

/// The event loop: batch, adjust watches, apply, notify the UI.
fn run(app: AppHandle, rx: Events, mut watches: Watches, limited: Arc<AtomicBool>) {
    priority::enter_background();
    let state = app.state::<AppState>();
    let scope = Arc::clone(&watches.scope);
    let applier = Applier {
        db: &state.db,
        scope: &scope,
    };

    let mut full = !watches.watch_all();
    if full {
        // A watcher this one replaced may still have held its watches: ask once more.
        std::thread::sleep(RELEASE_WAIT);
        full = !watches.watch_all();
    }
    // Tells the interface whether folders are watched, and whether that covers all of them.
    let report = |full: bool| {
        limited.store(full, Ordering::Relaxed);
        let _ = app.emit("watch-changed", ());
    };
    report(full);

    // When to rescan next, if at all, and the soonest a rescan may start.
    let mut due = full.then(|| Instant::now() + RESCAN_GAP);
    let mut earliest = Instant::now();
    loop {
        let first = match next(&rx, due) {
            Next::Event(first) => first,
            Next::Rescan => {
                if watches.stopped() {
                    return;
                }
                // Watches may be free again, and folders may have appeared unseen.
                full = !watches.watch_all();
                report(full);
                let started = spawn_scan(app.clone(), ScanMode::Background);
                earliest = Instant::now() + if started { RESCAN_GAP } else { RESCAN_RETRY };
                due = (full || !started).then_some(earliest);
                continue;
            }
            Next::Stop => return, // the watcher was dropped, and its sender with it
        };
        let mut batch = vec![first];
        let started = Instant::now();
        while started.elapsed() < MAX_BATCH {
            match rx.recv_timeout(QUIET) {
                Ok(ev) => batch.push(ev),
                Err(_) => break,
            }
        }

        // Events were lost (queue overflow, an error) or can't arrive (watch limit).
        let mut missed = false;
        let events: Vec<Event> = batch
            .into_iter()
            .filter_map(|res| {
                missed |= res.as_ref().map_or(true, Event::need_rescan);
                res.ok()
            })
            .collect();
        let ops = to_ops(events);

        if !watches.follow(&ops) && !full {
            full = true;
            missed = true;
            report(full);
        }
        match applier.apply(ops) {
            Ok(applied) if applied.changed() => {
                let _ = app.emit("index-changed", &applied);
                crate::content::wake(&app);
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("paperlight: failed to apply file changes: {e}");
                missed = true;
            }
        }
        if missed {
            due = Some(earliest);
        }
    }
}
