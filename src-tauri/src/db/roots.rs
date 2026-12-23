//! Watched roots, exclusion patterns and key/value settings.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::now_ms;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Root {
    pub id: i64,
    pub path: String,
    pub enabled: bool,
}

pub fn list_roots(conn: &Connection) -> AppResult<Vec<Root>> {
    let mut stmt = conn.prepare("SELECT id, path, enabled FROM roots ORDER BY path")?;
    let rows = stmt.query_map([], |r| {
        Ok(Root {
            id: r.get(0)?,
            path: r.get(1)?,
            enabled: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub use crate::paths::{is_online, is_within, normalize_root};

/// Adds a root. Nested roots are avoided: adding a folder already covered by a root is an
/// error, and adding a parent of existing roots replaces them.
pub fn add_root(conn: &mut Connection, path: &str) -> AppResult<Root> {
    let path = normalize_root(path);
    if path.is_empty() {
        return Err(AppError::msg("Folder path is empty"));
    }
    let existing = list_roots(conn)?;
    if let Some(parent) = existing.iter().find(|r| is_within(&path, &r.path)) {
        return Err(AppError::msg(format!(
            "{path} is already covered by {}",
            parent.path
        )));
    }
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO roots (path, enabled, added_at) VALUES (?1, 1, ?2)",
        params![path, now_ms()],
    )?;
    let id = tx.last_insert_rowid();
    for child in existing.iter().filter(|r| is_within(&r.path, &path)) {
        // Its files move over with everything attached to them, never without a root in
        // between: a scan that is running right now would delete them.
        tx.execute(
            "UPDATE files SET root_id = ?2 WHERE root_id = ?1",
            [child.id, id],
        )?;
        tx.execute("DELETE FROM roots WHERE id = ?1", [child.id])?;
    }
    tx.commit()?;
    Ok(Root {
        id,
        path,
        enabled: true,
    })
}

/// False once a location was removed, for example while it is being scanned.
pub fn exists(conn: &Connection, id: i64) -> AppResult<bool> {
    let mut stmt = conn.prepare_cached("SELECT 1 FROM roots WHERE id = ?1")?;
    Ok(stmt.exists([id])?)
}

pub fn remove_root(conn: &Connection, id: i64) -> AppResult<()> {
    // ON DELETE CASCADE drops the root's files (and their FTS rows via trigger).
    conn.execute("DELETE FROM roots WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_root_enabled(conn: &Connection, id: i64, enabled: bool) -> AppResult<()> {
    conn.execute(
        "UPDATE roots SET enabled = ?2 WHERE id = ?1",
        params![id, enabled],
    )?;
    Ok(())
}

pub fn list_exclusions(conn: &Connection) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare("SELECT pattern FROM exclusions ORDER BY pattern")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn add_exclusion(conn: &Connection, pattern: &str) -> AppResult<()> {
    let pattern = pattern.trim();
    if !pattern.is_empty() {
        conn.execute(
            "INSERT OR IGNORE INTO exclusions (pattern) VALUES (?1)",
            [pattern],
        )?;
    }
    Ok(())
}

pub fn remove_exclusion(conn: &Connection, pattern: &str) -> AppResult<()> {
    conn.execute("DELETE FROM exclusions WHERE pattern = ?1", [pattern])?;
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> AppResult<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Makes the next launch scan again. What is new since the last scan stays new for that one.
pub fn make_scan_due(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(
        "INSERT OR IGNORE INTO settings (key, value)
             SELECT 'scan_since', value FROM settings WHERE key = 'last_scan_at';
         UPDATE settings SET value = '1' WHERE key = 'last_scan_at';",
    )?;
    Ok(())
}

pub fn remove_setting(conn: &Connection, key: &str) -> AppResult<()> {
    conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    Ok(())
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> AppResult<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}
