//! Ranked, typo-tolerant search over document names and folders.
//!
//! 1. **Exact stage**: every query term must appear in the name or folder. Terms of 3+ chars
//!    use the FTS5 trigram index; shorter ones are checked with `LIKE` on what those leave.
//! 2. **Fuzzy stage** (only when the exact stage finds little): names sharing enough trigrams
//!    with the query, so "invocie" still finds "Invoice".
//!
//! Candidates are then scored in Rust: where the match is (name ≫ folder), how well it matches
//! (whole name, prefix, whole word, word start), plus small boosts for recent, favourite and often-opened
//! files.

use std::collections::{HashMap, HashSet};

use rusqlite::{params_from_iter, types::Value, Connection};
use serde::Deserialize;

use crate::db::files::{attach_tags, FileRow, Page, ViewFilter, FILE_COLUMNS};
use crate::db::now_ms;
use crate::db::text::fold;
use crate::error::AppResult;

const MAX_CANDIDATES: i64 = 2_000;
const MAX_TERMS: usize = 8;
/// Below this many exact hits we also look for near-misses.
const FUZZY_WHEN_FEWER_THAN: usize = 5;
/// Share of the query's trigrams a name must contain to count as a fuzzy match.
const FUZZY_MIN_SIMILARITY: f64 = 0.75;
/// Every exact match outranks every typo-tolerant guess.
const EXACT_BASE: f64 = 50.0;
/// Matches found only in a document's text rank below name matches but above typo guesses.
const CONTENT_BASE: f64 = 25.0;
const MAX_CONTENT: i64 = 300;

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
    pub text: String,
    #[serde(flatten)]
    pub filter: ViewFilter,
    #[serde(default)]
    pub offset: i64,
    pub limit: Option<i64>,
}

struct Scored {
    row: FileRow,
    score: f64,
    /// The words were found in the document's text (it gets a passage when shown).
    in_text: bool,
}

pub fn search(conn: &Connection, q: &SearchQuery) -> AppResult<Page> {
    let terms: Vec<String> = q
        .text
        .split_whitespace()
        .map(str::to_lowercase)
        .take(MAX_TERMS)
        .collect();
    let offset = q.offset.max(0);
    if terms.is_empty() {
        return Ok(Page {
            total: 0,
            capped: false,
            offset,
            items: Vec::new(),
        });
    }

    let folded: Vec<String> = terms.iter().map(|t| fold(t)).collect();

    let (filter_sql, filter_args) = q.filter.to_sql();
    let now = now_ms();
    let mut results: HashMap<i64, Scored> = HashMap::new();

    let candidates = exact_candidates(conn, &terms, &filter_sql, &filter_args)?;
    let mut capped = candidates.len() as i64 == MAX_CANDIDATES;
    for row in candidates {
        if let Some(score) = exact_score(&row, &folded) {
            let score = EXACT_BASE + score + boost(&row, now);
            results.insert(
                row.id,
                Scored {
                    row,
                    score,
                    in_text: false,
                },
            );
        }
    }

    // Text inside documents.
    let content_expr = content_expr(&terms);
    if let Some(expr) = &content_expr {
        let hits = content_candidates(conn, expr, &filter_sql, &filter_args)?;
        capped |= hits.len() as i64 == MAX_CONTENT;
        let n = hits.len().max(1) as f64;
        for (rank, row) in hits.into_iter().enumerate() {
            match results.get_mut(&row.id) {
                Some(hit) => {
                    hit.score += 10.0;
                    hit.in_text = true;
                }
                None => {
                    let score = CONTENT_BASE + 10.0 * (1.0 - rank as f64 / n) + boost(&row, now);
                    results.insert(
                        row.id,
                        Scored {
                            row,
                            score,
                            in_text: true,
                        },
                    );
                }
            }
        }
    }

    let joined: String = folded.join(" ");
    if results.len() < FUZZY_WHEN_FEWER_THAN && joined.chars().count() >= 4 {
        let query_grams = trigrams(&joined.replace(' ', ""));
        for row in fuzzy_candidates(conn, &query_grams, &filter_sql, &filter_args)? {
            if results.contains_key(&row.id) {
                continue;
            }
            let name = fold(&row.name);
            let fuzzy = match edit_match(&folded, &name, &fold(&row.dir)) {
                Some(score) => score,
                None => {
                    let sim = similarity(&query_grams, &name);
                    if sim < FUZZY_MIN_SIMILARITY {
                        continue;
                    }
                    12.0 * sim
                }
            };
            let score = fuzzy + boost(&row, now);
            results.insert(
                row.id,
                Scored {
                    row,
                    score,
                    in_text: false,
                },
            );
        }
    }

    let mut ranked: Vec<Scored> = results.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.row.modified_at.cmp(&a.row.modified_at))
            // Copies tie on both. Without a fixed order they could swap between two pages.
            .then_with(|| a.row.id.cmp(&b.row.id))
    });
    let total = ranked.len() as i64;
    let limit = q.limit.unwrap_or(200).clamp(1, 1000) as usize;
    let shown: Vec<Scored> = ranked
        .into_iter()
        .skip(offset as usize)
        .take(limit)
        .collect();
    // Passages are only worked out for the rows that are actually returned: each one means
    // inflating and re-reading that document's text.
    let with_text: Vec<i64> = shown
        .iter()
        .filter(|s| s.in_text)
        .map(|s| s.row.id)
        .collect();
    let mut passages = match &content_expr {
        Some(expr) => snippets(conn, expr, &with_text)?,
        None => HashMap::new(),
    };
    let mut items: Vec<FileRow> = shown
        .into_iter()
        .map(|mut s| {
            s.row.snippet = passages.remove(&s.row.id);
            s.row
        })
        .collect();
    attach_tags(conn, &mut items)?;
    Ok(Page {
        total,
        capped,
        offset,
        items,
    })
}

