use std::collections::HashSet;
use std::sync::Mutex;

use postgres::{Client, NoTls};

use crate::db::{
    category_from_str, category_to_str, compute_change_fingerprint, escape_like_pattern,
    format_from_str, kind_from_str, kind_to_str, matches_text_filter, ChangeQuery, FileQuery,
    IndexedChange, IndexedFileVersion, MetadataStore,
};
use crate::diff::CommitChangeLog;
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::model::{Commit, Tree};

/// Built-in PostgreSQL [`MetadataStore`] backend (enable Cargo feature `postgres`).
///
/// Connects using a standard PostgreSQL URI (e.g. `"postgres://user:pass@localhost:5432/deltascribe"`).
pub struct PostgresStore {
    client: Mutex<Client>,
}

impl PostgresStore {
    /// Connect to a PostgreSQL server and initialize the `deltascribe` metadata schema.
    pub fn connect(connection_url: &str) -> Result<Self> {
        let client = Client::connect(connection_url, NoTls).map_err(pg_err)?;
        let store = Self {
            client: Mutex::new(client),
        };
        store.init_schema()?;
        Ok(store)
    }
}

impl MetadataStore for PostgresStore {
    fn backend_name(&self) -> &str {
        "postgres"
    }

    fn init_schema(&self) -> Result<()> {
        let mut client = self.client.lock().map_err(lock_err)?;
        client
            .batch_execute(
                "
                CREATE TABLE IF NOT EXISTS ds_commits (
                    commit_id    TEXT PRIMARY KEY,
                    tree_id      TEXT NOT NULL,
                    parent_id    TEXT,
                    author       TEXT NOT NULL,
                    timestamp    BIGINT NOT NULL,
                    message      TEXT NOT NULL,
                    changelog_id TEXT
                );

                CREATE TABLE IF NOT EXISTS ds_document_versions (
                    commit_id   TEXT NOT NULL,
                    path        TEXT NOT NULL,
                    format      TEXT NOT NULL,
                    snapshot_id TEXT NOT NULL,
                    file_hash   TEXT NOT NULL,
                    file_size   BIGINT NOT NULL,
                    kind        TEXT NOT NULL,
                    PRIMARY KEY (commit_id, path)
                );

                CREATE TABLE IF NOT EXISTS ds_semantic_changes (
                    id         BIGSERIAL PRIMARY KEY,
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
            .map_err(pg_err)?;
        Ok(())
    }

    fn record_commit(
        &self,
        commit_id: ObjectId,
        commit: &Commit,
        tree: &Tree,
        changelog: &CommitChangeLog,
    ) -> Result<()> {
        let mut client = self.client.lock().map_err(lock_err)?;
        let mut tx = client.transaction().map_err(pg_err)?;

        let cid = commit_id.to_hex();
        let tree_hex = commit.tree_id.to_hex();
        let parent_hex = commit.parents.first().map(|p| p.to_hex());
        let cl_hex = commit.changelog_id.map(|c| c.to_hex());
        let ts = commit.timestamp as i64;

        tx.execute(
            "INSERT INTO ds_commits
             (commit_id, tree_id, parent_id, author, timestamp, message, changelog_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (commit_id) DO UPDATE SET
               tree_id = EXCLUDED.tree_id,
               parent_id = EXCLUDED.parent_id,
               author = EXCLUDED.author,
               timestamp = EXCLUDED.timestamp,
               message = EXCLUDED.message,
               changelog_id = EXCLUDED.changelog_id",
            &[
                &cid,
                &tree_hex,
                &parent_hex,
                &commit.author,
                &ts,
                &commit.message,
                &cl_hex,
            ],
        )
        .map_err(pg_err)?;

        tx.execute(
            "DELETE FROM ds_document_versions WHERE commit_id = $1",
            &[&cid],
        )
        .map_err(pg_err)?;
        tx.execute(
            "DELETE FROM ds_semantic_changes WHERE commit_id = $1",
            &[&cid],
        )
        .map_err(pg_err)?;

        for file in &changelog.files {
            let fmt_str = file.format.as_str();
            let kind_str = kind_to_str(&file.kind);

            if let Some(entry) = tree.entries.get(&file.path) {
                let snap_hex = entry.snapshot_id.to_hex();
                let hash_hex = entry.file_hash.to_hex();
                let fsize = entry.file_size as i64;
                tx.execute(
                    "INSERT INTO ds_document_versions
                     (commit_id, path, format, snapshot_id, file_hash, file_size, kind)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    &[&cid, &file.path, &fmt_str, &snap_hex, &hash_hex, &fsize, &kind_str],
                )
                .map_err(pg_err)?;
            } else {
                let zero = 0i64;
                tx.execute(
                    "INSERT INTO ds_document_versions
                     (commit_id, path, format, snapshot_id, file_hash, file_size, kind)
                     VALUES ($1, $2, $3, '', '', $4, $5)",
                    &[&cid, &file.path, &fmt_str, &zero, &kind_str],
                )
                .map_err(pg_err)?;
            }

            if let Some(doc_diff) = &file.document_diff {
                for ch in &doc_diff.changes {
                    let hunks_json = serde_json::to_string(&ch.hunks)?;
                    let ch_kind = kind_to_str(&ch.kind);
                    let ch_cat = category_to_str(&ch.category);
                    let page_i32 = ch.page.map(|p| p as i32);
                    tx.execute(
                        "INSERT INTO ds_semantic_changes
                         (commit_id, path, format, location, kind, category, section, page, summary, hunks_json)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                        &[
                            &cid,
                            &file.path,
                            &fmt_str,
                            &ch.location,
                            &ch_kind,
                            &ch_cat,
                            &ch.section,
                            &page_i32,
                            &ch.summary,
                            &hunks_json,
                        ],
                    )
                    .map_err(pg_err)?;
                }
            } else {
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
                     VALUES ($1, $2, $3, $4, $5, 'container', NULL, NULL, $6, '[]')",
                    &[&cid, &file.path, &fmt_str, &file.path, &kind_str, &summary],
                )
                .map_err(pg_err)?;
            }
        }

        tx.commit().map_err(pg_err)?;
        Ok(())
    }

    fn upsert_ref(&self, ref_name: &str, commit_id: ObjectId) -> Result<()> {
        let mut client = self.client.lock().map_err(lock_err)?;
        let cid = commit_id.to_hex();
        client
            .execute(
                "INSERT INTO ds_refs (ref_name, commit_id) VALUES ($1, $2)
                 ON CONFLICT (ref_name) DO UPDATE SET commit_id = EXCLUDED.commit_id",
                &[&ref_name, &cid],
            )
            .map_err(pg_err)?;
        Ok(())
    }

    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        let mut client = self.client.lock().map_err(lock_err)?;
        client
            .execute("DELETE FROM ds_refs WHERE ref_name = $1", &[&ref_name])
            .map_err(pg_err)?;
        Ok(())
    }

    fn query_changes(&self, filter: &ChangeQuery) -> Result<Vec<IndexedChange>> {
        let mut client = self.client.lock().map_err(lock_err)?;
        let mut sql = String::from(
            "SELECT sc.commit_id, c.author, c.timestamp, c.message,
                    sc.path, sc.format, sc.location, sc.kind, sc.category,
                    sc.section, sc.page, sc.summary, sc.hunks_json
             FROM ds_semantic_changes sc
             JOIN ds_commits c ON sc.commit_id = c.commit_id
             WHERE 1=1",
        );

        let mut params_owned: Vec<Box<dyn postgres::types::ToSql + Sync>> = Vec::new();
        let mut idx = 1usize;

        if let Some(path) = &filter.path {
            sql.push_str(&format!(" AND sc.path = ${idx}"));
            params_owned.push(Box::new(path.clone()));
            idx += 1;
        }
        if let Some(sub) = &filter.path_contains {
            sql.push_str(&format!(" AND LOWER(sc.path) LIKE ${idx} ESCAPE '\\'"));
            params_owned.push(Box::new(format!(
                "%{}%",
                escape_like_pattern(&sub.to_ascii_lowercase())
            )));
            idx += 1;
        }
        if let Some(cat) = &filter.category {
            sql.push_str(&format!(" AND sc.category = ${idx}"));
            params_owned.push(Box::new(category_to_str(cat).to_string()));
            idx += 1;
        }
        if let Some(kind) = &filter.kind {
            sql.push_str(&format!(" AND sc.kind = ${idx}"));
            params_owned.push(Box::new(kind_to_str(kind).to_string()));
            idx += 1;
        }
        if let Some(section) = &filter.section {
            sql.push_str(&format!(" AND sc.section = ${idx}"));
            params_owned.push(Box::new(section.clone()));
            idx += 1;
        }
        if let Some(page) = filter.page {
            sql.push_str(&format!(" AND sc.page = ${idx}"));
            params_owned.push(Box::new(page as i32));
            idx += 1;
        }
        if let Some(author) = &filter.author {
            sql.push_str(&format!(" AND c.author = ${idx}"));
            params_owned.push(Box::new(author.clone()));
            idx += 1;
        }
        if let Some(since) = filter.since {
            sql.push_str(&format!(" AND c.timestamp >= ${idx}"));
            params_owned.push(Box::new(since as i64));
            idx += 1;
        }
        if let Some(until) = filter.until {
            sql.push_str(&format!(" AND c.timestamp <= ${idx}"));
            params_owned.push(Box::new(until as i64));
            idx += 1;
        }
        if let Some(text) = &filter.text_contains {
            let pattern = format!("%{}%", escape_like_pattern(&text.to_ascii_lowercase()));
            sql.push_str(&format!(
                " AND (LOWER(sc.summary) LIKE ${idx} ESCAPE '\\' OR LOWER(sc.location) LIKE ${} ESCAPE '\\' OR LOWER(sc.hunks_json) LIKE ${} ESCAPE '\\')",
                idx + 1,
                idx + 2
            ));
            params_owned.push(Box::new(pattern.clone()));
            params_owned.push(Box::new(pattern.clone()));
            params_owned.push(Box::new(pattern));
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

        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            params_owned.iter().map(|b| b.as_ref()).collect();
        let rows = client.query(&sql, &param_refs).map_err(pg_err)?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let cid_hex: String = row.get(0);
            let author: String = row.get(1);
            let ts: i64 = row.get(2);
            let message: String = row.get(3);
            let path: String = row.get(4);
            let format_s: String = row.get(5);
            let location: String = row.get(6);
            let kind_s: String = row.get(7);
            let cat_s: String = row.get(8);
            let section: Option<String> = row.get(9);
            let page: Option<i32> = row.get(10);
            let summary: String = row.get(11);
            let hunks_json: String = row.get(12);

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
        let mut client = self.client.lock().map_err(lock_err)?;
        let mut sql = String::from(
            "SELECT dv.commit_id, c.author, c.timestamp, c.message,
                    dv.path, dv.format, dv.snapshot_id, dv.file_hash, dv.file_size, dv.kind
             FROM ds_document_versions dv
             JOIN ds_commits c ON dv.commit_id = c.commit_id
             WHERE 1=1",
        );

        let mut params_owned: Vec<Box<dyn postgres::types::ToSql + Sync>> = Vec::new();
        let mut idx = 1usize;

        if let Some(path) = &filter.path {
            sql.push_str(&format!(" AND dv.path = ${idx}"));
            params_owned.push(Box::new(path.clone()));
            idx += 1;
        }
        if let Some(sub) = &filter.path_contains {
            sql.push_str(&format!(" AND LOWER(dv.path) LIKE ${idx}"));
            params_owned.push(Box::new(format!("%{}%", sub.to_ascii_lowercase())));
            idx += 1;
        }
        if let Some(fmt) = &filter.format {
            sql.push_str(&format!(" AND dv.format = ${idx}"));
            params_owned.push(Box::new(fmt.as_str().to_string()));
            idx += 1;
        }
        if let Some(fh) = &filter.file_hash {
            sql.push_str(&format!(" AND LOWER(dv.file_hash) LIKE ${idx}"));
            params_owned.push(Box::new(format!("{}%", fh.trim().to_ascii_lowercase())));
            idx += 1;
        }
        if let Some(sid) = &filter.snapshot_id {
            sql.push_str(&format!(" AND LOWER(dv.snapshot_id) LIKE ${idx}"));
            params_owned.push(Box::new(format!("{}%", sid.trim().to_ascii_lowercase())));
            idx += 1;
        }
        if let Some(author) = &filter.author {
            sql.push_str(&format!(" AND c.author = ${idx}"));
            params_owned.push(Box::new(author.clone()));
            idx += 1;
        }
        if let Some(since) = filter.since {
            sql.push_str(&format!(" AND c.timestamp >= ${idx}"));
            params_owned.push(Box::new(since as i64));
            idx += 1;
        }
        if let Some(until) = filter.until {
            sql.push_str(&format!(" AND c.timestamp <= ${idx}"));
            params_owned.push(Box::new(until as i64));
        }

        if filter.ascending {
            sql.push_str(" ORDER BY c.timestamp ASC");
        } else {
            sql.push_str(" ORDER BY c.timestamp DESC");
        }
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            params_owned.iter().map(|b| b.as_ref()).collect();
        let rows = client.query(&sql, &param_refs).map_err(pg_err)?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let cid_hex: String = row.get(0);
            let author: String = row.get(1);
            let ts: i64 = row.get(2);
            let message: String = row.get(3);
            let path: String = row.get(4);
            let format_s: String = row.get(5);
            let snapshot_id: String = row.get(6);
            let file_hash: String = row.get(7);
            let file_size: i64 = row.get(8);
            let kind_s: String = row.get(9);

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
        let mut client = self.client.lock().map_err(lock_err)?;
        let rows = client
            .query("SELECT commit_id FROM ds_commits", &[])
            .map_err(pg_err)?;
        let reachable_hex: HashSet<String> =
            reachable_commits.iter().map(|id| id.to_hex()).collect();
        let to_delete: Vec<String> = rows
            .into_iter()
            .map(|r| r.get::<_, String>(0))
            .filter(|cid| !reachable_hex.contains(cid))
            .collect();

        if to_delete.is_empty() {
            return Ok(0);
        }

        let mut tx = client.transaction().map_err(pg_err)?;
        for cid in &to_delete {
            tx.execute(
                "DELETE FROM ds_semantic_changes WHERE commit_id = $1",
                &[cid],
            )
            .map_err(pg_err)?;
            tx.execute(
                "DELETE FROM ds_document_versions WHERE commit_id = $1",
                &[cid],
            )
            .map_err(pg_err)?;
            tx.execute("DELETE FROM ds_commits WHERE commit_id = $1", &[cid])
                .map_err(pg_err)?;
        }
        tx.commit().map_err(pg_err)?;
        Ok(to_delete.len())
    }
}

fn pg_err(e: postgres::Error) -> DeltascribeError {
    DeltascribeError::Database {
        backend: "postgres".into(),
        message: e.to_string(),
    }
}

fn lock_err<T>(e: std::sync::PoisonError<T>) -> DeltascribeError {
    DeltascribeError::Database {
        backend: "postgres".into(),
        message: format!("client lock poisoned: {e}"),
    }
}
