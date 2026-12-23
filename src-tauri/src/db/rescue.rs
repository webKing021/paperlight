//! Carries over what can still be read from a damaged index.
//!
//! Most of an index is text that can be read from the documents again, so that is also where
//! most damage falls. What can't be made again is small: favourites, tags, history, settings.

use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};

use super::roots;
use crate::error::AppResult;
use crate::indexer::filters::DEFAULT_EXCLUSIONS;

/// Ordered so that a row comes after those it refers to.
const TABLES: [&str; 6] = [
    "settings",
    "roots",
    "exclusions",
    "tags",
    "files",
    "file_tags",
];

/// Copies every readable row from the index at `from` into the new one. Returns `false` if
/// something may be missing.
pub fn copy_readable(from: &Path, into: &mut Connection) -> AppResult<bool> {
    let old = Connection::open(from)?;
    let tx = into.transaction()?;
    let mut complete = true;
    for table in TABLES {
        complete &= copy_table(&old, &tx, table).unwrap_or(false);
        if !complete {
            // Without these, everything that refers to them would be refused below.
            let _ = match table {
                "roots" => copy_names(&old, &tx, "roots (id, path, added_at)", "path", "0"),
                "tags" => copy_names(
                    &old,
                    &tx,
                    "tags (id, name, created_at, color)",
                    "name",
                    "0, 'slate'",
                ),
                _ => Ok(()),
            };
        }
    }
    // The text is not carried over, so everything is read again.
    tx.execute("UPDATE files SET content_status = 0", [])?;
    if !complete {
        // The locations are the user's own, not to be filled up with the usual ones, and what is
        // missing in them is found again.
        roots::make_scan_due(&tx)?;
        if roots::list_exclusions(&tx)?.is_empty() {
            for pattern in DEFAULT_EXCLUSIONS {
                roots::add_exclusion(&tx, pattern)?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO settings (key, value)
             SELECT value, '1' FROM (SELECT 'seeded' AS value UNION SELECT 'last_scan_at')
              WHERE EXISTS (SELECT 1 FROM roots)",
            [],
        )?;
    }
    tx.commit()?;
    Ok(complete)
}

fn copy_table(old: &Connection, new: &Connection, table: &str) -> rusqlite::Result<bool> {
    // By name, because the old index may come from an older version with fewer columns.
    let columns = |conn: &Connection| -> rusqlite::Result<Vec<String>> {
        conn.prepare("SELECT name FROM pragma_table_info(?1)")?
            .query_map([table], |r| r.get(0))?
            .collect()
    };
    let wanted = columns(new)?;
    let mut shared = columns(old)?;
    shared.retain(|c| wanted.contains(c));
    let list = shared.join(", ");
    let marks = vec!["?"; shared.len()].join(", ");
    let mut write = new.prepare(&format!(
        "INSERT OR IGNORE INTO {table} ({list}) VALUES ({marks})"
    ))?;

    // A damaged page ends the reading. What lies behind it is reached from the other end.
    let mut complete = true;
    for order in ["NOT INDEXED", "ORDER BY 1 DESC"] {
        let mut read = old.prepare(&format!("SELECT {list} FROM {table} {order}"))?;
        let mut rows = read.query([])?;
        let reached_end = loop {
            match rows.next() {
                Ok(None) => break true,
                Err(_) => break false,
                Ok(Some(row)) => {
                    let values: rusqlite::Result<Vec<Value>> =
                        (0..shared.len()).map(|i| row.get(i)).collect();
                    // Refused if what it refers to is lost, like the tags of a lost document.
                    complete &= values
                        .and_then(|values| write.execute(params_from_iter(values)))
                        .is_ok();
                }
            }
        };
        if reached_end {
            return Ok(complete);
        }
        complete = false;
    }
    Ok(false)
}

/// Copies ids and names alone, which SQLite also keeps in an index apart from the table.
fn copy_names(
    old: &Connection,
    new: &Connection,
    into: &str,
    name: &str,
    rest: &str,
) -> rusqlite::Result<()> {
    let table = into.split(' ').next().unwrap_or_default();
    let mut write = new.prepare(&format!(
        "INSERT OR IGNORE INTO {into} VALUES (?, ?, {rest})"
    ))?;
    let mut read = old.prepare(&format!(
        "SELECT id, {name} FROM {table} INDEXED BY sqlite_autoindex_{table}_1 ORDER BY {name}"
    ))?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        write.execute([row.get::<_, Value>(0)?, row.get(1)?])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::files::{insert_batch, FileRecord};
    use crate::db::{roots, tags, text, Db};

    /// An index with favourites and tags on documents, as version 1.2.4 left it.
    fn old_index(path: &Path) {
        let db = Db::open(path).unwrap();
        let mut conn = db.writer();
        let root = roots::add_root(&mut conn, "/docs").unwrap();
        roots::set_setting(&conn, "last_scan_at", "123").unwrap();
        let records: Vec<_> = (0..500)
            .map(|i| FileRecord {
                path: format!("/docs/Report {i}.pdf"),
                name: format!("Report {i}.pdf"),
                ext: "pdf".into(),
                kind: "pdf",
                dir: "/docs".into(),
                size: i,
                created_at: None,
                modified_at: Some(i),
            })
            .collect();
        let tx = conn.transaction().unwrap();
        insert_batch(&tx, root.id, 0, &records).unwrap();
        for id in 1..=500 {
            let words: Vec<_> = (0..200).map(|n| format!("w{}", n * id)).collect();
            text::set(&tx, id, Some(&words.join(" "))).unwrap();
        }
        tx.execute_batch(
            "UPDATE files SET is_favourite = 1, content_status = 1 WHERE id % 10 = 0;
             INSERT INTO tags (id, name, color, created_at) VALUES (4, 'Work', 'red', 0);
             INSERT INTO file_tags SELECT id, 4 FROM files WHERE is_favourite = 1;
             PRAGMA user_version = 5;",
        )
        .unwrap();
        tx.commit().unwrap();
    }

    /// Overwrites every page of the tables whose name `is_hit`.
    fn damage(path: &Path, is_hit: &str) {
        let (size, pages): (usize, Vec<usize>) = {
            let conn = Connection::open(path).unwrap();
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            let size = conn
                .query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
                .unwrap();
            let pages = conn
                .prepare(&format!(
                    "SELECT rootpage FROM sqlite_schema WHERE rootpage > 0 AND name LIKE '{is_hit}'"
                ))
                .unwrap()
                .query_map([], |r| r.get::<_, i64>(0).map(|page| page as usize))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            (size as usize, pages)
        };
        assert!(!pages.is_empty());
        let mut bytes = std::fs::read(path).unwrap();
        for page in pages {
            bytes[(page - 1) * size..page * size].fill(0xA5);
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn count(db: &Db, sql: &str) -> i64 {
        db.reader().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn damaged_text_costs_no_favourites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paperlight.db");
        old_index(&path);
        damage(&path, "content_fts_%");
        damage(&path, "doc_text");
        let (db, damaged) = Db::open_or_replace(&path).unwrap();
        assert!(damaged.unwrap().all_rescued);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM files"), 500);
        assert_eq!(count(&db, "SELECT SUM(is_favourite) FROM files"), 50);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM file_tags"), 50);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM files WHERE content_status = 0"),
            500
        );
        let found = "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH '\"Report 49\"'";
        assert_eq!(count(&db, found), 11);
        assert_eq!(tags::list_tags(&db.reader()).unwrap().len(), 1);
        let scanned = roots::get_setting(&db.reader(), "last_scan_at").unwrap();
        assert_eq!(scanned.as_deref(), Some("123"));
    }

    #[test]
    fn favourites_survive_the_loss_of_what_they_belong_to() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paperlight.db");
        old_index(&path);
        damage(&path, "roots");
        damage(&path, "tags");
        damage(&path, "settings");
        let (db, damaged) = Db::open_or_replace(&path).unwrap();
        assert!(!damaged.unwrap().all_rescued);
        assert_eq!(count(&db, "SELECT SUM(is_favourite) FROM files"), 50);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM file_tags"), 50);
        assert_eq!(roots::list_roots(&db.reader()).unwrap().len(), 1);
        let setting = |key| roots::get_setting(&db.reader(), key).unwrap();
        assert_eq!(setting("seeded").as_deref(), Some("1"));
        assert_eq!(setting("last_scan_at").as_deref(), Some("1"));
    }

    #[test]
    fn a_damaged_page_costs_only_its_own_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paperlight.db");
        old_index(&path);
        let size: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        // The page with a row from the middle, found by what is stored in it.
        let mut bytes = std::fs::read(&path).unwrap();
        let needle = b"/docs/Report 250.pdfReport 250.pdf";
        let at = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        let start = at / size as usize * size as usize;
        assert!(start > 0);
        bytes[start..start + size as usize].fill(0xA5);
        std::fs::write(&path, bytes).unwrap();
        damage(&path, "doc_text");
        let (db, damaged) = Db::open_or_replace(&path).unwrap();
        assert!(!damaged.unwrap().all_rescued);
        let kept = count(&db, "SELECT COUNT(*) FROM files");
        assert!((400..500).contains(&kept), "{kept}");
        assert_eq!(count(&db, "SELECT MAX(id) FROM files"), 500);
    }

    #[test]
    fn a_damaged_lookup_costs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paperlight.db");
        old_index(&path);
        drop(Db::open(&path).unwrap()); // up to date already, so nothing else would notice
        damage(&path, "sqlite_autoindex_settings_1");
        let (db, damaged) = Db::open_or_replace(&path).unwrap();
        assert!(damaged.unwrap().all_rescued);
        let scanned = roots::get_setting(&db.reader(), "last_scan_at").unwrap();
        assert!(scanned.is_some());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM file_tags"), 50);
    }

    #[test]
    fn a_lost_table_leaves_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paperlight.db");
        old_index(&path);
        damage(&path, "exclusions");
        let (db, damaged) = Db::open_or_replace(&path).unwrap();
        assert!(!damaged.unwrap().all_rescued);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM file_tags"), 50);
        // System folders must not be indexed all of a sudden.
        assert!(count(&db, "SELECT COUNT(*) FROM exclusions") > 0);
        let scanned = roots::get_setting(&db.reader(), "last_scan_at").unwrap();
        assert_eq!(scanned.as_deref(), Some("1"));
    }
}
