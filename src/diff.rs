use serde::{Deserialize, Serialize};

use crate::hash::ObjectId;
use crate::model::DocumentFormat;

/// High-level change type for a file or logical document element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

/// Semantic category describing *what kind* of element changed inside a document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeCategory {
    Section,
    Text,
    Table,
    Image,
    Media,
    Page,
    Slide,
    Sheet,
    Cell,
    Metadata,
    Region,
    Layer,
    Element,
    Mesh,
    Material,
    Node,
    Geometry,
    Container,
    #[default]
    Other,
}

/// A single line change inside a text diff hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "text", rename_all = "snake_case")]
pub enum DiffLine {
    Context(String),
    Added(String),
    Removed(String),
}

/// A unified-diff-like hunk of text changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextHunk {
    pub old_start: usize,
    pub new_start: usize,
    pub lines: Vec<DiffLine>,
}

/// A format-aware semantic change inside a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticChange {
    /// Logical location inside the document, e.g.:
    /// - `"section:2. Budget"`, `"table:1"`, `"word/media/chart.png"`
    /// - `"sheet:Sales!B4"`, `"slide:3"`, `"page:2"`, `"region:1"`, `"metadata:Title"`
    pub location: String,
    /// Kind of change (added, removed, modified).
    pub kind: ChangeKind,
    /// Semantic category (section, text, table, image, page, region, layer, mesh, etc.).
    #[serde(default)]
    pub category: ChangeCategory,
    /// Optional section/heading title under which this change occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Optional 1-based page or slide number where this change occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    /// Concise human-readable description of what changed.
    pub summary: String,
    /// Optional detailed text hunks when text/XML/cell content changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<TextHunk>,
}

impl SemanticChange {
    /// Construct a [`SemanticChange`] with explicit category and optional hunks.
    pub fn new(
        location: impl Into<String>,
        kind: ChangeKind,
        category: ChangeCategory,
        summary: impl Into<String>,
        hunks: Vec<TextHunk>,
    ) -> Self {
        Self {
            location: location.into(),
            kind,
            category,
            section: None,
            page: None,
            summary: summary.into(),
            hunks,
        }
    }

    /// Attach a section/heading name to this change.
    pub fn with_section(mut self, section: Option<String>) -> Self {
        self.section = section;
        self
    }

    /// Attach a 1-based page or slide number to this change.
    pub fn with_page(mut self, page: Option<usize>) -> Self {
        self.page = page;
        self
    }
}

/// Format-aware diff between two versions of a single document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentDiff {
    pub format: DocumentFormat,
    pub identical: bool,
    pub old_size: u64,
    pub new_size: u64,
    pub changes: Vec<SemanticChange>,
}

impl DocumentDiff {
    /// Create an empty diff indicating two document versions are bit-for-bit identical.
    pub fn identical(format: DocumentFormat, size: u64) -> Self {
        Self {
            format,
            identical: true,
            old_size: size,
            new_size: size,
            changes: Vec::new(),
        }
    }
}

/// A file-level entry in a repository diff or persisted commit changelog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub kind: ChangeKind,
    pub format: DocumentFormat,
    pub old_size: Option<u64>,
    pub new_size: Option<u64>,
    /// Detailed format-aware document diff (populated when `kind == ChangeKind::Modified`).
    pub document_diff: Option<DocumentDiff>,
}

/// Persisted structured changelog attached to a [`crate::Commit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitChangeLog {
    pub parent_id: Option<ObjectId>,
    pub files: Vec<FileDiff>,
}

/// A single version entry in the per-file change history returned by `Repository::history_of`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHistoryEntry {
    pub commit_id: ObjectId,
    pub author: String,
    pub timestamp: u64,
    pub message: String,
    pub kind: ChangeKind,
    pub format: DocumentFormat,
    pub old_size: Option<u64>,
    pub new_size: Option<u64>,
    pub document_diff: Option<DocumentDiff>,
}

/// Compute compact text hunks between two strings using `similar`.
pub fn compute_text_hunks(old: &str, new: &str, context_lines: usize) -> Vec<TextHunk> {
    use similar::{ChangeTag, TextDiff};

    if old == new {
        return Vec::new();
    }

    let diff = TextDiff::from_lines(old, new);
    let mut hunks = Vec::new();

    for group in diff.grouped_ops(context_lines) {
        let old_start = group[0].old_range().start + 1;
        let new_start = group[0].new_range().start + 1;
        let mut lines = Vec::new();
        for op in group {
            for change in diff.iter_changes(&op) {
                let text = change
                    .to_string_lossy()
                    .trim_end_matches(&['\r', '\n'][..])
                    .to_string();
                match change.tag() {
                    ChangeTag::Equal => lines.push(DiffLine::Context(text)),
                    ChangeTag::Delete => lines.push(DiffLine::Removed(text)),
                    ChangeTag::Insert => lines.push(DiffLine::Added(text)),
                }
            }
        }
        hunks.push(TextHunk {
            old_start,
            new_start,
            lines,
        });
    }

    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_hunks_identical_and_modified() {
        assert!(compute_text_hunks("hello\nworld\n", "hello\nworld\n", 2).is_empty());

        let hunks = compute_text_hunks("line1\nold\nline3\n", "line1\nnew\nline3\n", 1);
        assert_eq!(hunks.len(), 1);
        assert!(hunks[0].lines.contains(&DiffLine::Removed("old".into())));
        assert!(hunks[0].lines.contains(&DiffLine::Added("new".into())));
        assert!(hunks[0].lines.contains(&DiffLine::Context("line1".into())));

        let id_diff = DocumentDiff::identical(DocumentFormat::Pdf, 42);
        assert!(id_diff.identical);
        assert!(id_diff.changes.is_empty());
        assert_eq!(id_diff.old_size, 42);
    }
}
