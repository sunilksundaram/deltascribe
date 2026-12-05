pub mod binary;
pub mod cad2d;
pub mod image_codec;
pub mod mesh3d;
pub mod odf;
pub mod ooxml;
pub mod pdf;
pub mod zip_container;

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::diff::DocumentDiff;
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

/// Trait implemented by every document format codec (PDF, OOXML, ODF, images, 3D, etc.).
///
/// To add support for a new format (e.g. PNG, glTF, SVG, CAD), implement this trait
/// and register it on a [`CodecRegistry`].
pub trait DocumentCodec: Send + Sync {
    /// Primary format handled by this codec.
    fn format(&self) -> DocumentFormat;

    /// Check whether this codec can handle the given format.
    fn supports(&self, format: &DocumentFormat) -> bool {
        &self.format() == format
    }

    /// Decompose raw file bytes into a [`DocumentSnapshot`], storing its segments in `store`.
    ///
    /// If `previous` is provided (from the parent commit's version of the same file),
    /// the codec uses its segments as delta hints for minimal storage size.
    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot>;

    /// Reconstruct the exact original file bytes from `snapshot` and `store`.
    ///
    /// The default implementation reassembles all [`DocumentSegment`]s and verifies
    /// that the resulting BLAKE3 hash matches `snapshot.original_hash`.
    fn reconstruct(&self, snapshot: &DocumentSnapshot, store: &ObjectStore) -> Result<Vec<u8>> {
        reconstruct_default(snapshot, store)
    }

    /// Compute a format-aware semantic diff between two snapshots of a document.
    fn diff(
        &self,
        old: &DocumentSnapshot,
        new: &DocumentSnapshot,
        store: &ObjectStore,
    ) -> Result<DocumentDiff>;
}

/// Default bit-exact segment reassembler shared by all codecs.
pub fn reconstruct_default(snapshot: &DocumentSnapshot, store: &ObjectStore) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(snapshot.original_size as usize);

    for seg in &snapshot.segments {
        match &seg.encoding {
            SegmentEncoding::Raw { blob_id } => {
                let bytes = store.get_blob(*blob_id)?;
                out.extend_from_slice(&bytes);
            }
            SegmentEncoding::DeflateReproducible {
                uncompressed_id,
                level,
            } => {
                let uncompressed = store.get_blob(*uncompressed_id)?;
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(*level));
                encoder.write_all(&uncompressed)?;
                let compressed = encoder.finish()?;
                out.extend_from_slice(&compressed);
            }
            SegmentEncoding::DeflateExact { raw_id, .. } => {
                let bytes = store.get_blob(*raw_id)?;
                out.extend_from_slice(&bytes);
            }
        }
    }

    let actual = ObjectId::from_bytes(&out);
    if actual != snapshot.original_hash {
        return Err(DeltascribeError::IntegrityMismatch {
            expected: snapshot.original_hash,
            actual,
        });
    }

    Ok(out)
}

/// Registry of document codecs, supporting built-in and custom user codecs.
#[derive(Clone)]
pub struct CodecRegistry {
    codecs: Vec<Arc<dyn DocumentCodec>>,
    fallback: Arc<dyn DocumentCodec>,
}

impl Default for CodecRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl CodecRegistry {
    /// Create a registry pre-populated with all built-in codecs:
    /// - OOXML (`.docx`, `.xlsx`, `.pptx`)
    /// - ODF (`.odt`, `.ods`, `.odp`)
    /// - PDF (`.pdf`)
    /// - Images (`.png`, `.jpg`/`.jpeg`, `.webp`)
    /// - 2D Vector/CAD (`.svg`, `.dxf`)
    /// - 3D Meshes (`.gltf`/`.glb`, `.obj`, `.stl`)
    /// - Generic bit-exact binary fallback (FastCDC)
    pub fn with_builtins() -> Self {
        let mut reg = Self {
            codecs: Vec::new(),
            fallback: Arc::new(binary::BinaryCodec),
        };
        reg.register(Arc::new(ooxml::OoxmlCodec));
        reg.register(Arc::new(odf::OdfCodec));
        reg.register(Arc::new(pdf::PdfCodec));
        reg.register(Arc::new(image_codec::ImageCodec));
        reg.register(Arc::new(cad2d::Cad2dCodec));
        reg.register(Arc::new(mesh3d::Mesh3dCodec));
        reg
    }

