use std::collections::{BTreeMap, HashSet};

use crate::codec::{previous_segment_hints, reconstruct_default, DocumentCodec};
use crate::delta::chunk_bytes;
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

/// Generic bit-exact codec for any file format (images, 3D/2D assets, plain text,
/// or any unrecognized binary) using FastCDC content-defined chunking + delta storage.
pub struct BinaryCodec;

impl DocumentCodec for BinaryCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Binary
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(format, DocumentFormat::Binary)
    }

    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot> {
        let ranges = chunk_bytes(data);
        let prev_hints = previous_segment_hints(previous);
        let mut segments = Vec::with_capacity(ranges.len());

        for (idx, (start, end)) in ranges.into_iter().enumerate() {
            let slice = &data[start..end];
            let key = format!("bin:chunk:{idx}");
            let hint = prev_hints.get(&key).and_then(|(r, _)| *r);
            let blob_id = store.put_blob(slice, hint)?;
            segments.push(DocumentSegment {
                key,
                raw_len: slice.len() as u64,
                encoding: SegmentEncoding::Raw { blob_id },
            });
        }

        let mut metadata = BTreeMap::new();
        metadata.insert("chunks".into(), segments.len().to_string());

        Ok(DocumentSnapshot {
            format,
            original_hash: ObjectId::from_bytes(data),
            original_size: data.len() as u64,
            segments,
            metadata,
        })
    }

    fn diff(
        &self,
        old: &DocumentSnapshot,
        new: &DocumentSnapshot,
        store: &ObjectStore,
    ) -> Result<DocumentDiff> {
        if old.original_hash == new.original_hash {
            return Ok(DocumentDiff::identical(new.format.clone(), new.original_size));
        }

        let mut changes = Vec::new();

        // If both files are reasonably small UTF-8 text, provide a text hunk diff.
        if old.original_size <= 2 * 1024 * 1024 && new.original_size <= 2 * 1024 * 1024 {
            let old_bytes = reconstruct_default(old, store)?;
            let new_bytes = reconstruct_default(new, store)?;
            if let (Ok(old_str), Ok(new_str)) =
                (std::str::from_utf8(&old_bytes), std::str::from_utf8(&new_bytes))
            {
                let hunks = compute_text_hunks(old_str, new_str, 2);
                changes.push(SemanticChange::new(
                    "content",
                    ChangeKind::Modified,
                    ChangeCategory::Text,
                    format!("Text content changed ({} hunk(s))", hunks.len()),
                    hunks,
                ));
                return Ok(DocumentDiff {
                    format: new.format.clone(),
                    identical: false,
                    old_size: old.original_size,
                    new_size: new.original_size,
                    changes,
                });
            }
        }

        // Otherwise summarize chunk-level deduplication/changes.
        let old_ids: HashSet<ObjectId> = old
            .segments
            .iter()
            .filter_map(|s| match s.encoding {
                SegmentEncoding::Raw { blob_id } => Some(blob_id),
                _ => None,
            })
            .collect();
        let new_ids: HashSet<ObjectId> = new
            .segments
            .iter()
            .filter_map(|s| match s.encoding {
                SegmentEncoding::Raw { blob_id } => Some(blob_id),
                _ => None,
            })
            .collect();

        let reused = new_ids.intersection(&old_ids).count();
        let added = new_ids.difference(&old_ids).count();
        let removed = old_ids.difference(&new_ids).count();

        changes.push(SemanticChange::new(
            "binary",
            ChangeKind::Modified,
            ChangeCategory::Container,
            format!(
                "Binary data changed ({} -> {} bytes; {} chunk(s) reused, {} added, {} removed)",
                old.original_size, new.original_size, reused, added, removed
            ),
            Vec::new(),
        ));

        Ok(DocumentDiff {
            format: new.format.clone(),
            identical: false,
            old_size: old.original_size,
            new_size: new.original_size,
            changes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn binary_codec_diffs_utf8_text_and_opaque_bytes() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(tmp.path().join("objects"));
        store.init().unwrap();

        let s1 = BinaryCodec
            .decompose(DocumentFormat::Binary, b"alpha\nbeta\n", &store, None)
            .unwrap();
        let s2 = BinaryCodec
            .decompose(DocumentFormat::Binary, b"alpha\ngamma\n", &store, Some(&s1))
            .unwrap();
        let diff_txt = BinaryCodec.diff(&s1, &s2, &store).unwrap();
        assert!(!diff_txt.identical);
        assert_eq!(diff_txt.changes[0].location, "content");
        assert!(!diff_txt.changes[0].hunks.is_empty());

        let identical = BinaryCodec.diff(&s1, &s1, &store).unwrap();
        assert!(identical.identical);

        // Non-UTF8 binary data diff
        let b1 = vec![0xFFu8, 0x00, 0xFE, 0x01];
        let b2 = vec![0xFFu8, 0x00, 0xFE, 0x02];
        let bs1 = BinaryCodec.decompose(DocumentFormat::Binary, &b1, &store, None).unwrap();
        let bs2 = BinaryCodec.decompose(DocumentFormat::Binary, &b2, &store, Some(&bs1)).unwrap();
        let diff_bin = BinaryCodec.diff(&bs1, &bs2, &store).unwrap();
        assert_eq!(diff_bin.changes[0].location, "binary");
    }
}
