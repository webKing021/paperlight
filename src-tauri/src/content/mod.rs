//! Background reading of document text for full-text search.
//!
//! One thread, background CPU/disk priority, asleep (blocked on a channel) whenever there is
//! nothing to read. Newest documents are read first. The reading itself happens in a process of
//! its own with a time limit (see worker.rs), so a corrupt or pathological document can never
//! crash or stall Paperlight. Text is re-read only when a file's size or date changes.

pub mod extract;
pub mod worker;

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::db::Db;
use crate::error::AppResult;
use crate::indexer::priority;
use crate::state::{lock, AppState};
use extract::Extracted;
use worker::Reader;

// content_status: 0 = waiting, 1 = read, 2 = skipped, 3 = failed, 4 = could not be read this time
const DONE: i64 = 1;
const SKIPPED: i64 = 2;
const FAILED: i64 = 3;
/// Perhaps nothing wrong with the document itself: its drive is unplugged, another program has it
/// locked, it is only in the cloud, or it took too long. Tried again after the next scan that
/// finds it.
const UNREACHABLE: i64 = 4;

const TIMEOUT: Duration = Duration::from_secs(20);
/// A short breather between files keeps disk usage gentle during large backlogs.
const PAUSE: Duration = Duration::from_millis(15);
const BATCH: i64 = 8;
/// How long to wait when nothing can be read or the index can't be written (a full disk), instead
/// of trying the same documents over and over.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentProgress {
    /// Documents still waiting to be read.
    pub pending: i64,
}

struct Job {
    id: i64,
    path: String,
    ext: String,
    size: i64,
    modified_at: Option<i64>,
}

/// Starts the reader thread; keep the returned sender to wake it.
pub fn start(app: &AppHandle) -> std::io::Result<Sender<()>> {
    let (tx, rx) = mpsc::channel();
    let app = app.clone();
    std::thread::Builder::new()
        .name("paperlight-content".into())
        .spawn(move || run(app, rx))?;
    Ok(tx)
}

/// Tells the reader there may be new or changed documents.
pub fn wake(app: &AppHandle) {
    let state = app.state::<AppState>();
    let guard = lock(&state.content_wake);
    if let Some(tx) = guard.as_ref() {
        let _ = tx.send(());
    }
}

fn run(app: AppHandle, rx: Receiver<()>) {
    priority::enter_background();
    let state = app.state::<AppState>();
    let mut reader = Reader::new(TIMEOUT);
    let mut last_emit = Instant::now();
    let mut busy = false;
    loop {
        while rx.try_recv().is_ok() {} // coalesce wake-ups
        let jobs = next_jobs(&state.db).unwrap_or_default();
        if jobs.is_empty() {
            if busy {
                busy = false;
                reader.rest();
                let _ = app.emit("content-progress", ContentProgress { pending: 0 });
            }
            // Sleep until something changes; ends when the app shuts down.
            if rx.recv().is_err() {
                return;
            }
            continue;
        }
        busy = true;
        for job in jobs {
            let done = read(&mut reader, &job)
                .and_then(|(status, text)| store(&state.db, &job, status, text.as_deref()));
            if let Err(e) = done {
                eprintln!("paperlight: could not read {}: {e}", job.path);
                std::thread::sleep(RETRY);
                break;
            }
            if last_emit.elapsed() > Duration::from_millis(700) {
                last_emit = Instant::now();
                let pending = pending_count(&state.db.reader()).unwrap_or(0);
                let _ = app.emit("content-progress", ContentProgress { pending });
            }
            std::thread::sleep(PAUSE);
        }
    }
}

