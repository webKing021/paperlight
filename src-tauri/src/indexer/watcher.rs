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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use jwalk::Parallelism;
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Transaction;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use super::filters::{is_other_file, Exclusions, Formats};
use super::scanner::{to_record, walk_wanted, ScanMode};
use super::{priority, spawn_scan};
use crate::db::files::{self, FileRecord, Indexed};
use crate::db::roots::{self, Root};
use crate::db::{now_ms, Db};
use crate::error::{AppError, AppResult};
use crate::state::{lock, AppState};

const QUIET: Duration = Duration::from_millis(300);
const MAX_BATCH: Duration = Duration::from_secs(2);
/// How deep the watch planner may split folders into separate watches.
const PLAN_MAX_DEPTH: usize = 4;
/// Drive roots are always split this many levels deep (`C:\` → `C:\Users` → `C:\Users\me`),
/// because excluded folders such as `AppData` sit a few levels down.
const DRIVE_SPLIT_DEPTH: usize = 2;
/// Linux: plan one watch per folder instead of recursive ones (see the top of this file).
const PER_FOLDER: bool = cfg!(target_os = "linux");
/// How often everything is rescanned while some folders can't be watched, and the least time
/// between two rescans the watcher starts. The interface names this number too (StatusBar.tsx,
/// SettingsView.tsx).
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

// ---------------------------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------------------------
// Which folders are watched
// ---------------------------------------------------------------------------------------------

/// The folders being watched, kept in step with the folders on disk. Every folder above a
/// watched one, up to its location, is watched too.
struct Watches {
    /// Weak, so that dropping `Watch` stops everything, planning included.
    watcher: Weak<Mutex<RecommendedWatcher>>,
    scope: Arc<Scope>,
    watched: HashMap<PathBuf, RecursiveMode>,
}

impl Watches {
    fn new(watcher: &Arc<Mutex<RecommendedWatcher>>, scope: Arc<Scope>) -> Self {
        Self {
            watcher: Arc::downgrade(watcher),
            scope,
            watched: HashMap::new(),
        }
    }

    fn stopped(&self) -> bool {
        self.watcher.strong_count() == 0
    }

    /// Watches everything wanted in every location. Like the other methods here it returns
    /// false once no more folders can be watched: the system has no watches left, or the
    /// watcher was stopped.
    fn watch_all(&mut self) -> bool {
        let scope = Arc::clone(&self.scope);
        let done = scope
            .online_roots()
            .all(|root| self.watch_tree(Path::new(&root.path), &root.path, 0));
        done
    }

