//! # deltascribe
//!
//! A fast, compact, format-aware, **100% bit-exact lossless** document delta and
//! Git-like versioning library written in Rust.
//!
//! ## Built-in Document Codecs
//! - **Microsoft Office (OOXML)**: `.docx` (Word), `.xlsx` (Excel), `.pptx` (PowerPoint)
//! - **OpenDocument Format (ODF)**: `.odt` (Writer), `.ods` (Calc), `.odp` (Impress)
//! - **PDF**: `.pdf` (structural object & stream splitting + `FlateDecode` text/metadata diff)
//! - **Any other format** (images, 3D, 2D, binaries): FastCDC content-defined chunking fallback
//!   + extensible [`codec::DocumentCodec`] trait via [`codec::CodecRegistry`].
//!
//! ## Quick Example
//! ```no_run
//! use deltascribe::Repository;
//!
//! # fn main() -> deltascribe::Result<()> {
//! let repo = Repository::init("./my-docs")?;
//!
//! // Commit v1 of a Word document
//! let v1 = repo.commit_file("proposal.docx", "Alice", "Initial draft")?;
//!
//! // After editing proposal.docx, commit v2 (only the tiny delta is stored!)
//! let v2 = repo.commit_file("proposal.docx", "Alice", "Updated budget section")?;
//!
//! // Inspect format-aware semantic differences
//! let diff = repo.diff_file(&v1.to_hex(), &v2.to_hex(), "proposal.docx")?;
//! for change in &diff.changes {
//!     println!("[{}] {}", change.location, change.summary);
//! }
//!
//! // Pull v1 directly to another path — guaranteed bit-for-bit identical!
//! repo.extract_file(&v1.to_hex(), "proposal.docx", "proposal_v1.docx")?;
//! # Ok(())
//! # }
//! ```

pub mod codec;
pub mod db;
pub mod delta;
pub mod diff;
pub mod error;
pub mod hash;
pub mod model;
pub mod repo;
pub mod store;

pub use codec::{CodecRegistry, DocumentCodec};
#[cfg(feature = "postgres")]
pub use db::PostgresStore;
#[cfg(feature = "sqlite")]
pub use db::SqliteStore;
pub use db::{
    compute_change_fingerprint, ChangeQuery, FileQuery, IndexedChange, IndexedFileVersion,
    MetadataStore, NoopMetadataStore,
};
pub use diff::{
    ChangeCategory, ChangeKind, CommitChangeLog, DiffLine, DocumentDiff, FileDiff,
    FileHistoryEntry, SemanticChange, TextHunk,
};
pub use error::{DeltascribeError, Result};
pub use hash::ObjectId;
pub use model::{
    Commit, DocumentFormat, DocumentSegment, DocumentSnapshot, RepoStats, SegmentEncoding, Tree,
    TreeEntry,
};
pub use repo::{
    diff_documents_in_memory, GcOptions, MergeConflict, MergeOutcome, MergeStrategy, RepoStatus,
    Repository,
};
pub use store::{BlobBackend, GcReport, MemoryBlobBackend, ObjectStore};
