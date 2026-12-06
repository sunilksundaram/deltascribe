#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::diff::{ChangeCategory, ChangeKind, CommitChangeLog};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{Commit, DocumentFormat, Tree};

#[cfg(feature = "postgres")]
pub use postgres::PostgresStore;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;

/// Filter criteria for querying indexed semantic changes across commits and documents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeQuery {
    /// Filter by exact normalized repository file path (e.g. `"docs/spec.docx"`).
    pub path: Option<String>,
    /// Filter by case-insensitive substring of the file path (e.g. `"budget"` or `".pdf"`).
    pub path_contains: Option<String>,
    /// Filter by semantic category (e.g. `Section`, `Table`, `Image`, `Region`, `Cell`).
    pub category: Option<ChangeCategory>,
    /// Filter by change kind (`Added`, `Removed`, `Modified`).
    pub kind: Option<ChangeKind>,
    /// Filter by section/heading/sheet/layer name (exact match).
    pub section: Option<String>,
    /// Filter by 1-based page or slide number.
    pub page: Option<usize>,
    /// Filter by commit author.
    pub author: Option<String>,
    /// Case-insensitive substring search against change summary, location, and diff hunks.
    pub text_contains: Option<String>,
    /// Inclusive lower bound on commit Unix timestamp (UTC seconds).
    pub since: Option<u64>,
    /// Inclusive upper bound on commit Unix timestamp (UTC seconds).
    pub until: Option<u64>,
    /// When `true`, return results oldest-first (chronological); default `false` (newest-first).
    #[serde(default)]
    pub ascending: bool,
    /// Maximum number of results to return.
    pub limit: Option<usize>,
}

/// Filter criteria for searching indexed document versions and BLAKE3 fingerprints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileQuery {
    /// Filter by exact normalized file path.
    pub path: Option<String>,
    /// Filter by case-insensitive substring of the file path.
    pub path_contains: Option<String>,
    /// Filter by document format (e.g. `Docx`, `Pdf`, `Png`).
    pub format: Option<DocumentFormat>,
    /// Filter by exact or prefix BLAKE3 file fingerprint (hex).
    pub file_hash: Option<String>,
    /// Filter by exact or prefix snapshot `ObjectId` (hex).
    pub snapshot_id: Option<String>,
    /// Filter by commit author.
    pub author: Option<String>,
    /// Inclusive lower bound on commit Unix timestamp (UTC seconds).
    pub since: Option<u64>,
    /// Inclusive upper bound on commit Unix timestamp (UTC seconds).
    pub until: Option<u64>,
    /// When `true`, return results oldest-first (chronological); default `false` (newest-first).
    #[serde(default)]
    pub ascending: bool,
    /// Maximum number of results to return.
    pub limit: Option<usize>,
}

/// A single indexed document version row returned by [`MetadataStore::query_files`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFileVersion {
    pub commit_id: ObjectId,
    pub author: String,
    pub timestamp: u64,
    pub message: String,
    pub path: String,
    pub format: DocumentFormat,
    pub snapshot_id: String,
    pub file_hash: String,
    pub file_size: u64,
    pub kind: ChangeKind,
}

/// A single indexed semantic change row returned by [`MetadataStore::query_changes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedChange {
    pub commit_id: ObjectId,
    pub author: String,
    pub timestamp: u64,
    pub message: String,
    pub path: String,
    pub format: DocumentFormat,
    pub location: String,
    pub kind: ChangeKind,
    pub category: ChangeCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    pub summary: String,
    /// Deterministic BLAKE3 fingerprint of this specific change event.
    #[serde(default)]
    pub change_fingerprint: String,
}