    /// Brings the watches up to date after changes on disk.
    fn follow(&mut self, ops: &[Op]) -> bool {
        let mut left = HashSet::new();
        let mut came = BTreeSet::new(); // sorted: a folder comes before the folders inside it
        for op in ops {
            match op {
                Op::Rename(from, to) => {
                    left.insert(from.as_path());
                    came.insert(to.as_path());
                }
                Op::Remove(path) => {
                    left.insert(path.as_path());
                }
                Op::Appeared(path) => {
                    came.insert(path.as_path());
                }
                Op::Changed(_) => {}
            }
        }
        left.retain(|path| self.watched.contains_key(*path));
        if !left.is_empty() {
            self.forget(&left);
        }
        let scope = Arc::clone(&self.scope);
        for dir in came {
            if self.is_unwatched_folder(dir) {
                if let Some(root) = scope.root_of(&dir.to_string_lossy()) {
                    if !self.watch_tree(dir, &root.path, 0) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Stops watching folders that moved away or were deleted, with everything inside them.
    /// A watch left behind would report changes under the old path.
    fn forget(&mut self, left: &HashSet<&Path>) {
        let Some(watcher) = self.watcher.upgrade() else {
            return;
        };
        let mut watcher = lock(&watcher);
        self.watched.retain(|dir, _| {
            let stays = !dir.ancestors().any(|above| left.contains(above));
            if !stays {
                // Fails if the system already dropped it, which is just as good.
                let _ = watcher.unwatch(dir);
            }
            stays
        });
    }

    /// True for a wanted folder that no watch covers yet.
    fn is_unwatched_folder(&self, path: &Path) -> bool {
        let above = path.parent().and_then(|p| self.watched.get(p));
        above == Some(&RecursiveMode::NonRecursive)
            && !self.watched.contains_key(path)
            && fs::symlink_metadata(path).is_ok_and(|md| md.is_dir())
            && !self.scope.excluded(path)
            && !self.scope.is_excluded_dir(path)
    }

    /// Watches `dir` and the wanted folders inside it, never an excluded one.
    fn watch_tree(&mut self, dir: &Path, location: &str, depth: usize) -> bool {
        // Watch first and look inside second, so no folder can slip in between.
        if PER_FOLDER && !self.watch(dir, RecursiveMode::NonRecursive) {
            return false;
        }
        let (wanted, has_excluded) = self.subfolders(dir, location);
        if !PER_FOLDER {
            let on_drive = Path::new(location).parent().is_none();
            let split =
                has_excluded && depth < PLAN_MAX_DEPTH || on_drive && depth < DRIVE_SPLIT_DEPTH;
            if !split {
                return self.watch(dir, RecursiveMode::Recursive);
            }
            if !self.watch(dir, RecursiveMode::NonRecursive) {
                return false;
            }
        }
        wanted
            .iter()
            .all(|child| self.watch_tree(child, location, depth + 1))
    }

    fn watch(&mut self, dir: &Path, mode: RecursiveMode) -> bool {
        // On Linux asking again is harmless and repairs a watch whose folder was replaced
        // unseen. On Windows it would leave the old watch running next to the new one.
        if !PER_FOLDER && self.watched.contains_key(dir) {
            return true;
        }
        let Some(watcher) = self.watcher.upgrade() else {
            return false;
        };
        let result = lock(&watcher).watch(dir, mode);
        match result {
            Ok(()) => {
                self.watched.insert(dir.to_path_buf(), mode);
                true
            }
            // Any other failure concerns this folder only (gone again, access denied).
            Err(e) => !matches!(e.kind, notify::ErrorKind::MaxFilesWatch),
        }
    }

    /// The wanted folders directly inside `dir`, and whether it holds excluded ones too.
    fn subfolders(&self, dir: &Path, location: &str) -> (Vec<PathBuf>, bool) {
        let mut wanted = Vec::new();
        let mut has_excluded = false;
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            // Symbolic links count as neither: they are never followed.
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            if self.scope.ex.is_excluded_dir_in(
                location,
                &path.to_string_lossy(),
                &name.to_string_lossy(),
            ) {
                has_excluded = true;
            } else {
                wanted.push(path);
            }
        }
        (wanted, has_excluded)
    }
}

// ---------------------------------------------------------------------------------------------
// Filtering and applying events
// ---------------------------------------------------------------------------------------------

/// Cheap first-pass filter, run on notify's thread for every raw event.
fn is_relevant(ev: &Event, scope: &Scope) -> bool {
    if ev.need_rescan() {
        return true; // events were lost; it carries no path
    }
    if matches!(ev.kind, EventKind::Access(_) | EventKind::Other) {
        return false;
    }
    let rename = matches!(ev.kind, EventKind::Modify(ModifyKind::Name(_)));
    ev.paths.iter().any(|p| {
        if scope.excluded(p) {
            return false;
        }
        // Folders can have such names too ("site.old"). Windows doesn't say what was created or
        // removed, and what was removed can't be looked at any more.
        let folder = match ev.kind {
            EventKind::Create(CreateKind::Folder)
            | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any) => true,
            EventKind::Create(CreateKind::Any) => p.is_dir(),
            _ => false,
        };
        // Renames are kept whole: "draft.tmp" → "Report.docx" matters.
        rename
            || folder
            || !p
                .file_name()
                .is_some_and(|n| is_other_file(&n.to_string_lossy()))
    })
}

#[derive(Debug, PartialEq)]
pub enum Op {
    /// Created, or moved in from somewhere that isn't watched.
    Appeared(PathBuf),
    Changed(PathBuf),
    Remove(PathBuf),
    Rename(PathBuf, PathBuf),
}

/// Flattens raw events into operations, pairing separate rename-from / rename-to events. On
/// Linux both carry the same tracker; Windows has none and reports the two in a row.
fn to_ops(events: Vec<Event>) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut pending: Option<(Option<usize>, PathBuf)> = None;
    for ev in events {
        let tracker = ev.tracker();
        let mut paths = ev.paths.into_iter();
        match ev.kind {
            // Linux: a watched folder says it was moved, after the folder above said the same
            // and where to. Taking it for a removal would lose what has just been moved.
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
                if cfg!(target_os = "linux") && tracker.is_none() => {}
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                if let Some(from) = paths.next() {
                    if let Some((_, unpaired)) = pending.replace((tracker, from)) {
                        ops.push(Op::Remove(unpaired));
                    }
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                if let Some(to) = paths.next() {
                    ops.push(match pending.take_if(|(t, _)| *t == tracker) {
                        Some((_, from)) => Op::Rename(from, to),
                        None => Op::Appeared(to),
                    });
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                if let (Some(from), Some(to)) = (paths.next(), paths.next()) {
                    let rename = Op::Rename(from, to);
                    // Linux sends this after the pair above, as a summary.
                    if ops.last() != Some(&rename) {
                        ops.push(rename);
                    }
                }
            }
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)) => {
                ops.extend(paths.map(Op::Appeared));
            }
            EventKind::Modify(_) => ops.extend(paths.map(Op::Changed)),
            EventKind::Remove(_) => ops.extend(paths.map(Op::Remove)),
            _ => {}
        }
    }
    if let Some((_, from)) = pending {
        ops.push(Op::Remove(from)); // moved somewhere we don't watch (e.g. the Recycle Bin)
    }
    ops
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
}