fn exact_candidates(
    conn: &Connection,
    terms: &[String],
    filter_sql: &str,
    filter_args: &[Value],
) -> AppResult<Vec<FileRow>> {
    let (long, short): (Vec<&String>, Vec<&String>) =
        terms.iter().partition(|t| fold(t).chars().count() >= 3);
    let mut args: Vec<Value> = Vec::new();
    let mut conds = Vec::new();
    let (from, best_first) = if long.is_empty() {
        ("files f", "f.modified_at DESC")
    } else {
        let phrases: Vec<String> = long.iter().map(|t| fts_phrase(t)).collect();
        conds.push("files_fts MATCH ?");
        args.push(Value::Text(phrases.join(" AND ")));
        (
            "files_fts JOIN files f ON f.id = files_fts.rowid",
            "bm25(files_fts, 10.0, 1.0)",
        )
    };
    for t in short {
        conds.push("(pl_fold(f.name) LIKE ? ESCAPE '\\' OR pl_fold(f.dir) LIKE ? ESCAPE '\\')");
        let pattern = Value::Text(format!("%{}%", like_escape(&fold(t))));
        args.extend([pattern.clone(), pattern]);
    }
    args.extend_from_slice(filter_args);
    // A document named exactly like the query must make the cut, however many others match.
    args.push(Value::Text(format!("{}.%", like_escape(&terms.join(" ")))));
    let sql = format!(
        "SELECT {FILE_COLUMNS} FROM {from} WHERE {}{filter_sql}
         ORDER BY f.name LIKE ? ESCAPE '\\' DESC, {best_first} LIMIT {MAX_CANDIDATES}",
        conds.join(" AND ")
    );
    query_rows(conn, &sql, &args)
}

/// FTS5 query for documents whose text contains every term. Terms of 3+ characters match as the
/// start of a word ("invoic" finds "invoices"), shorter ones as a whole word: nearly everything
/// contains some word that starts with "re". Terms without a letter or digit ("-", "&") are
/// left out, and `None` means there is nothing worth looking for.
fn content_expr(terms: &[String]) -> Option<String> {
    let words: Vec<&String> = terms
        .iter()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .collect();
    let enough = words.iter().any(|t| t.chars().count() >= 2);
    enough.then(|| {
        let phrases: Vec<String> = words
            .iter()
            .map(|t| {
                let prefix = if t.chars().count() >= 3 { "*" } else { "" };
                format!("{}{prefix}", fts_phrase(t))
            })
            .collect();
        phrases.join(" AND ")
    })
}

