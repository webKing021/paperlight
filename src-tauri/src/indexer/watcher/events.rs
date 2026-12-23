//! From raw file-system events to what happened to which path.

use std::path::PathBuf;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};

use super::scope::Scope;
use crate::indexer::filters::is_other_file;

/// Cheap first-pass filter, run on notify's thread for every raw event.
pub fn is_relevant(ev: &Event, scope: &Scope) -> bool {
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
pub fn to_ops(events: Vec<Event>) -> Vec<Op> {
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