    /// Register a custom codec. Newly registered codecs take precedence over
    /// previously registered ones for matching formats.
    pub fn register(&mut self, codec: Arc<dyn DocumentCodec>) {
        self.codecs.insert(0, codec);
    }

    /// Detect the [`DocumentFormat`] from a file path and optional leading bytes.
    pub fn detect_format(&self, path: &Path, header_bytes: &[u8]) -> DocumentFormat {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let by_ext = DocumentFormat::from_extension(ext);
            if by_ext != DocumentFormat::Binary {
                return by_ext;
            }
        }
        // Fallback magic detection when extension is missing.
        if header_bytes.starts_with(b"%PDF-") {
            return DocumentFormat::Pdf;
        }
        if header_bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
            return DocumentFormat::Png;
        }
        if header_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return DocumentFormat::Jpeg;
        }
        if header_bytes.len() >= 12 && &header_bytes[0..4] == b"RIFF" && &header_bytes[8..12] == b"WEBP" {
            return DocumentFormat::Webp;
        }
        if header_bytes.starts_with(b"glTF") {
            return DocumentFormat::Gltf;
        }
        DocumentFormat::Binary
    }

    /// Look up the codec responsible for `format`.
    pub fn codec_for(&self, format: &DocumentFormat) -> Arc<dyn DocumentCodec> {
        for codec in &self.codecs {
            if codec.supports(format) {
                return Arc::clone(codec);
            }
        }
        Arc::clone(&self.fallback)
    }
}

/// Build a lookup map from segment key -> primary blob id (uncompressed if available, else raw)
/// from a previous snapshot to accelerate delta hint resolution.
pub(crate) fn previous_segment_hints(
    previous: Option<&DocumentSnapshot>,
) -> HashMap<String, (Option<ObjectId>, Option<ObjectId>)> {
    let mut map = HashMap::new();
    if let Some(prev) = previous {
        for seg in &prev.segments {
            let (raw_hint, uncomp_hint) = match &seg.encoding {
                SegmentEncoding::Raw { blob_id } => (Some(*blob_id), Some(*blob_id)),
                SegmentEncoding::DeflateReproducible {
                    uncompressed_id, ..
                } => (None, Some(*uncompressed_id)),
                SegmentEncoding::DeflateExact {
                    raw_id,
                    uncompressed_id,
                } => (Some(*raw_id), *uncompressed_id),
            };
            map.insert(seg.key.clone(), (raw_hint, uncomp_hint));
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DocumentSegment, SegmentEncoding};
    use tempfile::TempDir;

    #[test]
    fn registry_detects_extensions_and_magic_bytes() {
        let reg = CodecRegistry::with_builtins();
        assert_eq!(reg.detect_format(Path::new("a.docx"), &[]), DocumentFormat::Docx);
        assert_eq!(reg.detect_format(Path::new("a.pdf"), &[]), DocumentFormat::Pdf);
        assert_eq!(reg.detect_format(Path::new("noext"), b"%PDF-1.7\n"), DocumentFormat::Pdf);
        assert_eq!(
            reg.detect_format(Path::new("noext"), &[137, 80, 78, 71, 13, 10, 26, 10]),
            DocumentFormat::Png
        );
        assert_eq!(
            reg.detect_format(Path::new("noext"), &[0xFF, 0xD8, 0xFF, 0xE0]),
            DocumentFormat::Jpeg
        );
        assert_eq!(
            reg.detect_format(Path::new("noext"), b"RIFF\x00\x00\x00\x00WEBP"),
            DocumentFormat::Webp
        );
        assert_eq!(reg.detect_format(Path::new("noext"), b"glTF\x02\x00\x00\x00"), DocumentFormat::Gltf);
        assert_eq!(reg.detect_format(Path::new("noext"), b"random"), DocumentFormat::Binary);
    }

    #[test]
    fn reconstruct_default_catches_integrity_mismatch() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(tmp.path().join("objects"));
        store.init().unwrap();
        let blob_id = store.put_blob(b"actual", None).unwrap();

        let bad_snap = DocumentSnapshot {
            format: DocumentFormat::Binary,
            original_hash: ObjectId::from_bytes(b"different"),
            original_size: 6,
            segments: vec![DocumentSegment {
                key: "k".into(),
                raw_len: 6,
                encoding: SegmentEncoding::Raw { blob_id },
            }],
            metadata: Default::default(),
        };
        assert!(reconstruct_default(&bad_snap, &store).is_err());
    }
}
