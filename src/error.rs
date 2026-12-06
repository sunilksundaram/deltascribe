use std::path::PathBuf;
use thiserror::Error;

use crate::hash::ObjectId;

/// Result type used throughout `deltascribe`.
pub type Result<T> = std::result::Result<T, DeltascribeError>;

/// Errors produced by `deltascribe` operations, with actionable hints for users.
#[derive(Debug, Error)]
pub enum DeltascribeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("file not found: '{path}'. Hint: {hint}")]
    FileNotFound { path: PathBuf, hint: String },

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("repository not found at '{0}'. Hint: call Repository::init(...) first to create a repository, or verify the directory path.")]
    RepoNotFound(PathBuf),

    #[error("repository already exists at '{0}'. Hint: use Repository::open(...) instead of init(...) to open the existing repository.")]
    RepoAlreadyExists(PathBuf),

    #[error("object not found: {0}. Hint: the object store may be incomplete or missing a packfile.")]
    ObjectNotFound(ObjectId),

    #[error("corrupted object {id}: {reason}")]
    CorruptedObject { id: ObjectId, reason: String },

    #[error("integrity verification failed: expected BLAKE3 {expected}, got {actual}. Hint: the stored object may be corrupted.")]
    IntegrityMismatch { expected: ObjectId, actual: ObjectId },

    #[error("invalid object id '{0}'. Hint: expected a 64-character lowercase hex BLAKE3 hash.")]
    InvalidObjectId(String),

    #[error("reference not found: '{0}'. Hint: check branches/tags with list_branches()/list_tags(), or create an initial commit if HEAD has no commits yet.")]
    RefNotFound(String),

    #[error("reference '{0}' already exists. Hint: choose a different name, or delete the existing branch/tag first.")]
    RefAlreadyExists(String),

    #[error("invalid reference or revision '{0}'. Hint: use 'HEAD', 'HEAD~N', a branch name, a tag name, or a commit hash (see log()).")]
    InvalidRevision(String),

    #[error("file '{path}' not found in revision '{rev}'. Hint: call list_files_at('{rev}') to see tracked paths (use forward slashes, e.g. 'docs/report.docx').")]
    FileNotInRevision { rev: String, path: String },

    #[error("nothing staged to commit (no changes since HEAD). Hint: stage a new or modified file with stage_file/stage_bytes before calling commit.")]
    NothingToCommit,

    #[error("path '{path}' is outside repository root '{workdir}'. Hint: place the file inside '{workdir}', or use stage_bytes(repo_path, bytes) / ingest_directory(external_dir) for external files.")]
    PathOutsideRepo { path: PathBuf, workdir: PathBuf },

    #[error("codec error ({codec}): {message}")]
    Codec { codec: String, message: String },

    #[error("delta reconstruction error: {0}")]
    Delta(String),

    #[error("database error ({backend}): {message}")]
    Database { backend: String, message: String },

    #[error("access denied for user '{user}' on '{path}': {reason}")]
    AccessDenied {
        user: String,
        path: String,
        reason: String,
    },
}