/// Documents whose text matches `expr`, best first. Ranking reads only the index, never the
/// stored text.
fn content_candidates(
    conn: &Connection,
    expr: &str,
    filter_sql: &str,
    filter_args: &[Value],
) -> AppResult<Vec<FileRow>> {
    let mut args = vec![Value::Text(expr.to_string())];
    args.extend_from_slice(filter_args);
    let sql = format!(
        "SELECT {FILE_COLUMNS}
         FROM content_fts JOIN files f ON f.id = content_fts.rowid
         WHERE content_fts MATCH ?{filter_sql}
         ORDER BY content_fts.rank LIMIT {MAX_CONTENT}"
    );
    query_rows(conn, &sql, &args)
}

/// A short passage around the match for each of `ids`, matched words wrapped in U+0002 … U+0003.
fn snippets(conn: &Connection, expr: &str, ids: &[i64]) -> AppResult<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    // `+rowid` keeps the id list out of the query plan: the words are matched once and the
    // rows filtered, instead of the whole match being run again for every id.
    let sql = format!(
        "SELECT rowid, snippet(content_fts, 0, char(2), char(3), '…', 14)
         FROM content_fts WHERE content_fts MATCH ? AND +rowid IN ({placeholders})"
    );
    let mut args = vec![Value::Text(expr.to_string())];
    args.extend(ids.iter().map(|id| Value::Integer(*id)));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn fuzzy_candidates(
    conn: &Connection,
    query_grams: &HashSet<String>,
    filter_sql: &str,
    filter_args: &[Value],
) -> AppResult<Vec<FileRow>> {
    if query_grams.is_empty() {
        return Ok(Vec::new());
    }
    let expr = format!(
        "name : ({})",
        query_grams
            .iter()
            .map(|g| fts_phrase(g))
            .collect::<Vec<_>>()
            .join(" OR ")
    );
    let mut args = vec![Value::Text(expr)];
    args.extend_from_slice(filter_args);
    let sql = format!(
        "SELECT {FILE_COLUMNS} FROM files_fts JOIN files f ON f.id = files_fts.rowid
         WHERE files_fts MATCH ?{filter_sql}
         ORDER BY bm25(files_fts) LIMIT {MAX_CANDIDATES}"
    );
    query_rows(conn, &sql, &args)
}

fn query_rows(conn: &Connection, sql: &str, args: &[Value]) -> AppResult<Vec<FileRow>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), FileRow::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How well `needle` fits into `text` at its best occurrence, or `None` if it isn't there:
/// whether it starts a word ("inv" in "March Invoice"), and whether it is a whole one.
fn fit(text: &str, needle: &str) -> Option<(bool, bool)> {
    let is_edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
    text.match_indices(needle)
        .map(|(at, found)| {
            let starts = is_edge(text[..at].chars().next_back());
            let ends = is_edge(text[at + found.len()..].chars().next());
            (starts, starts && ends)
        })
        .max()
}

/// Names use `_`, `-` and `.` where people type a space.
fn spaced(name: &str) -> String {
    name.replace(['_', '-', '.'], " ")
}

/// Relevance of an exact match, or `None` if some of the (folded) terms is missing entirely.
fn exact_score(row: &FileRow, terms: &[String]) -> Option<f64> {
    let name = fold(&row.name);
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
    let dir = fold(&row.dir);

    let mut score = 0.0;
    let mut all_in_name = true;
    for t in terms {
        if let Some((starts_word, _)) = fit(&name, t) {
            score += if starts_word { 13.0 } else { 8.0 };
        } else if dir.contains(t.as_str()) {
            all_in_name = false;
            score += 3.0;
        } else {
            return None;
        }
    }

    let phrase = spaced(&terms.join(" "));
    let spaced_name = spaced(&name);
    if phrase == spaced(stem) || phrase == spaced_name {
        score += 100.0;
    } else if let Some((_, whole_word)) = fit(&spaced_name, &phrase) {
        score += if spaced_name.starts_with(&phrase) {
            60.0
        } else {
            40.0
        };
        if whole_word {
            score += 25.0; // "tax": "Income Tax" before "Taxi receipt"
        }
    } else if all_in_name {
        score += 25.0;
    }
    // Among equals, prefer shorter names (closer to what was typed).
    score -= (name.len() as f64 / 20.0).min(5.0);
    Some(score)
}

