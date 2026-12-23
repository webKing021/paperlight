//! Schema migrations, applied in order and tracked with `PRAGMA user_version`.

use rusqlite::Connection;

use super::roots;
use crate::error::AppResult;
use crate::paths::CASE_MATTERS;

const MIGRATIONS: &[&str] = &[
    // v1 — roots, exclusions, files + trigram name/path index, settings
    r#"
    CREATE TABLE roots (
        id        INTEGER PRIMARY KEY,
        path      TEXT    NOT NULL UNIQUE COLLATE NOCASE,
        enabled   INTEGER NOT NULL DEFAULT 1,
        added_at  INTEGER NOT NULL
    );

    CREATE TABLE exclusions (
        id       INTEGER PRIMARY KEY,
        pattern  TEXT NOT NULL UNIQUE COLLATE NOCASE
    );

    CREATE TABLE files (
        id              INTEGER PRIMARY KEY,
        path            TEXT    NOT NULL UNIQUE COLLATE NOCASE,
        name            TEXT    NOT NULL,
        ext             TEXT    NOT NULL,
        kind            TEXT    NOT NULL,
        dir             TEXT    NOT NULL,
        root_id         INTEGER REFERENCES roots(id) ON DELETE CASCADE,
        size            INTEGER NOT NULL,
        created_at      INTEGER,
        modified_at     INTEGER,
        first_seen_at   INTEGER NOT NULL,
        last_seen_at    INTEGER NOT NULL,
        content_status  INTEGER NOT NULL DEFAULT 0,
        is_favourite    INTEGER NOT NULL DEFAULT 0,
        open_count      INTEGER NOT NULL DEFAULT 0,
        last_opened_at  INTEGER
    );

    CREATE INDEX files_kind     ON files(kind);
    CREATE INDEX files_modified ON files(modified_at DESC);
    CREATE INDEX files_root     ON files(root_id);
    CREATE INDEX files_dir      ON files(dir COLLATE NOCASE);

    -- Trigram FTS gives fast substring matching on names and folders ("voic" -> "Invoice").
    CREATE VIRTUAL TABLE files_fts USING fts5(
        name, dir,
        content = 'files', content_rowid = 'id',
        tokenize = 'trigram'
    );

    CREATE TRIGGER files_ai AFTER INSERT ON files BEGIN
        INSERT INTO files_fts(rowid, name, dir) VALUES (new.id, new.name, new.dir);
    END;
    CREATE TRIGGER files_ad AFTER DELETE ON files BEGIN
        INSERT INTO files_fts(files_fts, rowid, name, dir) VALUES ('delete', old.id, old.name, old.dir);
    END;
    -- Only name/dir changes touch the FTS index, so metadata refreshes during rescans stay cheap.
    CREATE TRIGGER files_au AFTER UPDATE OF name, dir ON files BEGIN
        INSERT INTO files_fts(files_fts, rowid, name, dir) VALUES ('delete', old.id, old.name, old.dir);
        INSERT INTO files_fts(rowid, name, dir) VALUES (new.id, new.name, new.dir);
    END;

    CREATE TABLE settings (
        key    TEXT PRIMARY KEY,
        value  TEXT NOT NULL
    );
    "#,
    // v2 — tags (labels kept in Paperlight only; files on disk are never touched)
    r#"
    CREATE TABLE tags (
        id          INTEGER PRIMARY KEY,
        name        TEXT    NOT NULL UNIQUE COLLATE NOCASE,
        color       TEXT    NOT NULL,
        created_at  INTEGER NOT NULL
    );

    CREATE TABLE file_tags (
        file_id  INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
        tag_id   INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
        PRIMARY KEY (file_id, tag_id)
    ) WITHOUT ROWID;
    CREATE INDEX file_tags_tag ON file_tags(tag_id);

    CREATE INDEX files_opened ON files(last_opened_at DESC) WHERE last_opened_at IS NOT NULL;
    CREATE INDEX files_favourite ON files(is_favourite) WHERE is_favourite = 1;
    "#,
    // v3: text inside documents, read in the background (reshaped by v5)
    r#"
    CREATE VIRTUAL TABLE content_fts USING fts5(
        body,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    CREATE TRIGGER files_content_ad AFTER DELETE ON files BEGIN
        DELETE FROM content_fts WHERE rowid = old.id;
    END;
    CREATE INDEX files_content_pending ON files(content_status) WHERE content_status = 0;
    "#,
    // v4: duplicates (blake3 of files that share a size, cleared when a file changes) and
    // storage insights (largest files)
    r#"
    ALTER TABLE files ADD COLUMN hash BLOB;
    CREATE INDEX files_size ON files(size);
    CREATE INDEX files_hash ON files(hash) WHERE hash IS NOT NULL;
    "#,
    // v5: whole documents are searchable (up to 200 K characters, was 32 K), so the text is
    // kept compressed in `doc_text` and indexed as external content (see db/text.rs).
    // Documents that had hit the old limit are queued to be read again.
    r#"
    UPDATE files SET content_status = 0
     WHERE id IN (SELECT rowid FROM content_fts WHERE length(body) >= 31000);

    CREATE TABLE doc_text (
        id  INTEGER PRIMARY KEY,
        z   BLOB NOT NULL
    );
    INSERT INTO doc_text (id, z)
        SELECT c.rowid, pl_zip(c.body) FROM content_fts c
         WHERE c.rowid IN (SELECT id FROM files) AND length(c.body) > 0;

    DROP TRIGGER files_content_ad;
    DROP TABLE content_fts;

    CREATE VIEW doc_text_plain AS SELECT id, pl_unzip(z) AS body FROM doc_text;
    CREATE VIRTUAL TABLE content_fts USING fts5(
        body,
        content = 'doc_text_plain', content_rowid = 'id',
        tokenize = 'unicode61 remove_diacritics 2'
    );
    INSERT INTO content_fts (content_fts) VALUES ('rebuild');

    CREATE TRIGGER files_content_ad AFTER DELETE ON files BEGIN
        INSERT INTO content_fts (content_fts, rowid, body)
            SELECT 'delete', id, pl_unzip(z) FROM doc_text WHERE id = old.id;
        DELETE FROM doc_text WHERE id = old.id;
    END;
    "#,
    // v6: indexes that fit how they are used (the next documents to read, newest first; count and
    // size per kind), and text left behind by documents that left the index while being read
    r#"
    DROP INDEX files_content_pending;
    CREATE INDEX files_content_pending ON files(modified_at DESC) WHERE content_status = 0;
    DROP INDEX files_kind;
    CREATE INDEX files_kind ON files(kind, size);

    INSERT INTO content_fts (content_fts, rowid, body)
        SELECT 'delete', id, pl_unzip(z) FROM doc_text WHERE id NOT IN (SELECT id FROM files);
    DELETE FROM doc_text WHERE id NOT IN (SELECT id FROM files);

    -- Documents are read in a process of their own now, so nothing is noted about them any more.
    DELETE FROM settings WHERE key = 'content_reading';

    -- Read again: other encodings than UTF-8 came out garbled before.
    UPDATE files SET content_status = 0 WHERE ext IN ('csv', 'txt', 'md', 'rtf');
    -- Read at last: only PDFs and spreadsheets have a size limit now.
    UPDATE files SET content_status = 0
     WHERE content_status = 2 AND size > 41943040
       AND ext IN ('docx', 'docm', 'dotx', 'pptx', 'pptm', 'ppsx', 'odt', 'odp');

    -- Names and folders match with and without accents, like the text inside always did.
    DROP TABLE files_fts;
    CREATE VIRTUAL TABLE files_fts USING fts5(
        name, dir,
        content = 'files', content_rowid = 'id',
        tokenize = 'trigram remove_diacritics 1'
    );
    INSERT INTO files_fts (files_fts) VALUES ('rebuild');
    "#,
];

/// Brings the schema up to date. Returns `true` if anything was migrated.
pub fn migrate(conn: &mut Connection) -> AppResult<bool> {
    let migrated = apply_migrations(conn)?;
    Ok(CASE_MATTERS && compare_paths_exactly(conn)? || migrated)
}

/// The tables with a path that must be unique, which v1 compares without regard to case.
const PATH_TABLES: [&str; 3] = ["roots", "exclusions", "files"];

/// Where `a.pdf` and `A.pdf` are two files, the index has to tell them apart as well. SQLite
/// can't change how a column compares, so each table is made again with the same rows, ids and
/// all. Returns `false` if that was done before.
fn compare_paths_exactly(conn: &mut Connection) -> AppResult<bool> {
    const ANY_CASE: &str = " COLLATE NOCASE";
    let definition = |conn: &Connection, table: &str| {
        conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get::<_, String>(0),
        )
    };
    if !definition(conn, "files")?.contains(ANY_CASE) {
        return Ok(false);
    }
    // Otherwise dropping the old tables would empty those that refer to them (the tags).
    conn.pragma_update(None, "foreign_keys", false)?;
    let tx = conn.transaction()?;
    for table in PATH_TABLES {
        let new = definition(&tx, table)?
            .replacen(table, &format!("{table}_new"), 1)
            .replace(ANY_CASE, "");
        // Dropped along with the table: its indexes and triggers.
        let rest: Vec<String> = tx
            .prepare(
                "SELECT sql FROM sqlite_schema
                 WHERE tbl_name = ?1 AND type IN ('index', 'trigger') AND sql IS NOT NULL",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        tx.execute_batch(&format!(
            "{new};
             INSERT INTO {table}_new SELECT * FROM {table};
             DROP TABLE {table};
             ALTER TABLE {table}_new RENAME TO {table};
             {};",
            rest.join(";\n")
        ))?;
    }
    // Files that had to share a row until now are found by a scan.
    roots::make_scan_due(&tx)?;
    tx.commit()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(true)
}