fn next_jobs(db: &Db) -> AppResult<Vec<Job>> {
    let conn = db.reader();
    let mut stmt = conn.prepare_cached(
        "SELECT id, path, ext, size, modified_at FROM files
         WHERE content_status = 0 ORDER BY modified_at DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([BATCH], |r| {
        Ok(Job {
            id: r.get(0)?,
            path: r.get(1)?,
            ext: r.get(2)?,
            size: r.get(3)?,
            modified_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Queues documents of a location that could not be opened before (call after scanning it).
pub fn retry_unreachable(conn: &Connection, root_id: i64) -> AppResult<()> {
    conn.execute(
        "UPDATE files SET content_status = 0 WHERE root_id = ?1 AND content_status = ?2",
        [root_id, UNREACHABLE],
    )?;
    Ok(())
}

pub fn pending_count(conn: &Connection) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM files WHERE content_status = 0",
        [],
        |r| r.get(0),
    )?)
}

/// The new status of a document and its text. An error says nothing about the document.
fn read(reader: &mut Reader, job: &Job) -> AppResult<(i64, Option<String>)> {
    Ok(match reader.read(&job.path, &job.ext)? {
        Ok(Extracted::Text(text)) => (DONE, Some(text)),
        Ok(Extracted::Unsupported) => (SKIPPED, None),
        Ok(Extracted::Unreachable) => (UNREACHABLE, None),
        Err(_) => (FAILED, None),
    })
}

fn store(db: &Db, job: &Job, status: i64, text: Option<&str>) -> AppResult<()> {
    let mut conn = db.writer();
    let tx = conn.transaction()?;
    // Only if the document is still in the index and didn't change while it was being read.
    let current = tx.execute(
        "UPDATE files SET content_status = ?2
         WHERE id = ?1 AND size = ?3 AND modified_at IS ?4",
        params![job.id, status, job.size, job.modified_at],
    )?;
    // Text read earlier stays searchable while the document can't be opened.
    if current > 0 && status != UNREACHABLE {
        crate::db::text::set(&tx, job.id, text)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::files::{insert_batch, FileRecord};
    use crate::db::roots;

    fn db_with_file() -> (tempfile::TempDir, Db, Job) {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("t.db")).unwrap();
        {
            let mut conn = db.writer();
            let root = roots::add_root(&mut conn, "D:\\").unwrap();
            let record = FileRecord {
                path: "D:\\bomb.xlsx".into(),
                name: "bomb.xlsx".into(),
                ext: "xlsx".into(),
                kind: "excel",
                dir: "D:".into(),
                size: 10,
                created_at: None,
                modified_at: Some(1),
            };
            let tx = conn.transaction().unwrap();
            insert_batch(&tx, root.id, 0, &[record]).unwrap();
            tx.commit().unwrap();
        }
        let job = next_jobs(&db).unwrap().remove(0);
        (tmp, db, job)
    }

    fn status(db: &Db, id: i64) -> i64 {
        db.reader()
            .query_row(
                "SELECT content_status FROM files WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn text_of_a_document_that_left_the_index_is_not_kept() {
        let (_tmp, db, job) = db_with_file();
        crate::db::files::delete_ids(&db.writer(), &[job.id]).unwrap();
        store(&db, &job, DONE, Some("private words")).unwrap();
        let kept: i64 = db
            .reader()
            .query_row("SELECT COUNT(*) FROM doc_text", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 0);
    }

    #[test]
    fn a_document_that_could_not_be_opened_is_tried_again() {
        let (_tmp, db, job) = db_with_file();
        store(&db, &job, DONE, Some("some text")).unwrap();
        let missing = extract::extract(std::path::Path::new("no such file.pdf"), "pdf");
        assert!(matches!(missing, Ok(Extracted::Unreachable)));
        store(&db, &job, UNREACHABLE, None).unwrap();
        let kept: i64 = db
            .reader()
            .query_row("SELECT COUNT(*) FROM doc_text", [], |r| r.get(0))
            .unwrap();
        assert_eq!((status(&db, job.id), kept), (UNREACHABLE, 1));

        let root = roots::list_roots(&db.reader()).unwrap().remove(0);
        retry_unreachable(&db.writer(), root.id).unwrap();
        assert_eq!(status(&db, job.id), 0);
    }
}