/// Pluggable database backend for storing and querying repository commits,
/// document versions, refs, and structured semantic changes.
///
/// Built-in backends:
/// - **SQLite3** ([`SqliteStore`], enabled by default via the `sqlite` feature)
/// - **PostgreSQL** ([`PostgresStore`], enabled via the `postgres` feature)
/// - **No-op** ([`NoopMetadataStore`], disables external DB indexing)
///
/// Implement this trait to plug in any other database (MySQL, DuckDB, MongoDB,
/// DynamoDB, ClickHouse, BigQuery, etc.) via [`crate::Repository::with_metadata_store`].
pub trait MetadataStore: Send + Sync {
    /// Short identifier for this backend (e.g. `"sqlite3"`, `"postgres"`, `"duckdb"`).
    fn backend_name(&self) -> &str;

    /// Create required tables and indexes (must be idempotent).
    fn init_schema(&self) -> Result<()>;

    /// Persist a commit, its tree entries, and its structured changelog.
    fn record_commit(
        &self,
        commit_id: ObjectId,
        commit: &Commit,
        tree: &Tree,
        changelog: &CommitChangeLog,
    ) -> Result<()>;

    /// Record or update a branch or tag ref pointing to `commit_id`.
    fn upsert_ref(&self, ref_name: &str, commit_id: ObjectId) -> Result<()>;

    /// Delete a branch or tag ref.
    fn delete_ref(&self, ref_name: &str) -> Result<()>;

    /// Query indexed semantic changes matching `filter`.
    fn query_changes(&self, filter: &ChangeQuery) -> Result<Vec<IndexedChange>>;

    /// Search indexed document versions and BLAKE3 fingerprints matching `filter`.
    fn query_files(&self, filter: &FileQuery) -> Result<Vec<IndexedFileVersion>>;

    /// Prune rows belonging to commits not present in `reachable_commits` (called during `gc`).
    fn prune_unreachable(&self, reachable_commits: &HashSet<ObjectId>) -> Result<usize>;
}

/// Escape SQL `LIKE` wildcard characters (`\`, `%`, `_`) for use with `ESCAPE '\'`.
pub(crate) fn escape_like_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Return `true` if `needle_lower` appears in `summary`, `location`, or any `Added`/`Removed`
/// line in `hunks_json` (ignoring unchanged `Context` lines so unrelated edits never false-match).
pub(crate) fn matches_text_filter(
    summary: &str,
    location: &str,
    hunks_json: &str,
    needle_lower: &str,
) -> bool {
    if summary.to_ascii_lowercase().contains(needle_lower)
        || location.to_ascii_lowercase().contains(needle_lower)
    {
        return true;
    }
    if let Ok(hunks) = serde_json::from_str::<Vec<crate::diff::TextHunk>>(hunks_json) {
        for hunk in hunks {
            for line in hunk.lines {
                match line {
                    crate::diff::DiffLine::Added(t) | crate::diff::DiffLine::Removed(t) => {
                        if t.to_ascii_lowercase().contains(needle_lower) {
                            return true;
                        }
                    }
                    crate::diff::DiffLine::Context(_) => {}
                }
            }
        }
    }
    false
}