fn apply_migrations(conn: &mut Connection) -> AppResult<bool> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let pending = MIGRATIONS.len() as i64 > current;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::text;

    #[test]
    fn telling_paths_apart_by_case_keeps_everything() {
        let mut conn = Connection::open_in_memory().unwrap();
        text::register(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        apply_migrations(&mut conn).unwrap();
        let file = |id: i64, path: &str| {
            format!(
                "INSERT INTO files (id, path, name, ext, kind, dir, root_id, size, first_seen_at,
                                    last_seen_at, is_favourite)
                 VALUES ({id}, '{path}', 'Tax.pdf', 'pdf', 'pdf', '/d', 1, 1, 0, 0, 1);"
            )
        };
        conn.execute_batch(&format!(
            "INSERT INTO roots (id, path, added_at) VALUES (1, '/d', 0);
             INSERT INTO exclusions (pattern) VALUES ('/d/Old');
             INSERT INTO tags (id, name, color, created_at) VALUES (3, 'Work', 'red', 0);
             {}
             INSERT INTO file_tags VALUES (7, 3);",
            file(7, "/d/Tax.pdf")
        ))
        .unwrap();
        conn.execute_batch(&file(8, "/d/tax.pdf")).unwrap_err();
        let objects = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |r| r.get(0))
                .unwrap()
        };
        let before = objects(&conn);

        assert!(compare_paths_exactly(&mut conn).unwrap());
        assert!(!compare_paths_exactly(&mut conn).unwrap());
        assert_eq!(objects(&conn), before);

        conn.execute_batch(&file(8, "/d/tax.pdf")).unwrap();
        conn.execute_batch(&file(9, "/d/tax.pdf")).unwrap_err();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT tag_id FROM file_tags WHERE file_id = 7"), 3);
        let found = "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH 'tax'";
        assert_eq!(count(found), 2);
        // Tables still refer to each other: a location takes its documents and their tags along.
        conn.execute("DELETE FROM roots", []).unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM files"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM file_tags"), 0);
        assert_eq!(count(found), 0);
    }
}
