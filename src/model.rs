use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::hash::ObjectId;

/// Identifies the document format / codec used to store and diff a document.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    /// Microsoft Word (`.docx`)
    Docx,
    /// Microsoft Excel (`.xlsx`)
    Xlsx,
    /// Microsoft PowerPoint (`.pptx`)
    Pptx,
    /// OpenDocument Text (`.odt`)
    Odt,
    /// OpenDocument Spreadsheet (`.ods`)
    Ods,
    /// OpenDocument Presentation (`.odp`)
    Odp,
    /// Portable Document Format (`.pdf`)
    Pdf,
    /// Portable Network Graphics (`.png`)
    Png,
    /// JPEG image (`.jpg`, `.jpeg`)
    Jpeg,
    /// WebP image (`.webp`)
    Webp,
    /// Scalable Vector Graphics (`.svg`)
    Svg,
    /// AutoCAD Drawing Exchange Format (`.dxf`)
    Dxf,
    /// glTF 2.0 JSON or binary (`.gltf`, `.glb`)
    Gltf,
    /// Wavefront OBJ 3D mesh (`.obj`)
    Obj,
    /// Stereolithography 3D mesh (`.stl`)
    Stl,
    /// Generic binary or any other format (chunked bit-exact storage)
    Binary,
    /// Custom user-registered codec format
    Custom(String),
}

impl DocumentFormat {
    /// Detect format from file extension (case-insensitive).
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "docx" | "docm" | "dotx" => Self::Docx,
            "xlsx" | "xlsm" | "xltx" => Self::Xlsx,
            "pptx" | "pptm" | "potx" => Self::Pptx,
            "odt" | "ott" => Self::Odt,
            "ods" | "ots" => Self::Ods,
            "odp" | "otp" => Self::Odp,
            "pdf" => Self::Pdf,
            "png" => Self::Png,
            "jpg" | "jpeg" => Self::Jpeg,
            "webp" => Self::Webp,
            "svg" => Self::Svg,
            "dxf" => Self::Dxf,
            "gltf" | "glb" => Self::Gltf,
            "obj" => Self::Obj,
            "stl" => Self::Stl,
            _ => Self::Binary,
        }
    }

    /// Return a short canonical codec identifier string.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Odt => "odt",
            Self::Ods => "ods",
            Self::Odp => "odp",
            Self::Pdf => "pdf",
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Svg => "svg",
            Self::Dxf => "dxf",
            Self::Gltf => "gltf",
            Self::Obj => "obj",
            Self::Stl => "stl",
            Self::Binary => "binary",
            Self::Custom(s) => s.as_str(),
        }
    }
}

/// How an individual byte segment inside a document is reconstructed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SegmentEncoding {
    /// Raw bytes stored directly (possibly delta-compressed in the object store).
    Raw {
        blob_id: ObjectId,
    },
    /// Uncompressed payload is stored in `uncompressed_id`, and exact original bytes
    /// are reproduced by raw-deflating with the recorded `flate2` compression level.
    /// Zero extra bytes are needed to reproduce the exact compressed stream!
    DeflateReproducible {
        uncompressed_id: ObjectId,
        level: u32,
    },
    /// Raw compressed bytes did not match standard `flate2` levels (e.g., proprietary
    /// deflate encoder). We store `raw_id` for 100% bit-exact reconstruction, and
    /// optionally `uncompressed_id` for fast semantic diffing & delta chaining.
    DeflateExact {
        raw_id: ObjectId,
        uncompressed_id: Option<ObjectId>,
    },
}

/// A logical or physical segment within a decomposed document.
///
/// Concatenating the reconstructed bytes of all segments in order reproduces
/// the exact original file bit-for-bit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSegment {
    /// Logical key used to match corresponding segments across versions for delta
    /// compression (e.g. `"entry:word/document.xml"`, `"pdf:obj:12:0:stream"`, `"chunk:0"`).
    pub key: String,
    /// Byte length of the reconstructed (on-disk) segment.
    pub raw_len: u64,
    /// Encoding recipe to reconstruct the exact original bytes.
    pub encoding: SegmentEncoding,
}

/// A content-addressed snapshot of a single document at a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSnapshot {
    /// Format/codec that produced this snapshot.
    pub format: DocumentFormat,
    /// BLAKE3 hash of the complete original file bytes (verified on every restore).
    pub original_hash: ObjectId,
    /// Exact original file size in bytes.
    pub original_size: u64,
    /// Ordered segments that concatenate to reproduce the exact original file.
    pub segments: Vec<DocumentSegment>,
    /// Optional codec-specific metadata (e.g., entry table, PDF version, page count).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// A single file entry inside a repository [`Tree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    /// Relative POSIX-normalized path inside the repository (e.g. `"docs/report.docx"`).
    pub path: String,
    /// ObjectId of the [`DocumentSnapshot`] JSON object in the object store.
    pub snapshot_id: ObjectId,
    /// Original file hash for quick change detection without loading the snapshot.
    pub file_hash: ObjectId,
    /// Original file size in bytes.
    pub file_size: u64,
    /// Detected document format.
    pub format: DocumentFormat,
}

/// A repository tree mapping normalized relative paths to document snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub entries: BTreeMap<String, TreeEntry>,
}

/// A Git-like commit object in the repository history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    /// ObjectId of the [`Tree`] representing the full workspace state.
    pub tree_id: ObjectId,
    /// Parent commit IDs (empty for root commit, 1 for normal commit, 2+ for merges).
    pub parents: Vec<ObjectId>,
    /// Author name/email or identifier.
    pub author: String,
    /// Unix timestamp in seconds (UTC).
    pub timestamp: u64,
    /// Commit message.
    pub message: String,
    /// ObjectId of the persisted [`crate::CommitChangeLog`] describing what changed in this commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog_id: Option<ObjectId>,
    /// Optional arbitrary key-value metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Summary statistics for a repository's storage efficiency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoStats {
    pub commit_count: usize,
    pub object_count: usize,
    pub total_logical_bytes: u64,
    pub total_stored_bytes: u64,
    pub savings_ratio: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_detection_and_canonical_names() {
        let cases = [
            ("docx", DocumentFormat::Docx, "docx"),
            ("DOCM", DocumentFormat::Docx, "docx"),
            ("xlsx", DocumentFormat::Xlsx, "xlsx"),
            ("pptx", DocumentFormat::Pptx, "pptx"),
            ("odt", DocumentFormat::Odt, "odt"),
            ("ods", DocumentFormat::Ods, "ods"),
            ("odp", DocumentFormat::Odp, "odp"),
            ("PDF", DocumentFormat::Pdf, "pdf"),
            ("png", DocumentFormat::Png, "png"),
            ("JPG", DocumentFormat::Jpeg, "jpeg"),
            ("jpeg", DocumentFormat::Jpeg, "jpeg"),
            ("webp", DocumentFormat::Webp, "webp"),
            ("svg", DocumentFormat::Svg, "svg"),
            ("dxf", DocumentFormat::Dxf, "dxf"),
            ("gltf", DocumentFormat::Gltf, "gltf"),
            ("glb", DocumentFormat::Gltf, "gltf"),
            ("obj", DocumentFormat::Obj, "obj"),
            ("stl", DocumentFormat::Stl, "stl"),
            ("unknown", DocumentFormat::Binary, "binary"),
        ];
        for (ext, expected, name) in cases {
            let detected = DocumentFormat::from_extension(ext);
            assert_eq!(detected, expected);
            assert_eq!(detected.as_str(), name);
        }
        assert_eq!(DocumentFormat::Custom("cad".into()).as_str(), "cad");
    }
}
