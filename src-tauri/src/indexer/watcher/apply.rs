//! Applies what happened on disk to the index.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use jwalk::Parallelism;
use rusqlite::Transaction;
use serde::Serialize;

use super::events::Op;
use super::scope::Scope;
use crate::db::files::{self, FileRecord, Indexed};
use crate::db::{now_ms, roots, Db};
use crate::error::AppResult;
use crate::indexer::filters::Formats;
use crate::indexer::scanner::{to_record, walk_wanted};
use crate::paths;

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

pub struct Applier<'a> {
    pub db: &'a Db,
    pub scope: &'a Scope,
}

/// Work collected while applying one batch of events.
#[derive(Default)]
struct Batch {
    /// Rows that disappeared, by id. Deleted at the end unless something claims them.
    gone: HashMap<i64, Indexed>,
    /// Documents that are new to the index, by the key of their path. Resolved at the end so a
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
        b.fresh.insert(paths::key(&record.path), (root_id, record));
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
