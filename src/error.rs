use std::path::PathBuf;
use thiserror::Error;

use crate::hash::ObjectId;

/// Result type used throughout `deltascribe`.
pub type Result<T> = std::result::Result<T, DeltascribeError>;

/// Errors produced by `deltascribe` operations.
#[derive(Debug, Error)]
pub enum DeltascribeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("repository not found at {0}")]
    RepoNotFound(PathBuf),

    #[error("repository already exists at {0}")]
    RepoAlreadyExists(PathBuf),

    #[error("object not found: {0}")]
    ObjectNotFound(ObjectId),

    #[error("corrupted object {id}: {reason}")]
    CorruptedObject { id: ObjectId, reason: String },

    #[error("integrity verification failed: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: ObjectId, actual: ObjectId },

    #[error("invalid object id: {0}")]
    InvalidObjectId(String),

    #[error("reference not found: {0}")]
    RefNotFound(String),

    #[error("reference already exists: {0}")]
    RefAlreadyExists(String),

    #[error("invalid reference or revision: {0}")]
    InvalidRevision(String),

    #[error("file not found in revision '{rev}': {path}")]
    FileNotInRevision { rev: String, path: String },

    #[error("nothing staged to commit")]
    NothingToCommit,

    #[error("path is outside repository workspace: {0}")]
    PathOutsideRepo(PathBuf),

    #[error("codec error ({codec}): {message}")]
    Codec { codec: String, message: String },

    #[error("delta reconstruction error: {0}")]
    Delta(String),

    #[error("database error ({backend}): {message}")]
    Database { backend: String, message: String },
}
