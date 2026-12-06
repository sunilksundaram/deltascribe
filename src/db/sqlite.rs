use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, types::Value as SqlValue, Connection};

use crate::db::{
    category_from_str, category_to_str, compute_change_fingerprint, escape_like_pattern,
    format_from_str, kind_from_str, kind_to_str, matches_text_filter, ChangeQuery, FileQuery,
    IndexedChange, IndexedFileVersion, MetadataStore,
};
use crate::diff::CommitChangeLog;
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::model::{Commit, Tree};

/// Built-in SQLite3 [`MetadataStore`] backend (bundled SQLite — zero external setup).
///
/// Used by default at `.deltascribe/metadata.db`, or opened at any custom path / `in_memory()`.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Open or create a SQLite3 metadata database at `path` and initialize its schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path).map_err(db_err)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Create an in-memory SQLite3 metadata database (useful for ephemeral services & tests).
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(db_err)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }
}

impl MetadataStore for SqliteStore {
    fn backend_name(&self) -> &str {
        "sqlite3"
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(lock_err)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS ds_commits (
                commit_id    TEXT PRIMARY KEY,
                tree_id      TEXT NOT NULL,
                parent_id    TEXT,
                author       TEXT NOT NULL,
                timestamp    INTEGER NOT NULL,
                message      TEXT NOT NULL,
                changelog_id TEXT
            );

            CREATE TABLE IF NOT EXISTS ds_document_versions (
                commit_id   TEXT NOT NULL,
                path        TEXT NOT NULL,
                format      TEXT NOT NULL,
                snapshot_id TEXT NOT NULL,
                file_hash   TEXT NOT NULL,
                file_size   INTEGER NOT NULL,
                kind        TEXT NOT NULL,
                PRIMARY KEY (commit_id, path)
            );

            CREATE TABLE IF NOT EXISTS ds_semantic_changes (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                commit_id  TEXT NOT NULL,
                path       TEXT NOT NULL,
                format     TEXT NOT NULL,
                location   TEXT NOT NULL,
                kind       TEXT NOT NULL,
                category   TEXT NOT NULL,
                section    TEXT,
                page       INTEGER,
                summary    TEXT NOT NULL,
                hunks_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS ds_refs (
                ref_name  TEXT PRIMARY KEY,
                commit_id TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_ds_commits_author ON ds_commits(author);
            CREATE INDEX IF NOT EXISTS idx_ds_commits_ts ON ds_commits(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_ds_docs_hash ON ds_document_versions(file_hash);
            CREATE INDEX IF NOT EXISTS idx_ds_docs_path ON ds_document_versions(path);
            CREATE INDEX IF NOT EXISTS idx_ds_changes_commit ON ds_semantic_changes(commit_id);
            CREATE INDEX IF NOT EXISTS idx_ds_changes_path ON ds_semantic_changes(path);
            CREATE INDEX IF NOT EXISTS idx_ds_changes_cat ON ds_semantic_changes(category);
            CREATE INDEX IF NOT EXISTS idx_ds_changes_sec ON ds_semantic_changes(section);
            ",
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn record_commit(
        &self,
        commit_id: ObjectId,
        commit: &Commit,
        tree: &Tree,
        changelog: &CommitChangeLog,
    ) -> Result<()> {
        let mut conn = self.conn.lock().map_err(lock_err)?;
        let tx = conn.transaction().map_err(db_err)?;

        let cid = commit_id.to_hex();
        let parent_hex = commit.parents.first().map(|p| p.to_hex());
        let cl_hex = commit.changelog_id.map(|c| c.to_hex());

        tx.execute(
            "INSERT OR REPLACE INTO ds_commits
             (commit_id, tree_id, parent_id, author, timestamp, message, changelog_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                cid,
                commit.tree_id.to_hex(),
                parent_hex,
                commit.author,
                commit.timestamp as i64,
                commit.message,
                cl_hex,
            ],
        )
        .map_err(db_err)?;

        // Replace any previously indexed changes for this commit_id (idempotent reindex).
        tx.execute(
            "DELETE FROM ds_document_versions WHERE commit_id = ?1",
            params![cid],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM ds_semantic_changes WHERE commit_id = ?1",
            params![cid],
        )
        .map_err(db_err)?;

        for file in &changelog.files {
            if let Some(entry) = tree.entries.get(&file.path) {
                tx.execute(
                    "INSERT OR REPLACE INTO ds_document_versions
                     (commit_id, path, format, snapshot_id, file_hash, file_size, kind)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        cid,
                        file.path,
                        file.format.as_str(),
                        entry.snapshot_id.to_hex(),
                        entry.file_hash.to_hex(),
                        entry.file_size as i64,
                        kind_to_str(&file.kind),
                    ],
                )
                .map_err(db_err)?;
            } else {
                // Removed file
                tx.execute(
                    "INSERT OR REPLACE INTO ds_document_versions
                     (commit_id, path, format, snapshot_id, file_hash, file_size, kind)
                     VALUES (?1, ?2, ?3, '', '', 0, ?4)",
                    params![cid, file.path, file.format.as_str(), kind_to_str(&file.kind)],
                )
                .map_err(db_err)?;
            }

            if let Some(doc_diff) = &file.document_diff {
                for ch in &doc_diff.changes {
                    let hunks_json = serde_json::to_string(&ch.hunks)?;
                    tx.execute(
                        "INSERT INTO ds_semantic_changes
                         (commit_id, path, format, location, kind, category, section, page, summary, hunks_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            cid,
                            file.path,
                            file.format.as_str(),
                            ch.location,
                            kind_to_str(&ch.kind),
                            category_to_str(&ch.category),
                            ch.section,
                            ch.page.map(|p| p as i64),
                            ch.summary,
                            hunks_json,
                        ],
                    )
                    .map_err(db_err)?;
                }
            } else {
                // File-level add/remove entry so query_changes also sees newly added/deleted files
                let summary = match file.kind {
                    crate::diff::ChangeKind::Added => {
                        format!("Added file '{}' ({} bytes)", file.path, file.new_size.unwrap_or(0))
                    }
                    crate::diff::ChangeKind::Removed => format!("Removed file '{}'", file.path),
                    crate::diff::ChangeKind::Modified => format!("Modified file '{}'", file.path),
                };
                tx.execute(
                    "INSERT INTO ds_semantic_changes
                     (commit_id, path, format, location, kind, category, section, page, summary, hunks_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'container', NULL, NULL, ?6, '[]')",
                    params![
                        cid,
                        file.path,
                        file.format.as_str(),
                        file.path,
                        kind_to_str(&file.kind),
                        summary,
                    ],
                )
                .map_err(db_err)?;
            }
        }

        tx.commit().map_err(db_err)?;
        Ok(())
    }

    fn upsert_ref(&self, ref_name: &str, commit_id: ObjectId) -> Result<()> {
        let conn = self.conn.lock().map_err(lock_err)?;
        conn.execute(
            "INSERT OR REPLACE INTO ds_refs (ref_name, commit_id) VALUES (?1, ?2)",
            params![ref_name, commit_id.to_hex()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(lock_err)?;
        conn.execute("DELETE FROM ds_refs WHERE ref_name = ?1", params![ref_name])
            .map_err(db_err)?;
        Ok(())
    }

    fn query_changes(&self, filter: &ChangeQuery) -> Result<Vec<IndexedChange>> {
        let conn = self.conn.lock().map_err(lock_err)?;
        let mut sql = String::from(
            "SELECT sc.commit_id, c.author, c.timestamp, c.message,
                    sc.path, sc.format, sc.location, sc.kind, sc.category,
                    sc.section, sc.page, sc.summary, sc.hunks_json
             FROM ds_semantic_changes sc
             JOIN ds_commits c ON sc.commit_id = c.commit_id
             WHERE 1=1",
        );
        let mut bind_vals: Vec<SqlValue> = Vec::new();

        if let Some(path) = &filter.path {
            sql.push_str(" AND sc.path = ?");
            bind_vals.push(SqlValue::Text(path.clone()));
        }
        if let Some(sub) = &filter.path_contains {
            sql.push_str(" AND LOWER(sc.path) LIKE ? ESCAPE '\\'");
            bind_vals.push(SqlValue::Text(format!(
                "%{}%",
                escape_like_pattern(&sub.to_ascii_lowercase())
            )));
        }
        if let Some(cat) = &filter.category {
            sql.push_str(" AND sc.category = ?");
            bind_vals.push(SqlValue::Text(category_to_str(cat).to_string()));
        }
        if let Some(kind) = &filter.kind {
            sql.push_str(" AND sc.kind = ?");
            bind_vals.push(SqlValue::Text(kind_to_str(kind).to_string()));
        }
        if let Some(section) = &filter.section {
            sql.push_str(" AND sc.section = ?");
            bind_vals.push(SqlValue::Text(section.clone()));
        }
        if let Some(page) = filter.page {
            sql.push_str(" AND sc.page = ?");
            bind_vals.push(SqlValue::Integer(page as i64));
        }
        if let Some(author) = &filter.author {
            sql.push_str(" AND c.author = ?");
            bind_vals.push(SqlValue::Text(author.clone()));
        }
        if let Some(since) = filter.since {
            sql.push_str(" AND c.timestamp >= ?");
            bind_vals.push(SqlValue::Integer(since as i64));
        }
        if let Some(until) = filter.until {
            sql.push_str(" AND c.timestamp <= ?");
            bind_vals.push(SqlValue::Integer(until as i64));
        }
        if let Some(text) = &filter.text_contains {
            let pattern = format!("%{}%", escape_like_pattern(&text.to_ascii_lowercase()));
            sql.push_str(
                " AND (LOWER(sc.summary) LIKE ? ESCAPE '\\' OR LOWER(sc.location) LIKE ? ESCAPE '\\' OR LOWER(sc.hunks_json) LIKE ? ESCAPE '\\')",
            );
            bind_vals.push(SqlValue::Text(pattern.clone()));
            bind_vals.push(SqlValue::Text(pattern.clone()));
            bind_vals.push(SqlValue::Text(pattern));
        }

        if filter.ascending {
            sql.push_str(" ORDER BY c.timestamp ASC, sc.id ASC");
        } else {
            sql.push_str(" ORDER BY c.timestamp DESC, sc.id DESC");
        }
        if filter.text_contains.is_none()
            && let Some(limit) = filter.limit
        {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        let needle_lower = filter
            .text_contains
            .as_ref()
            .map(|t| t.to_ascii_lowercase());

        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bind_vals), |row| {
                let cid_hex: String = row.get(0)?;
                let author: String = row.get(1)?;
                let ts: i64 = row.get(2)?;
                let message: String = row.get(3)?;
                let path: String = row.get(4)?;
                let format_s: String = row.get(5)?;
                let location: String = row.get(6)?;
                let kind_s: String = row.get(7)?;
                let cat_s: String = row.get(8)?;
                let section: Option<String> = row.get(9)?;
                let page: Option<i64> = row.get(10)?;
                let summary: String = row.get(11)?;
                let hunks_json: String = row.get(12)?;
                Ok((
                    cid_hex, author, ts, message, path, format_s, location, kind_s, cat_s,
                    section, page, summary, hunks_json,
                ))
            })
            .map_err(db_err)?;

        let mut out = Vec::new();
        for row in rows {
            let (
                cid_hex,
                author,
                ts,
                message,
                path,
                format_s,
                location,
                kind_s,
                cat_s,
                section,
                page,
                summary,
                hunks_json,
            ) = row.map_err(db_err)?;
            if let Some(ref needle) = needle_lower
                && !matches_text_filter(&summary, &location, &hunks_json, needle)
            {
                continue;
            }
            let fp = compute_change_fingerprint(&path, &location, &kind_s, &cat_s, &summary);
            out.push(IndexedChange {
                commit_id: ObjectId::from_hex(&cid_hex)?,
                author,
                timestamp: ts as u64,
                message,
                path,
                format: format_from_str(&format_s),
                location,
                kind: kind_from_str(&kind_s),
                category: category_from_str(&cat_s),
                section,
                page: page.map(|p| p as usize),
                summary,
                change_fingerprint: fp,
            });
            if let Some(limit) = filter.limit
                && out.len() >= limit
            {
                break;
            }
        }
        Ok(out)
    }

    fn query_files(&self, filter: &FileQuery) -> Result<Vec<IndexedFileVersion>> {
        let conn = self.conn.lock().map_err(lock_err)?;
        let mut sql = String::from(
            "SELECT dv.commit_id, c.author, c.timestamp, c.message,
                    dv.path, dv.format, dv.snapshot_id, dv.file_hash, dv.file_size, dv.kind
             FROM ds_document_versions dv
             JOIN ds_commits c ON dv.commit_id = c.commit_id
             WHERE 1=1",
        );
        let mut bind_vals: Vec<SqlValue> = Vec::new();

        if let Some(path) = &filter.path {
            sql.push_str(" AND dv.path = ?");
            bind_vals.push(SqlValue::Text(path.clone()));
        }
        if let Some(sub) = &filter.path_contains {
            sql.push_str(" AND LOWER(dv.path) LIKE ? ESCAPE '\\'");
            bind_vals.push(SqlValue::Text(format!(
                "%{}%",
                escape_like_pattern(&sub.to_ascii_lowercase())
            )));
        }
        if let Some(fmt) = &filter.format {
            sql.push_str(" AND dv.format = ?");
            bind_vals.push(SqlValue::Text(fmt.as_str().to_string()));
        }
        if let Some(fh) = &filter.file_hash {
            sql.push_str(" AND LOWER(dv.file_hash) LIKE ? ESCAPE '\\'");
            bind_vals.push(SqlValue::Text(format!(
                "{}%",
                escape_like_pattern(&fh.trim().to_ascii_lowercase())
            )));
        }
        if let Some(sid) = &filter.snapshot_id {
            sql.push_str(" AND LOWER(dv.snapshot_id) LIKE ? ESCAPE '\\'");
            bind_vals.push(SqlValue::Text(format!(
                "{}%",
                escape_like_pattern(&sid.trim().to_ascii_lowercase())
            )));
        }
        if let Some(author) = &filter.author {
            sql.push_str(" AND c.author = ?");
            bind_vals.push(SqlValue::Text(author.clone()));
        }
        if let Some(since) = filter.since {
            sql.push_str(" AND c.timestamp >= ?");
            bind_vals.push(SqlValue::Integer(since as i64));
        }
        if let Some(until) = filter.until {
            sql.push_str(" AND c.timestamp <= ?");
            bind_vals.push(SqlValue::Integer(until as i64));
        }

        if filter.ascending {
            sql.push_str(" ORDER BY c.timestamp ASC, dv.rowid ASC");
        } else {
            sql.push_str(" ORDER BY c.timestamp DESC, dv.rowid DESC");
        }
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bind_vals), |row| {
                let cid_hex: String = row.get(0)?;
                let author: String = row.get(1)?;
                let ts: i64 = row.get(2)?;
                let message: String = row.get(3)?;
                let path: String = row.get(4)?;
                let format_s: String = row.get(5)?;
                let snapshot_id: String = row.get(6)?;
                let file_hash: String = row.get(7)?;
                let file_size: i64 = row.get(8)?;
                let kind_s: String = row.get(9)?;
                Ok((
                    cid_hex, author, ts, message, path, format_s, snapshot_id, file_hash,
                    file_size, kind_s,
                ))
            })
            .map_err(db_err)?;

        let mut out = Vec::new();
        for row in rows {
            let (
                cid_hex,
                author,
                ts,
                message,
                path,
                format_s,
                snapshot_id,
                file_hash,
                file_size,
                kind_s,
            ) = row.map_err(db_err)?;
            out.push(IndexedFileVersion {
                commit_id: ObjectId::from_hex(&cid_hex)?,
                author,
                timestamp: ts as u64,
                message,
                path,
                format: format_from_str(&format_s),
                snapshot_id,
                file_hash,
                file_size: file_size as u64,
                kind: kind_from_str(&kind_s),
            });
        }
        Ok(out)
    }

    fn prune_unreachable(&self, reachable_commits: &HashSet<ObjectId>) -> Result<usize> {
        let mut conn = self.conn.lock().map_err(lock_err)?;
        let existing: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT commit_id FROM ds_commits")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?;
            let mut list = Vec::new();
            for r in rows {
                list.push(r.map_err(db_err)?);
            }
            list
        };

        let reachable_hex: HashSet<String> = reachable_commits.iter().map(|id| id.to_hex()).collect();
        let to_delete: Vec<String> = existing
            .into_iter()
            .filter(|cid| !reachable_hex.contains(cid))
            .collect();

        if to_delete.is_empty() {
            return Ok(0);
        }

        let tx = conn.transaction().map_err(db_err)?;
        for cid in &to_delete {
            tx.execute("DELETE FROM ds_semantic_changes WHERE commit_id = ?1", params![cid])
                .map_err(db_err)?;
            tx.execute("DELETE FROM ds_document_versions WHERE commit_id = ?1", params![cid])
                .map_err(db_err)?;
            tx.execute("DELETE FROM ds_commits WHERE commit_id = ?1", params![cid])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(to_delete.len())
    }
}

fn db_err(e: rusqlite::Error) -> DeltascribeError {
    DeltascribeError::Database {
        backend: "sqlite3".into(),
        message: e.to_string(),
    }
}

fn lock_err<T>(e: std::sync::PoisonError<T>) -> DeltascribeError {
    DeltascribeError::Database {
        backend: "sqlite3".into(),
        message: format!("connection lock poisoned: {e}"),
    }
}