/// Compute a deterministic BLAKE3 fingerprint for a single semantic change event.
pub fn compute_change_fingerprint(
    path: &str,
    location: &str,
    kind: &str,
    category: &str,
    summary: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(path.as_bytes());
    hasher.update(&[0]);
    hasher.update(location.as_bytes());
    hasher.update(&[0]);
    hasher.update(kind.as_bytes());
    hasher.update(&[0]);
    hasher.update(category.as_bytes());
    hasher.update(&[0]);
    hasher.update(summary.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// A no-op [`MetadataStore`] that disables database indexing (pure filesystem `.deltascribe/`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetadataStore;

impl MetadataStore for NoopMetadataStore {
    fn backend_name(&self) -> &str {
        "none"
    }

    fn init_schema(&self) -> Result<()> {
        Ok(())
    }

    fn record_commit(
        &self,
        _commit_id: ObjectId,
        _commit: &Commit,
        _tree: &Tree,
        _changelog: &CommitChangeLog,
    ) -> Result<()> {
        Ok(())
    }

    fn upsert_ref(&self, _ref_name: &str, _commit_id: ObjectId) -> Result<()> {
        Ok(())
    }

    fn delete_ref(&self, _ref_name: &str) -> Result<()> {
        Ok(())
    }

    fn query_changes(&self, _filter: &ChangeQuery) -> Result<Vec<IndexedChange>> {
        Ok(Vec::new())
    }

    fn query_files(&self, _filter: &FileQuery) -> Result<Vec<IndexedFileVersion>> {
        Ok(Vec::new())
    }

    fn prune_unreachable(&self, _reachable_commits: &HashSet<ObjectId>) -> Result<usize> {
        Ok(0)
    }
}

pub(crate) fn kind_to_str(k: &ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Modified => "modified",
    }
}

pub(crate) fn kind_from_str(s: &str) -> ChangeKind {
    match s {
        "added" => ChangeKind::Added,
        "removed" => ChangeKind::Removed,
        _ => ChangeKind::Modified,
    }
}

pub(crate) fn category_to_str(c: &ChangeCategory) -> &'static str {
    match c {
        ChangeCategory::Section => "section",
        ChangeCategory::Text => "text",
        ChangeCategory::Table => "table",
        ChangeCategory::Image => "image",
        ChangeCategory::Media => "media",
        ChangeCategory::Page => "page",
        ChangeCategory::Slide => "slide",
        ChangeCategory::Sheet => "sheet",
        ChangeCategory::Cell => "cell",
        ChangeCategory::Metadata => "metadata",
        ChangeCategory::Region => "region",
        ChangeCategory::Layer => "layer",
        ChangeCategory::Element => "element",
        ChangeCategory::Mesh => "mesh",
        ChangeCategory::Material => "material",
        ChangeCategory::Node => "node",
        ChangeCategory::Geometry => "geometry",
        ChangeCategory::Container => "container",
        ChangeCategory::Other => "other",
    }
}

pub(crate) fn category_from_str(s: &str) -> ChangeCategory {
    match s {
        "section" => ChangeCategory::Section,
        "text" => ChangeCategory::Text,
        "table" => ChangeCategory::Table,
        "image" => ChangeCategory::Image,
        "media" => ChangeCategory::Media,
        "page" => ChangeCategory::Page,
        "slide" => ChangeCategory::Slide,
        "sheet" => ChangeCategory::Sheet,
        "cell" => ChangeCategory::Cell,
        "metadata" => ChangeCategory::Metadata,
        "region" => ChangeCategory::Region,
        "layer" => ChangeCategory::Layer,
        "element" => ChangeCategory::Element,
        "mesh" => ChangeCategory::Mesh,
        "material" => ChangeCategory::Material,
        "node" => ChangeCategory::Node,
        "geometry" => ChangeCategory::Geometry,
        "container" => ChangeCategory::Container,
        _ => ChangeCategory::Other,
    }
}

pub(crate) fn format_from_str(s: &str) -> DocumentFormat {
    match s {
        "docx" => DocumentFormat::Docx,
        "xlsx" => DocumentFormat::Xlsx,
        "pptx" => DocumentFormat::Pptx,
        "odt" => DocumentFormat::Odt,
        "ods" => DocumentFormat::Ods,
        "odp" => DocumentFormat::Odp,
        "pdf" => DocumentFormat::Pdf,
        "png" => DocumentFormat::Png,
        "jpeg" => DocumentFormat::Jpeg,
        "webp" => DocumentFormat::Webp,
        "svg" => DocumentFormat::Svg,
        "dxf" => DocumentFormat::Dxf,
        "gltf" => DocumentFormat::Gltf,
        "obj" => DocumentFormat::Obj,
        "stl" => DocumentFormat::Stl,
        "binary" => DocumentFormat::Binary,
        other => DocumentFormat::Custom(other.to_string()),
    }
}
