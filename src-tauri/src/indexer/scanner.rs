//! Full sync: walks every enabled root and reconciles the `files` table with disk.
//!
//! The walk compares each document's size / modified time / name against an in-memory snapshot
//! of the index and writes only the differences, so rescanning an unchanged disk costs almost
//! no database I/O.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jwalk::{Parallelism, WalkDir};
use serde::Serialize;

use super::filters::{is_ignored_file, Exclusions, Formats};
use super::priority;
use crate::db::files::{self, Alike, FileRecord, Known};
use crate::db::roots::{self, Root};
use crate::db::{now_ms, Db};
use crate::error::AppResult;
use crate::paths;

const BATCH_SIZE: usize = 1_000;
/// Setting with the time since when documents count as new, while a scan is still to be completed.
const SINCE_KEY: &str = "scan_since";
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

/// `Foreground` is a scan the user asked for (full speed); `Background` is automatic and runs
/// with low CPU / disk priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Foreground,
    Background,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanProgress {
    pub root: String,
    pub dirs_scanned: u64,
    pub files_found: u64,
    pub current_dir: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanSummary {
    pub files_found: u64,
    pub dirs_scanned: u64,
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub errors: u64,
    pub duration_ms: u64,
    pub cancelled: bool,
}

#[cfg(test)]
impl ScanSummary {
    pub fn changed(&self) -> bool {
        self.added + self.updated + self.removed > 0
    }
}

/// Leaves background mode when the scan ends, however it ends.
struct BackgroundGuard(bool);

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        if self.0 {
            priority::leave_background();
        }
    }
}

/// Syncs all enabled roots. Files not found again are followed to where they were moved while
/// nobody was watching, or else removed, but only where the scan could
/// really look: a cancelled scan, an unplugged drive or an unreadable folder never loses data.
pub fn scan(
    db: &Db,
    cancel: &AtomicBool,
    mode: ScanMode,
    mut on_progress: impl FnMut(&ScanProgress),
) -> AppResult<ScanSummary> {
    let started = Instant::now();
    let background = mode == ScanMode::Background;
    if background {
        priority::enter_background();
    }
    let _guard = BackgroundGuard(background);

    let (root_list, patterns, formats) = {
        let conn = db.reader();
        (
            roots::list_roots(&conn)?,
            roots::list_exclusions(&conn)?,
            Formats::load(&conn)?,
        )
    };
    let exclusions = Arc::new(Exclusions::new(&patterns));
    let pool = priority::walker_pool(background)?;
    let mut summary = ScanSummary::default();
    // What the watcher or a stopped scan found since the last complete one is still new here.
    let since = {
        let conn = db.writer();
        let time = |key| -> AppResult<Option<i64>> {
            Ok(roots::get_setting(&conn, key)?.and_then(|v| v.parse().ok()))
        };
        let since = match time(SINCE_KEY)? {
            Some(since) => since,
            None => time("last_scan_at")?.unwrap_or_else(now_ms),
        };
        roots::set_setting(&conn, SINCE_KEY, &since.to_string())?;
        since
    };
    // Documents moved away from a drive that is offline are only missed when it comes back.
    let mut skipped = false;
    let mut gone = Vec::new();

    for root in root_list.iter().filter(|r| r.enabled) {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        if !roots::is_online(&root.path) {
            skipped = true;
            continue; // drive offline or folder gone: keep its rows until it comes back
        }
        let mut known = files::snapshot(&db.reader(), root.id)?;
        let mut walker = Walker {
            db,
            root,
            exclusions: &exclusions,
            formats: &formats,
            pool: &pool,
            cancel,
            unreadable: HashSet::new(),
        };
        if !walker.run(&mut known, &mut summary, &mut on_progress)? {
            summary.cancelled = true;
            break;
        }
        if !roots::is_online(&root.path) {
            skipped = true;
            continue; // unplugged meanwhile: everything after that only looked deleted
        }
        crate::content::retry_unreachable(&db.writer(), root.id)?;
        // Whatever is left in the snapshot was not found on disk any more.
        known.retain(|path, _| !walker.could_not_look(path));
        gone.extend(known.into_values().map(|k| (k, root)));
    }

    if !summary.cancelled {
        // Only after all locations, because a document may have moved to another one.
        // By now some may be back, like a file that was just being saved.
        gone.retain(|(k, root)| {
            let path = Path::new(&k.path);
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            !is_file(&k.path)
                || !formats.is_enabled(&ext.to_lowercase())
                || exclusions.is_excluded_below(&root.path, path)
        });
        let gone = gone.into_iter().map(|(k, _)| k).collect();
        settle_gone(db, gone, since, &mut summary)?;
        let conn = db.writer();
        summary.removed += files::remove_orphans(&conn)? as u64;
        roots::set_setting(&conn, "last_scan_at", &now_ms().to_string())?;
        if !skipped {
            roots::remove_setting(&conn, SINCE_KEY)?;
        }
        if summary.removed > 0 {
            // Give freed pages back to the OS so the index never grows without bound.
            crate::db::release_free_pages(&conn)?;
        }
    }
    summary.duration_ms = started.elapsed().as_millis() as u64;
    Ok(summary)
}

