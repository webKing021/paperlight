//! Which folders are watched.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use super::events::Op;
use super::scope::Scope;
use crate::state::lock;

/// How deep the watch planner may split folders into separate watches.
const PLAN_MAX_DEPTH: usize = 4;
/// Drive roots are always split this many levels deep (`C:\` → `C:\Users` → `C:\Users\me`),
/// because excluded folders such as `AppData` sit a few levels down.
const DRIVE_SPLIT_DEPTH: usize = 2;
/// Linux: plan one watch per folder instead of recursive ones (see the top of this file).
pub(super) const PER_FOLDER: bool = cfg!(target_os = "linux");

/// The folders being watched, kept in step with the folders on disk. Every folder above a
/// watched one, up to its location, is watched too.
pub struct Watches {
    /// Weak, so that dropping `Watch` stops everything, planning included.
    watcher: Weak<Mutex<RecommendedWatcher>>,
    pub(super) scope: Arc<Scope>,
    pub(super) watched: HashMap<PathBuf, RecursiveMode>,
}

impl Watches {
    pub fn new(watcher: &Arc<Mutex<RecommendedWatcher>>, scope: Arc<Scope>) -> Self {
        Self {
            watcher: Arc::downgrade(watcher),
            scope,
            watched: HashMap::new(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.watcher.strong_count() == 0
    }

    /// Watches everything wanted in every location. Like the other methods here it returns
    /// false once no more folders can be watched: the system has no watches left, or the
    /// watcher was stopped.
    pub fn watch_all(&mut self) -> bool {
        let scope = Arc::clone(&self.scope);
        let done = scope
            .online_roots()
            .all(|root| self.watch_tree(Path::new(&root.path), &root.path, 0));
        done
    }

    /// Brings the watches up to date after changes on disk.
    pub fn follow(&mut self, ops: &[Op]) -> bool {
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