impl Applied {
    pub fn changed(&self) -> bool {
        self.added + self.updated + self.removed > 0
    }
}

/// The enabled roots plus the exclusion rules: decides whether a path belongs in the index.
pub struct Scope {
    roots: Vec<Root>,
    ex: Arc<Exclusions>,
    formats: Formats,
}

impl Scope {
    pub fn new(roots: Vec<Root>, ex: Exclusions, formats: Formats) -> Self {
        Self {
            roots: roots.into_iter().filter(|r| r.enabled).collect(),
            ex: Arc::new(ex),
            formats,
        }
    }

    /// The roots that can be read right now (an unplugged drive can't).
    fn online_roots(&self) -> impl Iterator<Item = &Root> {
        self.roots.iter().filter(|r| Path::new(&r.path).is_dir())
    }

    /// The deepest enabled root containing `path`.
    fn root_of(&self, path: &str) -> Option<&Root> {
        self.roots
            .iter()
            .filter(|r| roots::is_within(path, &r.path))
            .max_by_key(|r| r.path.len())
    }

    fn root_id(&self, path: &str) -> Option<i64> {
        self.root_of(path).map(|r| r.id)
    }

    /// Outside every root, or inside an excluded folder below its root.
    pub fn excluded(&self, path: &Path) -> bool {
        match self.root_of(&path.to_string_lossy()) {
            Some(root) => self.ex.is_excluded_below(&root.path, path),
            None => true,
        }
    }

    fn is_excluded_dir(&self, path: &Path) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let path = path.to_string_lossy();
        // Outside every location nothing is indexed anyway; "" then matches no path rule.
        let location = self.root_of(&path).map_or("", |r| r.path.as_str());
        self.ex.is_excluded_dir_in(location, &path, &name)
    }
}

pub struct Applier<'a> {
    pub db: &'a Db,
    pub scope: &'a Scope,
}

/// Work collected while applying one batch of events.
#[derive(Default)]
struct Batch {
    /// Rows that disappeared, by id. Deleted at the end unless something claims them.
    gone: HashMap<i64, Indexed>,
    /// Documents that are new to the index, keyed by lower-case path. Resolved at the end so a
    /// move is recognised whatever order Windows reported "added" and "removed" in.
    fresh: HashMap<String, (i64, FileRecord)>,
    out: Applied,
}

impl Batch {
    fn lose(&mut self, rows: impl IntoIterator<Item = Indexed>) {
        self.gone.extend(rows.into_iter().map(|row| (row.id, row)));
    }
}

/// What a document keeps when it moves to another folder.
fn move_key(name: &str, size: i64) -> (String, i64) {
    (name.to_lowercase(), size)
}