/// Small nudges so the file you are most likely after wins ties.
fn boost(row: &FileRow, now: i64) -> f64 {
    const DAY: i64 = 86_400_000;
    let mut b = 0.0;
    if let Some(m) = row.modified_at {
        let days = (now - m) / DAY;
        b += match days {
            ..=7 => 8.0,
            8..=30 => 5.0,
            31..=365 => 2.0,
            _ => 0.0,
        };
    }
    if row.is_favourite {
        b += 15.0;
    }
    b += (row.open_count.min(10) as f64) * 1.5;
    if row.last_opened_at.is_some_and(|t| now - t < 7 * DAY) {
        b += 5.0;
    }
    b
}

fn trigrams(s: &str) -> HashSet<String> {
    let chars: Vec<char> = s.chars().collect();
    chars.windows(3).map(|w| w.iter().collect()).collect()
}

/// Fraction of the query's trigrams that also occur in `name`.
fn similarity(query_grams: &HashSet<String>, name: &str) -> f64 {
    if query_grams.is_empty() {
        return 0.0;
    }
    let name_grams = trigrams(name);
    let shared = query_grams.intersection(&name_grams).count();
    shared as f64 / query_grams.len() as f64
}

/// Typos allowed in a word of this length.
fn allowed_typos(len: usize) -> usize {
    match len {
        0..=4 => 0,
        5..=8 => 1,
        _ => 2,
    }
}

/// Every term must be within a small edit distance of some word in the name, singular or plural,
/// or contained in the name or folder. Returns a score that shrinks with the number of typos.
fn edit_match(terms: &[String], name: &str, dir: &str) -> Option<f64> {
    let mut words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let singular: Vec<&str> = words.iter().filter_map(|w| w.strip_suffix('s')).collect();
    words.extend(singular);
    let words: Vec<Vec<char>> = words.iter().map(|w| w.chars().collect()).collect();
    let mut typos = 0;
    for t in terms {
        if name.contains(t.as_str()) || dir.contains(t.as_str()) {
            continue;
        }
        let term: Vec<char> = t.chars().collect();
        let allowed = allowed_typos(term.len());
        let best = words
            .iter()
            .filter_map(|w| osa_distance(&term, w, allowed))
            .min()?;
        typos += best;
    }
    Some(15.0 - 4.0 * typos as f64)
}

/// Optimal-string-alignment distance (edits + adjacent swaps), or `None` if above `max`.
fn osa_distance(a: &[char], b: &[char], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    (d[n][m] <= max).then_some(d[n][m])
}