/// True unless there is certainly no file at `path`.
fn is_file(path: &str) -> bool {
    match std::fs::metadata(path) {
        Ok(md) => md.is_file(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Follows documents that are gone from their place to where they are now; removes the rest.
fn settle_gone(db: &Db, gone: Vec<Known>, since: i64, summary: &mut ScanSummary) -> AppResult<()> {
    if gone.is_empty() {
        return Ok(());
    }
    let mut conn = db.writer();
    let tx = conn.transaction()?;
    let mut left = Vec::with_capacity(gone.len());
    for k in gone {
        // Otherwise the watcher moved it meanwhile.
        if files::is_still_there(&tx, &k)? {
            left.push((files::has_history(&tx, k.id)?, k));
        }
    }
    // Where two could claim the same document, the one that has something to lose comes first.
    left.sort_by_key(|(has_history, k)| (!has_history, k.id));
    let mut left: Vec<Known> = left.into_iter().map(|(_, k)| k).collect();

    for alike in [Alike::NameAndFolder, Alike::Name, Alike::Date] {
        let mut twins: HashMap<(i64, Option<i64>), usize> = HashMap::new();
        for k in &left {
            *twins.entry((k.size, k.modified_at)).or_default() += 1;
        }
        let mut lost = Vec::new();
        for k in left {
            // A new name is only believed when nothing else that is gone could be behind it.
            let sure = alike != Alike::Date || k.size > 0 && twins[&(k.size, k.modified_at)] == 1;
            if sure && files::follow_move(&tx, &k, alike, since)? {
                summary.updated += 1;
                summary.added = summary.added.saturating_sub(1);
            } else {
                lost.push(k);
            }
        }
        left = lost;
    }
    let ids: Vec<i64> = left.iter().map(|k| k.id).collect();
    summary.removed += files::delete_ids(&tx, &ids)? as u64;
    tx.commit()?;
    Ok(())
}

struct Walker<'a> {
    db: &'a Db,
    root: &'a Root,
    exclusions: &'a Arc<Exclusions>,
    formats: &'a Formats,
    pool: &'a Arc<jwalk::rayon::ThreadPool>,
    cancel: &'a AtomicBool,
    /// Lower-case paths of folders and files that are there but could not be read.
    unreadable: HashSet<String>,
}

/// Documents waiting to be written, flushed in batches.
#[derive(Default)]
struct Pending {
    inserts: Vec<FileRecord>,
    updates: Vec<(Known, FileRecord)>,
}

impl Pending {
    fn len(&self) -> usize {
        self.inserts.len() + self.updates.len()
    }
}

impl Walker<'_> {
    /// Walks the root, removing every file it finds from `known`. Returns `false` if cancelled.
    fn run(
        &mut self,
        known: &mut HashMap<String, Known>,
        summary: &mut ScanSummary,
        on_progress: &mut impl FnMut(&ScanProgress),
    ) -> AppResult<bool> {
        let walk = walk_wanted(
            Path::new(&self.root.path),
            &self.root.path,
            Arc::clone(self.exclusions),
            Parallelism::RayonExistingPool {
                pool: Arc::clone(self.pool),
                busy_timeout: None,
            },
        );

        let mut pending = Pending::default();
        let mut last_emit = Instant::now();
        let mut progress = ScanProgress {
            root: self.root.path.clone(),
            dirs_scanned: summary.dirs_scanned,
            files_found: summary.files_found,
            current_dir: self.root.path.clone(),
        };
        on_progress(&progress);

        for entry in walk {
            if self.cancel.load(Ordering::Relaxed) {
                self.flush(&mut pending)?;
                return Ok(false);
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    self.failed(&e, &self.root.path.clone(), summary);
                    continue;
                }
            };
            // A folder that can't be opened is still listed; the reason is kept with it.
            if let Some(e) = entry.read_children.as_ref().and_then(|c| c.error()) {
                self.failed(e, &entry.path().to_string_lossy(), summary);
            }
            let file_type = entry.file_type();
            if file_type.is_dir() {
                summary.dirs_scanned += 1;
                if last_emit.elapsed() >= PROGRESS_EVERY {
                    progress.dirs_scanned = summary.dirs_scanned;
                    progress.files_found = summary.files_found;
                    progress.current_dir = entry.path().to_string_lossy().into_owned();
                    on_progress(&progress);
                    last_emit = Instant::now();
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let record = to_record(&path, name, self.formats, || {
                entry
                    .metadata()
                    .map_err(|e| self.failed(&e, &path.to_string_lossy(), summary))
                    .ok()
            });
            let Some(record) = record else {
                continue;
            };
            summary.files_found += 1;
            match known.remove(&paths::key(&record.path)) {
                Some(k) if k.matches(&record) => {}
                Some(k) => {
                    summary.updated += 1;
                    pending.updates.push((k, record));
                }
                None => {
                    summary.added += 1;
                    pending.inserts.push(record);
                }
            }
            if pending.len() >= BATCH_SIZE {
                self.flush(&mut pending)?;
            }
        }
        self.flush(&mut pending)?;

        progress.dirs_scanned = summary.dirs_scanned;
        progress.files_found = summary.files_found;
        on_progress(&progress);
        Ok(true)
    }

    /// Notes something that is there but can't be read (usually "access denied"), so that what
    /// the index knows about it is kept. What was deleted a moment ago is simply gone.
    fn failed(&mut self, error: &jwalk::Error, path: &str, summary: &mut ScanSummary) {
        let gone = error
            .io_error()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if !gone {
            summary.errors += 1;
            self.unreadable.insert(paths::key(path));
        }
    }

    /// True if `path` (lower case) or a folder above it could not be read.
    fn could_not_look(&self, path: &str) -> bool {
        !self.unreadable.is_empty()
            && Path::new(path)
                .ancestors()
                .any(|p| self.unreadable.contains(p.to_string_lossy().as_ref()))
    }

    fn flush(&self, pending: &mut Pending) -> AppResult<()> {
        if pending.len() == 0 {
            return Ok(());
        }
        let now = now_ms();
        let mut conn = self.db.writer();
        let tx = conn.transaction()?;
        // Nothing to keep when the location was removed while it was being scanned.
        if roots::exists(&tx, self.root.id)? {
            files::insert_batch(&tx, self.root.id, now, &pending.inserts)?;
            let mut updates = Vec::with_capacity(pending.updates.len());
            for (known, record) in pending.updates.drain(..) {
                if files::is_still_there(&tx, &known)? {
                    updates.push((known.id, record));
                }
            }
            files::update_batch(&tx, now, &updates)?;
        }
        tx.commit()?;
        pending.inserts.clear();
        pending.updates.clear();
        Ok(())
    }
}

/// Walks `dir`, which lies in `location`, without entering excluded folders.
pub fn walk_wanted(
    dir: &Path,
    location: &str,
    exclusions: Arc<Exclusions>,
    parallelism: Parallelism,
) -> WalkDir {
    let location = location.to_string();
    WalkDir::new(dir)
        .skip_hidden(false)
        .follow_links(false)
        .parallelism(parallelism)
        .process_read_dir(move |depth, _dir, _state, children| {
            // `dir` itself comes first, without a depth. It was chosen, whatever its name is.
            if depth.is_none() {
                return;
            }
            children.retain(|entry| match entry {
                Ok(e) if e.file_type().is_dir() => !exclusions.is_excluded_dir_in(
                    &location,
                    &e.path().to_string_lossy(),
                    &e.file_name().to_string_lossy(),
                ),
                _ => true,
            });
        })
}

/// Builds an index record if `name` is a document; metadata is only read for documents.
pub fn to_record(
    path: &Path,
    name: String,
    formats: &Formats,
    metadata: impl FnOnce() -> Option<std::fs::Metadata>,
) -> Option<FileRecord> {
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    let kind = formats.kind(&ext)?;
    if is_ignored_file(&name) {
        return None;
    }
    let md = metadata()?;
    Some(FileRecord {
        path: path.to_string_lossy().into_owned(),
        dir: path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        name,
        ext,
        kind,
        size: md.len() as i64,
        created_at: md.created().ok().and_then(to_ms),
        modified_at: md.modified().ok().and_then(to_ms),
    })
}

fn to_ms(t: SystemTime) -> Option<i64> {
    t.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::files::{list_files, ListQuery};
    use std::fs;

    fn setup() -> (tempfile::TempDir, Db, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let docs = tmp.path().join("docs");
        fs::create_dir_all(docs.join("Clients").join("Acme")).unwrap();
        fs::create_dir_all(docs.join("node_modules").join("pkg")).unwrap();
        fs::write(docs.join("Invoice March.pdf"), b"%PDF").unwrap();
        fs::write(
            docs.join("Clients").join("Acme").join("Proposal.docx"),
            b"x",
        )
        .unwrap();
        fs::write(docs.join("Budget.XLSX"), b"x").unwrap();
        fs::write(docs.join("~$Budget.xlsx"), b"x").unwrap();
        fs::write(docs.join("notes.exe"), b"x").unwrap();
        fs::write(
            docs.join("node_modules").join("pkg").join("readme.pdf"),
            b"x",
        )
        .unwrap();

        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        {
            let mut conn = db.writer();
            roots::add_root(&mut conn, &docs.to_string_lossy()).unwrap();
            roots::add_exclusion(&conn, "node_modules").unwrap();
        }
        (tmp, db, docs)
    }

    fn run(db: &Db) -> ScanSummary {
        scan(db, &AtomicBool::new(false), ScanMode::Foreground, |_| {}).unwrap()
    }

    fn names(db: &Db) -> Vec<String> {
        let mut v: Vec<String> = list_files(
            &db.reader(),
            &ListQuery {
                limit: Some(100),
                ..Default::default()
            },
        )
        .unwrap()
        .items
        .into_iter()
        .map(|f| f.name)
        .collect();
        v.sort();
        v
    }

    #[test]
    fn indexes_documents_and_skips_the_rest() {
        let (_tmp, db, _docs) = setup();
        let summary = run(&db);
        assert_eq!(summary.files_found, 3);
        assert_eq!(summary.added, 3);
        assert_eq!(
            names(&db),
            ["Budget.XLSX", "Invoice March.pdf", "Proposal.docx"]
        );
        let stats = files::stats(&db.reader()).unwrap();
        assert_eq!(stats.by_kind.get("excel"), Some(&1));
    }

    #[test]
    fn unchanged_rescan_writes_nothing() {
        let (_tmp, db, _docs) = setup();
        run(&db);
        let summary = run(&db);
        assert_eq!(summary.files_found, 3);
        assert!(!summary.changed(), "{summary:?}");
    }

    #[test]
    fn rescan_applies_only_the_differences() {
        let (_tmp, db, docs) = setup();
        run(&db);

        fs::remove_file(docs.join("Invoice March.pdf")).unwrap();
        fs::write(docs.join("Slides.pptx"), b"x").unwrap();
        fs::write(docs.join("Budget.XLSX"), b"bigger now").unwrap();
        let summary = run(&db);

        assert_eq!((summary.added, summary.updated, summary.removed), (1, 1, 1));
        assert_eq!(names(&db), ["Budget.XLSX", "Proposal.docx", "Slides.pptx"]);
    }

    #[test]
    fn cancelled_scan_keeps_existing_rows() {
        let (_tmp, db, _docs) = setup();
        run(&db);
        let summary = scan(&db, &AtomicBool::new(true), ScanMode::Background, |_| {}).unwrap();
        assert!(summary.cancelled);
        assert_eq!(names(&db).len(), 3);
    }

    /// Runs `during` once, in the middle of a scan.
    fn run_while(db: &Db, during: impl FnOnce()) -> ScanSummary {
        let mut during = Some(during);
        scan(db, &AtomicBool::new(false), ScanMode::Foreground, |_| {
            if let Some(act) = during.take() {
                act();
            }
        })
        .unwrap()
    }

    fn id_of(db: &Db, path: &Path) -> Option<i64> {
        files::find_by_path(&db.reader(), &path.to_string_lossy())
            .unwrap()
            .map(|r| r.id)
    }

    #[test]
    fn follows_what_was_moved_while_closed() {
        let (tmp, db, docs) = setup();
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("Plan.pdf"), b"plan").unwrap();
        roots::add_root(&mut db.writer(), &other.to_string_lossy()).unwrap();
        fs::write(docs.join("Offer.pdf"), b"an offer").unwrap();
        run(&db);
        let moves = [
            (docs.join("Offer.pdf"), docs.join("Offer (final).pdf")),
            (
                docs.join("Invoice March.pdf"),
                other.join("Invoice March.pdf"),
            ),
        ];
        let ids = moves.each_ref().map(|(from, _)| id_of(&db, from).unwrap());
        for (from, to) in &moves {
            fs::rename(from, to).unwrap();
        }
        let summary = run(&db);
        assert_eq!((summary.added, summary.updated, summary.removed), (0, 2, 0));
        let now = moves.each_ref().map(|(_, to)| id_of(&db, to).unwrap());
        assert_eq!(now, ids);
        assert!(!run(&db).changed());
    }

    #[test]
    fn a_stopped_scan_forgets_nothing() {
        let (tmp, db, docs) = setup();
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("Plan.pdf"), b"plan").unwrap();
        roots::add_root(&mut db.writer(), &other.to_string_lossy()).unwrap();
        run(&db);
        let (from, to) = (docs.join("Budget.XLSX"), docs.join("Clients/Budget.XLSX"));
        let to = to.components().collect::<std::path::PathBuf>();
        let id = id_of(&db, &from).unwrap();
        fs::rename(&from, &to).unwrap();
        // Stopped between the locations: the document was found at its new place already.
        let cancel = AtomicBool::new(false);
        let summary = scan(&db, &cancel, ScanMode::Foreground, |p| {
            cancel.store(p.files_found > 0, Ordering::Relaxed);
        })
        .unwrap();
        assert!(summary.cancelled);
        assert_eq!(id_of(&db, &from), Some(id));
        assert!(id_of(&db, &to).is_some());
        run(&db);
        assert_eq!((id_of(&db, &from), id_of(&db, &to)), (None, Some(id)));
    }

    #[test]
    fn follows_what_was_found_before_the_scan() {
        let (tmp, db, docs) = setup();
        let usb = tmp.path().join("usb");
        fs::create_dir(&usb).unwrap();
        fs::write(usb.join("Trip.pdf"), b"a trip").unwrap();
        fs::write(usb.join("Other.pdf"), b"something else").unwrap();
        roots::add_root(&mut db.writer(), &usb.to_string_lossy()).unwrap();
        run(&db);
        let id = id_of(&db, &usb.join("Trip.pdf"));
        let mark = |sql: &str| db.writer().execute(sql, []).unwrap();
        mark("UPDATE files SET is_favourite = 1, open_count = 2, last_opened_at = 5 WHERE name = 'Trip.pdf'");

        // Moved from a drive that is unplugged during two scans, then opened at its new place.
        fs::rename(usb.join("Trip.pdf"), docs.join("Trip.pdf")).unwrap();
        fs::rename(&usb, tmp.path().join("unplugged")).unwrap();
        run(&db);
        run(&db);
        mark("UPDATE files SET open_count = 1, last_opened_at = 9 WHERE name = 'Trip.pdf' AND is_favourite = 0");
        fs::rename(tmp.path().join("unplugged"), &usb).unwrap();
        run(&db);
        assert_eq!(id_of(&db, &docs.join("Trip.pdf")), id);
        let opened: (i64, i64, i64) = db
            .reader()
            .query_row(
                "SELECT is_favourite, open_count, last_opened_at FROM files WHERE name = 'Trip.pdf'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(opened, (1, 3, 9));
        assert_eq!(roots::get_setting(&db.reader(), SINCE_KEY).unwrap(), None);
    }

    #[test]
    fn documents_of_a_format_that_was_turned_off_go() {
        let (_tmp, db, _docs) = setup();
        run(&db);
        Formats::new(&["pdf"]).save(&db.writer()).unwrap();
        run(&db);
        assert!(!names(&db).iter().any(|n| n.ends_with(".pdf")));
    }

    #[test]
    fn a_file_that_is_back_when_the_scan_ends_stays() {
        let (_tmp, db, docs) = setup();
        run(&db);
        let (file, aside) = (docs.join("Budget.XLSX"), docs.join("Budget.tmp"));
        let id = id_of(&db, &file);
        fs::rename(&file, &aside).unwrap();
        // Progress is reported at the start and at the end of a location.
        let mut reports = 0;
        scan(&db, &AtomicBool::new(false), ScanMode::Foreground, |_| {
            reports += 1;
            if reports == 2 {
                fs::rename(&aside, &file).unwrap();
            }
        })
        .unwrap();
        assert_eq!(id_of(&db, &file), id);
    }

    #[test]
    fn a_location_that_goes_offline_during_its_scan_keeps_its_rows() {
        let (tmp, db, docs) = setup();
        run(&db);
        let summary = run_while(&db, || {
            fs::rename(&docs, tmp.path().join("unplugged")).unwrap();
        });
        assert_eq!(summary.removed, 0);
        assert_eq!(names(&db).len(), 3);
    }

    #[test]
    fn copies_are_told_apart_when_their_folder_moves() {
        let (_tmp, db, docs) = setup();
        for copy in ["A", "B"] {
            fs::create_dir_all(docs.join("Old").join(copy)).unwrap();
            fs::copy(
                docs.join("Budget.XLSX"),
                docs.join("Old").join(copy).join("Plan.xlsx"),
            )
            .unwrap();
        }
        let date = fs::metadata(docs.join("Old/A/Plan.xlsx"))
            .unwrap()
            .modified()
            .unwrap();
        let b = fs::File::options()
            .write(true)
            .open(docs.join("Old/B/Plan.xlsx"));
        b.unwrap().set_modified(date).unwrap();
        run(&db);
        let id = id_of(&db, &docs.join("Old").join("B").join("Plan.xlsx")).unwrap();
        fs::rename(docs.join("Old"), docs.join("New")).unwrap();
        assert_eq!(run(&db).removed, 0);
        let now = docs.join("New").join("B").join("Plan.xlsx");
        assert_eq!(id_of(&db, &now), Some(id));
        // One of two copies is all that is left: it goes on as the favourite.
        db.writer()
            .execute("UPDATE files SET is_favourite = 1 WHERE id = ?1", [id])
            .unwrap();
        fs::rename(&now, docs.join("Plan.xlsx")).unwrap();
        fs::remove_dir_all(docs.join("New")).unwrap();
        run(&db);
        assert_eq!(id_of(&db, &docs.join("Plan.xlsx")), Some(id));
    }

    #[test]
    fn names_that_differ_in_case_are_as_many_files_as_on_disk() {
        let (_tmp, db, docs) = setup();
        fs::write(docs.join("Tax.pdf"), b"one").unwrap();
        fs::write(docs.join("tax.pdf"), b"another").unwrap();
        fs::create_dir_all(docs.join("clients")).unwrap();
        fs::write(docs.join("clients").join("a.pdf"), b"a").unwrap();
        let on_disk = fs::read_dir(&docs)
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().eq_ignore_ascii_case("tax.pdf")
            })
            .count();
        assert_eq!(on_disk, if paths::CASE_MATTERS { 2 } else { 1 });
        run(&db);
        let indexed = names(&db)
            .iter()
            .filter(|n| n.eq_ignore_ascii_case("tax.pdf"))
            .count();
        assert_eq!(indexed, on_disk);
        assert!(!run(&db).changed());
    }

    #[test]
    fn never_guesses_where_a_document_went() {
        let (_tmp, db, docs) = setup();
        let date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let write = |name: &str| {
            fs::write(docs.join(name), b"same size").unwrap();
            let file = fs::File::options().write(true).open(docs.join(name));
            file.unwrap().set_modified(date).unwrap();
        };
        write("One.pdf");
        write("Two.pdf");
        run(&db);
        // Either could have become the new one, so neither did.
        fs::remove_file(docs.join("One.pdf")).unwrap();
        fs::remove_file(docs.join("Two.pdf")).unwrap();
        write("Three.pdf");
        let summary = run(&db);
        assert_eq!((summary.added, summary.updated, summary.removed), (1, 0, 2));
    }

    #[test]
    fn empty_location_counts_as_offline() {
        let (_tmp, db, docs) = setup();
        run(&db);
        // What a drive that isn't mounted looks like on Linux.
        fs::remove_dir_all(&docs).unwrap();
        fs::create_dir(&docs).unwrap();
        assert_eq!(run(&db).removed, 0);
        assert_eq!(names(&db).len(), 3);
    }

    #[test]
    fn adding_a_folder_above_during_a_scan_keeps_the_rows() {
        let (tmp, db, docs) = setup();
        run(&db);
        let budget = docs.join("Budget.XLSX");
        let id = id_of(&db, &budget);
        assert!(id.is_some());
        let above = tmp.path().to_string_lossy().into_owned();
        run_while(&db, || {
            roots::add_root(&mut db.writer(), &above).unwrap();
        });
        assert_eq!(id_of(&db, &budget), id);
        run(&db);
        assert_eq!(id_of(&db, &budget), id);
    }

    #[test]
    fn document_moved_by_the_watcher_during_a_scan_is_kept() {
        let (_tmp, db, docs) = setup();
        run(&db);
        let (old, new) = (docs.join("Clients"), docs.join("Customers"));
        let id = id_of(&db, &old.join("Acme").join("Proposal.docx"));
        run_while(&db, || {
            fs::rename(&old, &new).unwrap();
            let (from, to) = (old.to_string_lossy(), new.to_string_lossy());
            files::move_prefix(&db.writer(), &from, &to).unwrap();
        });
        assert!(id.is_some());
        assert_eq!(id_of(&db, &new.join("Acme").join("Proposal.docx")), id);
    }

    #[test]
    fn a_chosen_folder_is_indexed_whatever_its_name() {
        let (_tmp, db, docs) = setup();
        let chosen = docs.join("node_modules");
        let root = roots::list_roots(&db.reader()).unwrap().remove(0);
        roots::remove_root(&db.writer(), root.id).unwrap();
        roots::add_root(&mut db.writer(), &chosen.to_string_lossy()).unwrap();
        run(&db);
        assert_eq!(names(&db), ["readme.pdf"]);
    }

    #[test]
    fn removing_a_location_during_its_scan_is_not_an_error() {
        let (_tmp, db, _docs) = setup();
        let root = roots::list_roots(&db.reader()).unwrap().remove(0);
        run_while(&db, || roots::remove_root(&db.writer(), root.id).unwrap());
        assert!(names(&db).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_folder_keeps_its_rows() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, db, docs) = setup();
        run(&db);
        let clients = docs.join("Clients");
        let mode = |mode| fs::set_permissions(&clients, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        let blocked = fs::read_dir(&clients).is_err(); // the administrator can read it anyway
        let summary = run(&db);
        mode(0o755);
        assert_eq!(summary.removed, 0);
        assert_eq!(summary.errors > 0, blocked);
        assert_eq!(names(&db).len(), 3);
    }

    #[test]
    fn background_scan_gives_same_result() {
        let (_tmp, db, _docs) = setup();
        let summary = scan(&db, &AtomicBool::new(false), ScanMode::Background, |_| {}).unwrap();
        assert_eq!(summary.added, 3);
    }

    #[test]
    fn trigram_index_finds_substrings() {
        let (_tmp, db, _docs) = setup();
        run(&db);
        let conn = db.reader();
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH '\"voic\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
    }

    /// Real-machine benchmark: `cargo test --release scan_this_machine -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn scan_this_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("bench.db")).unwrap();
        crate::indexer::seed_defaults(&db).unwrap();
        let first = run(&db);
        let rescan = scan(&db, &AtomicBool::new(false), ScanMode::Background, |_| {}).unwrap();
        let stats = files::stats(&db.reader()).unwrap();
        let db_size = std::fs::metadata(tmp.path().join("bench.db"))
            .map(|m| m.len())
            .unwrap_or(0);
        println!("first scan:        {first:?}");
        println!("background rescan: {rescan:?}");
        println!("stats:             {stats:?}");
        println!("db size:           {} KB", db_size / 1024);
        for text in ["resume", "invoice", "sem", "cv", "reprot", "dbms lab"] {
            let t = Instant::now();
            let page = crate::search::search(
                &db.reader(),
                &crate::search::SearchQuery {
                    text: text.into(),
                    ..Default::default()
                },
            )
            .unwrap();
            let top: Vec<&str> = page.items.iter().take(3).map(|r| r.name.as_str()).collect();
            println!(
                "search {text:>10}: {:>4} hits in {:>5.2} ms  top: {top:?}",
                page.total,
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