impl Applier<'_> {
    pub fn apply(&self, ops: Vec<Op>) -> AppResult<Applied> {
        if ops.is_empty() {
            return Ok(Applied::default());
        }
        let mut conn = self.db.writer();
        let tx = conn.transaction()?;
        let mut b = Batch::default();
        for op in ops {
            match op {
                Op::Rename(from, to) => self.rename(&tx, &from, &to, &mut b)?,
                Op::Remove(path) => self.remove(&tx, &path, &mut b)?,
                Op::Appeared(path) => self.upsert(&tx, &path, &mut b)?,
                // A folder "changes" with everything inside it, which is reported by itself.
                Op::Changed(path) if path.is_dir() => {}
                Op::Changed(path) => self.upsert(&tx, &path, &mut b)?,
            }
        }

        // Same name and size as something that disappeared in this batch: it was moved.
        let mut moved: HashMap<(String, i64), Vec<i64>> = HashMap::new();
        for row in b.gone.values() {
            moved
                .entry(move_key(&row.name, row.size))
                .or_default()
                .push(row.id);
        }
        let now = now_ms();
        for (root_id, record) in b.fresh.into_values() {
            let claimed = moved
                .get_mut(&move_key(&record.name, record.size))
                .and_then(Vec::pop);
            match claimed {
                Some(id) => {
                    b.gone.remove(&id);
                    files::update_batch(&tx, now, &[(id, record)])?;
                    b.out.updated += 1;
                }
                None => {
                    files::insert_batch(&tx, root_id, now, &[record])?;
                    b.out.added += 1;
                }
            }
        }
        let ids: Vec<i64> = b.gone.into_keys().collect();
        b.out.removed += files::delete_ids(&tx, &ids)? as u64;
        tx.commit()?;
        Ok(b.out)
    }

    fn rename(&self, tx: &Transaction, from: &Path, to: &Path, b: &mut Batch) -> AppResult<()> {
        let from_s = from.to_string_lossy();
        let to_s = to.to_string_lossy();
        b.fresh.retain(|p, _| !roots::is_within(p, &from_s)); // it is at `to` now
        if let Some(row) = files::find_by_path(tx, &from_s)? {
            // A document was renamed. Same row, if it is still a document we track. If it
            // replaced another one, that row stays instead: it is how programs save safely.
            let record = (!self.scope.excluded(to))
                .then(|| read_record(to, &self.scope.formats))
                .flatten();
            let replaced = files::find_by_path(tx, &to_s)?.is_some_and(|other| other.id != row.id);
            match record {
                Some(record) if !replaced => {
                    b.gone.remove(&row.id);
                    files::update_batch(tx, now_ms(), &[(row.id, record)])?;
                    b.out.updated += 1;
                    return Ok(());
                }
                _ => b.lose([row]), // e.g. Office renaming the original to ~WRL0002.tmp
            }
        } else {
            let inside = files::files_under(tx, &from_s)?;
            if self.scope.excluded(to) || self.scope.is_excluded_dir(to) {
                b.lose(inside);
            } else if !inside.is_empty() {
                // A folder was renamed or moved. Whatever the index still has at the new place
                // was deleted before (unless only the case of the name changed).
                let moving: HashSet<i64> = inside.iter().map(|row| row.id).collect();
                let mut stale = files::files_under(tx, &to_s)?;
                stale.retain(|row| !moving.contains(&row.id));
                let stale: Vec<i64> = stale.iter().map(|row| row.id).collect();
                b.out.removed += files::delete_ids(tx, &stale)? as u64;
                b.gone
                    .retain(|id, _| !moving.contains(id) && !stale.contains(id));
                b.out.updated += files::move_prefix(tx, &from_s, &to_s)? as u64;
            }
        }
        // Read what is there now: it may have just become a document ("draft.tmp" → "x.docx"),
        // been moved in, or hold documents the index has not seen yet.
        self.upsert(tx, to, b)
    }

    fn remove(&self, tx: &Transaction, path: &Path, b: &mut Batch) -> AppResult<()> {
        let path_s = path.to_string_lossy();
        b.fresh.retain(|p, _| !roots::is_within(p, &path_s)); // created and deleted again
        match files::find_by_path(tx, &path_s)? {
            Some(row) => b.lose([row]),
            None => b.lose(files::files_under(tx, &path_s)?),
        }
        Ok(())
    }

    fn upsert(&self, tx: &Transaction, path: &Path, b: &mut Batch) -> AppResult<()> {
        if self.scope.excluded(path) {
            return Ok(());
        }
        let Ok(md) = fs::symlink_metadata(path) else {
            // Already gone again (short-lived file).
            return self.remove(tx, path, b);
        };
        if md.is_dir() {
            if self.scope.is_excluded_dir(path) {
                return Ok(());
            }
            for record in self.walk(path) {
                self.place(tx, record, b)?;
            }
            return Ok(());
        }
        if !md.is_file() {
            return Ok(());
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(record) = to_record(path, name, &self.scope.formats, || Some(md)) {
            self.place(tx, record, b)?;
        }
        Ok(())
    }

    /// A document seen on disk: refresh its row, or remember it as new for the end of the batch.
    fn place(&self, tx: &Transaction, record: FileRecord, b: &mut Batch) -> AppResult<()> {
        let Some(root_id) = self.scope.root_id(&record.path) else {
            return Ok(());
        };
        if let Some(row) = files::find_by_path(tx, &record.path)? {
            b.gone.remove(&row.id); // "removed" earlier in this batch, but it is back
            if row.size != record.size
                || row.modified_at != record.modified_at
                || row.name != record.name
            {
                files::update_batch(tx, now_ms(), &[(row.id, record)])?;
                b.out.updated += 1;
            }
            return Ok(());
        }
        b.fresh
            .insert(record.path.to_lowercase(), (root_id, record));
        Ok(())
    }

    /// Documents inside a folder that appeared (moved or copied in).
    fn walk(&self, dir: &Path) -> Vec<FileRecord> {
        let mut found = Vec::new();
        let Some(root) = self.scope.root_of(&dir.to_string_lossy()) else {
            return found;
        };
        let exclusions = Arc::clone(&self.scope.ex);
        for entry in walk_wanted(dir, &root.path, exclusions, Parallelism::Serial)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                found.extend(to_record(&entry.path(), name, &self.scope.formats, || {
                    entry.metadata().ok()
                }));
            }
        }
        found
    }
}