/// Quotes a term as an FTS5 phrase so user input can never be parsed as query syntax.
fn fts_phrase(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

fn like_escape(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::files::{insert_batch, FileRecord};
    use crate::db::{roots, Db};

    fn db_with(names: &[(&str, &str)]) -> (tempfile::TempDir, Db) {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("s.db")).unwrap();
        {
            let mut conn = db.writer();
            let root = roots::add_root(&mut conn, "D:\\").unwrap();
            let records: Vec<FileRecord> = names
                .iter()
                .map(|(dir, name)| FileRecord {
                    path: format!("{dir}\\{name}"),
                    name: name.to_string(),
                    ext: name.rsplit_once('.').unwrap().1.to_lowercase(),
                    kind: "pdf",
                    dir: dir.to_string(),
                    size: 10,
                    created_at: None,
                    modified_at: Some(0),
                })
                .collect();
            let tx = conn.transaction().unwrap();
            insert_batch(&tx, root.id, 0, &records).unwrap();
            tx.commit().unwrap();
        }
        (tmp, db)
    }

    fn find(db: &Db, text: &str) -> Vec<String> {
        search(
            &db.reader(),
            &SearchQuery {
                text: text.into(),
                ..Default::default()
            },
        )
        .unwrap()
        .items
        .into_iter()
        .map(|r| r.name)
        .collect()
    }

    fn sample() -> (tempfile::TempDir, Db) {
        db_with(&[
            ("D:\\Work\\Acme", "Invoice March 2024.pdf"),
            ("D:\\Work\\Acme", "Proposal v3.docx"),
            ("D:\\Personal", "Resume.pdf"),
            ("D:\\Personal\\Tax", "ITR acknowledgement.pdf"),
            ("D:\\Work", "invoice.pdf"),
            ("D:\\Study", "DBMS CV notes.pdf"),
        ])
    }

    #[test]
    fn exact_name_ranks_first() {
        let (_t, db) = sample();
        assert_eq!(
            find(&db, "invoice"),
            ["invoice.pdf", "Invoice March 2024.pdf"]
        );
    }

    #[test]
    fn substring_and_multi_term() {
        let (_t, db) = sample();
        assert_eq!(find(&db, "voic mar"), ["Invoice March 2024.pdf"]);
    }

    #[test]
    fn folder_names_match_too() {
        let (_t, db) = sample();
        let hits = find(&db, "acme");
        assert_eq!(hits.len(), 2);
        assert_eq!(find(&db, "tax"), ["ITR acknowledgement.pdf"]);
    }

    #[test]
    fn short_terms_use_like() {
        let (_t, db) = sample();
        assert_eq!(find(&db, "cv"), ["DBMS CV notes.pdf"]);
        assert_eq!(find(&db, "v3"), ["Proposal v3.docx"]);
    }

    #[test]
    fn typos_are_tolerated() {
        let (_t, db) = sample();
        assert!(find(&db, "invocie").contains(&"invoice.pdf".to_string()));
        assert_eq!(find(&db, "resumee"), ["Resume.pdf"]);
    }

    #[test]
    fn typos_in_plurals_and_next_to_a_folder_name() {
        let (_t, db) = db_with(&[
            (r"D:\Acme", "Invoices 2024.pdf"),
            (r"D:\Bank", "Bank statements.pdf"),
            (r"D:\Garden", "Planning.pdf"),
        ]);
        assert_eq!(find(&db, "invocie"), ["Invoices 2024.pdf"]);
        assert_eq!(find(&db, "statment"), ["Bank statements.pdf"]);
        assert_eq!(find(&db, "acme invocie"), ["Invoices 2024.pdf"]);
        assert!(find(&db, "plant").is_empty());
    }

    #[test]
    fn accents_do_not_matter() {
        let (_t, db) = db_with(&[
            (r"D:\Köln", "Résumé 2024.pdf"),
            (r"D:\Work", "Re\u{301}sume\u{301} old.pdf"), // as macOS writes them
            (r"D:\Work", "हिन्दी नोट्स.pdf"),
            (r"D:\Work", "né.pdf"),
        ]);
        assert_eq!(find(&db, "resume").len(), 2);
        assert_eq!(find(&db, "RÉSUMÉ").len(), 2);
        assert_eq!(find(&db, "koln"), ["Résumé 2024.pdf"]);
        assert_eq!(find(&db, "resmue 2024"), ["Résumé 2024.pdf"]);
        assert_eq!(find(&db, "हिन्दी"), ["हिन्दी नोट्स.pdf"]);
        assert_eq!(find(&db, "né"), ["né.pdf"]);
        assert_eq!(find(&db, "ne"), ["né.pdf"]);
        assert_ne!(fold("की"), fold("क")); // a vowel sign is not an accent
    }

    #[test]
    fn whole_words_and_full_names_rank_first() {
        let names = [
            "Taxi receipt.pdf",
            "Syntax guide.pdf",
            "Income Tax 2024.pdf",
            "CVS pharmacy bill.pdf",
            "Harsh CV.pdf",
            "invoice.pdf.docx",
            "Old invoice.pdf",
            "invoice.pdf",
            "Draft of annual report comments.pdf",
            "annual_report.pdf",
            "Smart art.pdf",
            "Smartphone.pdf",
        ];
        let (_t, db) = db_with(&names.map(|n| (r"D:\Docs", n)));
        for (query, best) in [
            ("tax", "Income Tax 2024.pdf"),
            ("cv", "Harsh CV.pdf"),
            ("invoice.pdf", "invoice.pdf"),
            ("annual report", "annual_report.pdf"),
            ("art", "Smart art.pdf"),
        ] {
            assert_eq!(find(&db, query)[0], best, "searching {query}");
        }
    }

    #[test]
    fn the_exact_name_survives_the_candidate_limit() {
        let many: Vec<String> = (0..2_100).map(|i| format!("report hr {i}.pdf")).collect();
        let mut names = vec![(
            r"D:\A long folder name\with more inside\of it",
            "Report.pdf",
        )];
        names.push((r"D:\Old", "HR.pdf"));
        names.extend(many.iter().map(|n| (r"D:\Reports\hr", n.as_str())));
        let (_t, db) = db_with(&names);
        assert_eq!(find(&db, "report")[0], "Report.pdf");
        assert_eq!(find(&db, "hr")[0], "HR.pdf");
        let query = SearchQuery {
            text: "report".into(),
            ..Default::default()
        };
        assert!(search(&db.reader(), &query).unwrap().capped);
    }

    #[test]
    fn short_words_and_symbols_do_not_stop_the_text_search() {
        let (_t, db) = sample();
        let id: i64 = db
            .reader()
            .query_row("SELECT id FROM files WHERE name = 'Resume.pdf'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let text = "Notes on type 2 diabetes, salt & pepper";
        crate::db::text::set(&db.writer(), id, Some(text)).unwrap();
        for query in [
            "type 2 diabetes",
            "salt & pepper",
            "salt -- pepper",
            "on diab",
        ] {
            assert_eq!(find(&db, query), ["Resume.pdf"], "searching {query}");
        }
        assert!(find(&db, "type 3 diabetes").is_empty());
        assert_eq!(content_expr(&["&".into(), "b".into()]), None);
    }

    #[test]
    fn edit_distance_counts_swaps_as_one() {
        let a: Vec<char> = "invocie".chars().collect();
        let b: Vec<char> = "invoice".chars().collect();
        assert_eq!(osa_distance(&a, &b, 2), Some(1));
        assert_eq!(
            osa_distance(&a, &"budget".chars().collect::<Vec<_>>(), 2),
            None
        );
    }

    #[test]
    fn typo_matching_is_not_too_loose() {
        let (_t, db) = db_with(&[
            (r"D:\Papers", "Voice assistants survey.pdf"),
            (r"D:\Papers", "Consumer trust.pdf"),
            (r"D:\Me", "Resume.pdf"),
        ]);
        assert!(find(&db, "invoice").is_empty());
        assert_eq!(find(&db, "resume"), ["Resume.pdf"]);
    }

    #[test]
    fn finds_text_inside_documents_with_a_snippet() {
        let (_t, db) = sample();
        {
            let conn = db.writer();
            let id: i64 = conn
                .query_row("SELECT id FROM files WHERE name = 'Resume.pdf'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            crate::db::text::set(
                &conn,
                id,
                Some("Experienced engineer. Built a quarterly forecasting model."),
            )
            .unwrap();
        }
        let page = search(
            &db.reader(),
            &SearchQuery {
                text: "quarter forecast".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].name, "Resume.pdf");
        let snippet = page.items[0].snippet.as_deref().unwrap();
        assert!(snippet.contains("\u{2}quarterly\u{3}"), "{snippet}");
    }

    #[test]
    fn query_syntax_is_inert() {
        let (_t, db) = sample();
        assert!(find(&db, "\"OR* NEAR(").is_empty());
        assert!(find(&db, "100%").is_empty());
    }
}
