use std::fs;
use std::path::{Path, PathBuf};

use notify::event::{ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecursiveMode};

use super::events::Op;
use super::watches::PER_FOLDER;
use super::*;
use crate::db::{files, Db};
use crate::indexer::scanner;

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