fn read_record(path: &Path, formats: &Formats) -> Option<FileRecord> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    to_record(path, name, formats, || fs::metadata(path).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::scanner;
    use notify::event::RemoveKind;
    use std::sync::atomic::AtomicBool;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        db: Db,
        scope: Arc<Scope>,
    }

    #[test]
    fn rescans_on_time_only_when_asked_to() {
        let (tx, rx) = mpsc::channel();
        let soon = || Some(Instant::now() + Duration::from_millis(30));
        assert!(matches!(next(&rx, soon()), Next::Rescan));
        tx.send(Ok(Event::default())).unwrap();
        assert!(matches!(next(&rx, None), Next::Event(_)));
        // A busy folder must not put the rescan off for ever.
        tx.send(Ok(Event::default())).unwrap();
        assert!(matches!(next(&rx, Some(Instant::now())), Next::Rescan));
        assert!(matches!(next(&rx, soon()), Next::Event(_)));
        drop(tx);
        assert!(matches!(next(&rx, None), Next::Stop));
        assert!(matches!(next(&rx, soon()), Next::Stop));
    }

    /// Collects events while `act` runs and shortly after, as the event loop would get them.
    #[cfg(target_os = "linux")]
    fn events_of(rx: &Events, act: impl FnOnce()) -> Vec<Event> {
        act();
        let mut events = Vec::new();
        while let Ok(event) = rx.recv_timeout(QUIET) {
            events.push(event.unwrap());
        }
        events
    }

    /// Skipped folders deep inside a project must not use up watches, and folders that appear,
    /// move, leave or come back are followed, with real events from the system.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_watches_only_wanted_folders() {
        let f = Fixture::new();
        let root = f.root.clone();
        let app = root.join("Work/app");
        fs::create_dir_all(app.join("docs")).unwrap();
        fs::create_dir_all(app.join("node_modules/lib/deep")).unwrap();
        let (_watcher, rx, mut watches) = f.watch();
        assert!(watches.watch_all());
        let folders = |watches: &Watches| {
            let mut dirs: Vec<_> = watches.watched.keys().cloned().collect();
            dirs.sort();
            dirs
        };
        let work = root.join("Work");
        assert_eq!(
            folders(&watches),
            [root.clone(), work.clone(), app.clone(), app.join("docs")]
        );

        let mut step = |act: &dyn Fn()| {
            let ops = to_ops(events_of(&rx, act));
            assert!(watches.follow(&ops));
            let applied = f.apply_ops(ops);
            (applied, folders(&watches))
        };
        let report = work.join("Report.pdf");
        let id = f.id_of(&report).unwrap();

        // A new folder, filled before it can be watched, with a skipped one inside.
        let new = root.join("New");
        step(&|| {
            fs::create_dir_all(new.join("a/b")).unwrap();
            fs::create_dir_all(new.join("node_modules/x")).unwrap();
            fs::write(new.join("a/b/One.pdf"), b"1").unwrap();
            fs::write(new.join("node_modules/x/No.pdf"), b"no").unwrap();
        });
        assert!(f.id_of(&new.join("a/b/One.pdf")).is_some());
        assert_eq!(f.count(), 3);

        // A folder moved into another new one keeps its rows, and is watched at its new place.
        let moved = root.join("Archive/Work");
        let (_, dirs) = step(&|| {
            fs::create_dir(root.join("Archive")).unwrap();
            fs::rename(&work, &moved).unwrap();
        });
        assert_eq!(f.id_of(&moved.join("Report.pdf")), Some(id));
        assert!(dirs.contains(&moved.join("app/docs")) && !dirs.contains(&work));
        step(&|| fs::write(moved.join("app/docs/Two.pdf"), b"2").unwrap());
        assert!(f.id_of(&moved.join("app/docs/Two.pdf")).is_some());

        // Deleted and made again under the same name.
        step(&|| {
            fs::remove_dir_all(&new).unwrap();
            fs::create_dir(&new).unwrap();
        });
        step(&|| fs::write(new.join("Three.pdf"), b"3").unwrap());
        assert!(f.id_of(&new.join("Three.pdf")).is_some());

        // Only the case of a folder's name changes: the same folder with the same documents.
        step(&|| fs::rename(root.join("Archive"), root.join("archive")).unwrap());
        let moved = root.join("archive/Work");
        assert_eq!(f.id_of(&moved.join("Report.pdf")), Some(id));

        // A folder named like a file is a folder all the same.
        let dotted = root.join("site.old");
        step(&|| fs::create_dir(&dotted).unwrap());
        step(&|| fs::write(dotted.join("Four.pdf"), b"4").unwrap());
        assert!(f.id_of(&dotted.join("Four.pdf")).is_some());

        // Moved out of the location: no rows and no watches stay behind.
        let outside = tempfile::tempdir().unwrap();
        let (_, dirs) = step(&|| fs::rename(&moved, outside.path().join("Work")).unwrap());
        assert_eq!(f.id_of(&moved.join("Report.pdf")), None);
        assert_eq!(dirs, [root.clone(), new, root.join("archive"), dotted]);
    }

    /// Changes the system's real limit, so it only runs when asked (CI does):
    /// `cargo test notices_the_watch_limit -- --ignored` (needs sudo without a password)
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn notices_the_watch_limit() {
        const LIMIT: &str = "/proc/sys/fs/inotify/max_user_watches";
        fn set(limit: &str) {
            let ok = std::process::Command::new("sudo")
                .args(["-n", "sysctl", "-q", "-w"])
                .arg(format!("fs.inotify.max_user_watches={limit}"))
                .status()
                .unwrap();
            assert!(ok.success());
        }
        /// Puts the limit back even when an assertion fails.
        struct Restore(String);
        impl Drop for Restore {
            fn drop(&mut self) {
                set(&self.0);
            }
        }
        let restore = Restore(fs::read_to_string(LIMIT).unwrap().trim().to_string());

        let f = Fixture::new();
        for i in 0..200 {
            fs::create_dir_all(f.root.join(format!("Folder {i}"))).unwrap();
        }
        let (watcher, rx, mut watches) = f.watch();
        assert!(watches.watch_all());
        assert_eq!(watches.watched.len(), 202);
        drop((watcher, rx));
        std::thread::sleep(RELEASE_WAIT);
        assert!(!watches.watch_all(), "a stopped watcher must not go on");

        // Too few from the start, then enough: it recovers without a restart.
        set("100");
        let (_watcher, rx, mut watches) = f.watch();
        assert!(!watches.watch_all());
        set("250");
        assert!(watches.watch_all());

        // A new folder tree goes over the limit while Paperlight is running.
        let tree = f.root.join("tree");
        let ops = to_ops(events_of(&rx, || {
            for i in 0..100 {
                fs::create_dir_all(tree.join(format!("Sub {i}"))).unwrap();
            }
        }));
        assert!(
            !watches.follow(&ops),
            "going over the limit was not noticed"
        );
        drop(restore);
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("docs");
            fs::create_dir_all(root.join("Work")).unwrap();
            fs::write(root.join("Work").join("Report.pdf"), b"v1").unwrap();
            fs::write(root.join("Budget.xlsx"), b"numbers").unwrap();
            let db = Db::open(&tmp.path().join("w.db")).unwrap();
            {
                let mut conn = db.writer();
                roots::add_root(&mut conn, &root.to_string_lossy()).unwrap();
                roots::add_exclusion(&conn, "node_modules").unwrap();
            }
            scanner::scan(&db, &AtomicBool::new(false), ScanMode::Foreground, |_| {}).unwrap();
            let scope = Arc::new(Scope::new(
                roots::list_roots(&db.reader()).unwrap(),
                Exclusions::new(&["node_modules"]),
                Formats::default(),
            ));
            Self {
                _tmp: tmp,
                root,
                db,
                scope,
            }
        }

        fn apply(&self, events: Vec<Event>) -> Applied {
            self.apply_ops(to_ops(events))
        }

        fn apply_ops(&self, ops: Vec<Op>) -> Applied {
            Applier {
                db: &self.db,
                scope: &self.scope,
            }
            .apply(ops)
            .unwrap()
        }

        /// A real watcher for this fixture. Keep the first value: dropping it stops watching.
        fn watch(&self) -> (Arc<Mutex<RecommendedWatcher>>, Events, Watches) {
            let (watcher, rx) = listen(&self.scope).unwrap();
            let watches = Watches::new(&watcher, Arc::clone(&self.scope));
            (watcher, rx, watches)
        }

        fn id_of(&self, path: &Path) -> Option<i64> {
            files::find_by_path(&self.db.reader(), &path.to_string_lossy())
                .unwrap()
                .map(|r| r.id)
        }

        fn count(&self) -> i64 {
            files::stats(&self.db.reader()).unwrap().total
        }
    }

    fn ev(kind: EventKind, path: &Path) -> Event {
        Event::new(kind).add_path(path.to_path_buf())
    }
    fn created(p: &Path) -> Event {
        ev(EventKind::Create(notify::event::CreateKind::Any), p)
    }
    fn removed(p: &Path) -> Event {
        ev(EventKind::Remove(RemoveKind::Any), p)
    }
    fn modified(p: &Path) -> Event {
        ev(EventKind::Modify(ModifyKind::Any), p)
    }
    /// Half of a rename the way this system reports it: only Linux says which halves belong
    /// together.
    fn renamed(mode: RenameMode, p: &Path) -> Event {
        let event = ev(EventKind::Modify(ModifyKind::Name(mode)), p);
        if cfg!(target_os = "linux") {
            event.set_tracker(1)
        } else {
            event
        }
    }
    fn rename_from(p: &Path) -> Event {
        renamed(RenameMode::From, p)
    }
    fn rename_to(p: &Path) -> Event {
        renamed(RenameMode::To, p)
    }

    #[test]
    fn new_modified_and_deleted_documents() {
        let f = Fixture::new();
        let new = f.root.join("Notes.docx");
        fs::write(&new, b"hello").unwrap();
        assert_eq!(f.apply(vec![created(&new)]).added, 1);

        fs::write(&new, b"hello, longer now").unwrap();
        assert_eq!(f.apply(vec![modified(&new)]).updated, 1);

        fs::remove_file(&new).unwrap();
        assert_eq!(f.apply(vec![removed(&new)]).removed, 1);
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn rename_keeps_the_same_row() {
        let f = Fixture::new();
        let old = f.root.join("Budget.xlsx");
        let id = f.id_of(&old).unwrap();
        let new = f.root.join("Budget 2026.xlsx");
        fs::rename(&old, &new).unwrap();
        f.apply(vec![rename_from(&old), rename_to(&new)]);
        assert_eq!(f.id_of(&new), Some(id));
        assert_eq!(f.id_of(&old), None);
    }

    #[test]
    fn office_safe_save_keeps_the_same_row() {
        let f = Fixture::new();
        let doc = f.root.join("Work").join("Report.pdf");
        let id = f.id_of(&doc).unwrap();
        let backup = f.root.join("Work").join("~WRL0002.tmp");
        let temp = f.root.join("Work").join("~WRL0001.tmp");
        // original → backup name, new content written to temp, temp → original name
        fs::rename(&doc, &backup).unwrap();
        fs::write(&temp, b"v2 with more text").unwrap();
        fs::rename(&temp, &doc).unwrap();
        fs::remove_file(&backup).unwrap();
        let applied = f.apply(vec![
            rename_from(&doc),
            rename_to(&backup),
            created(&temp),
            rename_from(&temp),
            rename_to(&doc),
            removed(&backup),
        ]);
        assert_eq!(f.id_of(&doc), Some(id));
        assert_eq!(applied.removed, 0);
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn move_to_another_folder_keeps_the_same_row() {
        let f = Fixture::new();
        let old = f.root.join("Budget.xlsx");
        let id = f.id_of(&old).unwrap();
        let new = f.root.join("Work").join("Budget.xlsx");
        fs::rename(&old, &new).unwrap();
        // Moves across folders arrive as remove + create.
        f.apply(vec![removed(&old), created(&new)]);
        assert_eq!(f.id_of(&new), Some(id));
    }

    #[test]
    fn move_into_new_folder_keeps_the_same_row_in_any_event_order() {
        let f = Fixture::new();
        let old = f.root.join("Budget.xlsx");
        let id = f.id_of(&old).unwrap();
        let dir = f.root.join("Moved Here");
        fs::create_dir(&dir).unwrap();
        let new = dir.join("Budget.xlsx");
        fs::rename(&old, &new).unwrap();
        // Windows reported the new folder first, then the removal, then the file.
        let applied = f.apply(vec![created(&dir), removed(&old), created(&new)]);
        assert_eq!(f.id_of(&new), Some(id));
        assert_eq!((applied.added, applied.removed), (0, 0));
    }

    #[test]
    fn folder_rename_moves_everything_inside() {
        let f = Fixture::new();
        let report = f.root.join("Work").join("Report.pdf");
        let id = f.id_of(&report).unwrap();
        let new_dir = f.root.join("Office");
        fs::rename(f.root.join("Work"), &new_dir).unwrap();
        f.apply(vec![rename_from(&f.root.join("Work")), rename_to(&new_dir)]);
        assert_eq!(f.id_of(&new_dir.join("Report.pdf")), Some(id));
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn a_move_reported_twice_keeps_the_same_row() {
        let f = Fixture::new();
        let work = f.root.join("Work");
        let id = f.id_of(&work.join("Report.pdf")).unwrap();
        let outer = f.root.join("New");
        fs::create_dir(&outer).unwrap();
        fs::rename(&work, outer.join("Work")).unwrap();
        // Linux reports a moved folder once from the folder above and once from itself.
        f.apply(vec![
            created(&outer),
            rename_from(&work),
            rename_from(&work),
            removed(&work),
        ]);
        assert_eq!(f.id_of(&outer.join("Work").join("Report.pdf")), Some(id));
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn replacing_an_indexed_document_keeps_its_row() {
        let f = Fixture::new();
        let budget = f.root.join("Budget.xlsx");
        let id = f.id_of(&budget).unwrap();
        // Saved to a second file first, which is then renamed over the original.
        let copy = f.root.join("Budget new.xlsx");
        fs::write(&copy, b"more numbers").unwrap();
        f.apply(vec![created(&copy)]);
        fs::rename(&copy, &budget).unwrap();
        f.apply(vec![rename_from(&copy), rename_to(&budget)]);
        assert_eq!(f.id_of(&budget), Some(id));
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn folder_renamed_to_a_deleted_ones_name_is_indexed() {
        let f = Fixture::new();
        let (work, next) = (f.root.join("Work"), f.root.join("Next"));
        fs::create_dir(&next).unwrap();
        fs::write(next.join("Report.pdf"), b"another one").unwrap();
        f.apply(vec![created(&next)]);
        let id = f.id_of(&next.join("Report.pdf")).unwrap();
        fs::remove_dir_all(&work).unwrap();
        fs::rename(&next, &work).unwrap();
        f.apply(vec![removed(&work), rename_from(&next), rename_to(&work)]);
        assert_eq!(f.id_of(&work.join("Report.pdf")), Some(id));
        assert_eq!(f.count(), 2);
    }

    #[test]
    fn renames_are_paired_by_their_tracker() {
        let event = |mode, path: &str, tracker| {
            ev(EventKind::Modify(ModifyKind::Name(mode)), Path::new(path)).set_tracker(tracker)
        };
        let ops = to_ops(vec![
            event(RenameMode::From, "a", 1), // moved out
            event(RenameMode::To, "x", 2),   // something else moved in
            event(RenameMode::From, "b", 3),
            event(RenameMode::To, "c", 3),
            event(RenameMode::Both, "b", 3).add_path("c".into()),
        ]);
        let [a, b, c, x] = ["a", "b", "c", "x"].map(PathBuf::from);
        assert_eq!(ops, [Op::Appeared(x), Op::Remove(a), Op::Rename(b, c)]);
    }

    #[test]
    fn folder_moved_in_is_indexed() {
        let f = Fixture::new();
        let incoming = f.root.join("Incoming");
        fs::create_dir_all(incoming.join("Sub")).unwrap();
        fs::write(incoming.join("a.pdf"), b"a").unwrap();
        fs::write(incoming.join("Sub").join("b.pptx"), b"b").unwrap();
        let applied = f.apply(vec![created(&incoming)]);
        assert_eq!(applied.added, 2);
    }

    #[test]
    fn excluded_and_irrelevant_paths_are_ignored() {
        let f = Fixture::new();
        let nm = f.root.join("node_modules");
        fs::create_dir_all(&nm).unwrap();
        fs::write(nm.join("readme.pdf"), b"x").unwrap();
        assert!(!f
            .apply(vec![created(&nm.join("readme.pdf")), created(&nm)])
            .changed());
        assert!(!is_relevant(&created(&nm.join("readme.pdf")), &f.scope));
        assert!(!is_relevant(&created(&f.root.join("cache.tmp")), &f.scope));
        assert!(is_relevant(&created(&f.root.join("New folder")), &f.scope));
        let dotted = f.root.join("site.old");
        fs::create_dir(&dotted).unwrap();
        assert!(is_relevant(&created(&dotted), &f.scope));
        assert!(is_relevant(&removed(&dotted), &f.scope));
        // "Events were lost" names no path and must still get through.
        let lost = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        assert!(is_relevant(&lost, &f.scope));
    }

    #[test]
    fn deleting_a_folder_removes_its_documents() {
        let f = Fixture::new();
        fs::remove_dir_all(f.root.join("Work")).unwrap();
        let applied = f.apply(vec![removed(&f.root.join("Work"))]);
        assert_eq!(applied.removed, 1);
        assert_eq!(f.count(), 1);
    }

    #[test]
    fn watches_skip_excluded_trees_and_follow_moves() {
        let f = Fixture::new();
        let app = f.root.clone();
        fs::create_dir_all(app.join("node_modules").join("lib")).unwrap();
        fs::create_dir_all(app.join("docs")).unwrap();
        let (watcher, _rx, mut watches) = f.watch();
        assert!(watches.watch_all());
        let whole = if PER_FOLDER {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        };
        let mode = |watches: &Watches, dir: &Path| watches.watched.get(dir).copied();
        assert_eq!(mode(&watches, &app), Some(RecursiveMode::NonRecursive));
        assert_eq!(mode(&watches, &app.join("docs")), Some(whole));
        assert_eq!(mode(&watches, &app.join("node_modules")), None);

        // A folder that merely changed is not watched a second time.
        let before = watches.watched.len();
        assert!(watches.follow(&to_ops(vec![modified(&app.join("docs"))])));
        assert_eq!(watches.watched.len(), before);

        let (from, to) = (app.join("docs"), app.join("papers"));
        fs::rename(&from, &to).unwrap();
        assert!(watches.follow(&to_ops(vec![rename_from(&from), rename_to(&to)])));
        assert_eq!(mode(&watches, &from), None);
        assert_eq!(mode(&watches, &to), Some(whole));

        drop(watcher);
        assert!(watches.stopped());
    }
}
