use std::collections::BTreeMap;
use std::io::{Read, Write};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::codec::binary::BinaryCodec;
use crate::codec::{previous_segment_hints, DocumentCodec};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

/// Parsed physical location of a single entry inside a ZIP archive.
#[derive(Debug, Clone)]
pub struct ParsedZipEntry {
    pub name: String,
    pub compression_method: u16,
    pub data_start: usize,
    pub data_end: usize,
}

#[inline]
fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[inline]
fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Parse a standard ZIP archive into its exact non-overlapping entry payload byte ranges.
/// Returns `None` if the file is not a standard 32-bit ZIP (e.g., ZIP64 or malformed),
/// in which case callers seamlessly fall back to bit-exact binary chunking.
pub fn parse_zip_layout(data: &[u8]) -> Option<Vec<ParsedZipEntry>> {
    if data.len() < 22 {
        return None;
    }

    // Locate EOCD scanning backwards (max comment length = 65535).
    let search_start = data.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    let mut i = data.len() - 22;
    loop {
        if data[i..i + 4] == EOCD_SIG {
            let comment_len = read_u16_le(data, i + 20)? as usize;
            if i + 22 + comment_len == data.len() {
                eocd_pos = Some(i);
                break;
            }
        }
        if i == search_start {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_pos?;

    let total_entries = read_u16_le(data, eocd + 10)? as usize;
    let cd_size = read_u32_le(data, eocd + 12)? as usize;
    let cd_offset = read_u32_le(data, eocd + 16)? as usize;

    // Bail out gracefully for ZIP64 sentinels.
    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return None;
    }
    if cd_offset.checked_add(cd_size)? > eocd {
        return None;
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        if cursor + 46 > cd_offset + cd_size {
            return None;
        }
        if data[cursor..cursor + 4] != CD_SIG {
            return None;
        }
        let compression_method = read_u16_le(data, cursor + 10)?;
        let compressed_size = read_u32_le(data, cursor + 20)? as usize;
        let fname_len = read_u16_le(data, cursor + 28)? as usize;
        let extra_len = read_u16_le(data, cursor + 30)? as usize;
        let comment_len = read_u16_le(data, cursor + 32)? as usize;
        let lfh_offset = read_u32_le(data, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + fname_len;
        if name_end + extra_len + comment_len > cd_offset + cd_size {
            return None;
        }
        let name = String::from_utf8_lossy(&data[name_start..name_end]).into_owned();
        cursor = name_end + extra_len + comment_len;

        // Parse corresponding Local File Header to locate exact payload start.
        if lfh_offset + 30 > cd_offset {
            return None;
        }
        if data[lfh_offset..lfh_offset + 4] != LFH_SIG {
            return None;
        }
        let lfh_fname_len = read_u16_le(data, lfh_offset + 26)? as usize;
        let lfh_extra_len = read_u16_le(data, lfh_offset + 28)? as usize;
        let data_start = lfh_offset + 30 + lfh_fname_len + lfh_extra_len;
        let data_end = data_start.checked_add(compressed_size)?;
        if data_end > cd_offset {
            return None;
        }

        entries.push(ParsedZipEntry {
            name,
            compression_method,
            data_start,
            data_end,
        });
    }

    // Sort by physical offset and ensure no overlapping payloads.
    entries.sort_by_key(|e| e.data_start);
    let mut prev_end = 0usize;
    for e in &entries {
        if e.data_start < prev_end {
            return None;
        }
        prev_end = e.data_end;
    }

    Some(entries)
}

/// Decompose a ZIP-based document (OOXML or ODF) into exact, bit-lossless segments.
///
/// - Unchanged entries deduplicate to 0 bytes across versions.
/// - Modified XML/text entries are delta-compressed on their uncompressed content.
/// - All ZIP local headers, data descriptors, central directory, and EOCD framing
///   are preserved verbatim so checkout reproduces the exact original SHA/BLAKE3 hash.
pub fn decompose_zip_document(
    format: DocumentFormat,
    data: &[u8],
    store: &ObjectStore,
    previous: Option<&DocumentSnapshot>,
) -> Result<DocumentSnapshot> {
    let Some(entries) = parse_zip_layout(data) else {
        // Fallback to bit-exact FastCDC binary chunking if ZIP64 or non-standard.
        return BinaryCodec.decompose(format, data, store, previous);
    };

    let prev_hints = previous_segment_hints(previous);
    let mut segments = Vec::with_capacity(entries.len() * 2 + 1);
    let mut cursor = 0usize;
    let mut frame_idx = 0usize;

    for entry in &entries {
        // Store framing bytes before this entry's payload (LFH, previous data descriptor, etc.).
        if entry.data_start > cursor {
            let frame_slice = &data[cursor..entry.data_start];
            let frame_key = format!("zip:frame:{frame_idx}");
            let hint = prev_hints.get(&frame_key).and_then(|(r, _)| *r);
            let blob_id = store.put_blob(frame_slice, hint)?;
            segments.push(DocumentSegment {
                key: frame_key,
                raw_len: frame_slice.len() as u64,
                encoding: SegmentEncoding::Raw { blob_id },
            });
            frame_idx += 1;
        }

        let payload = &data[entry.data_start..entry.data_end];
        let entry_key = format!("zip:entry:{}", entry.name);
        let (raw_hint, uncomp_hint) = prev_hints.get(&entry_key).copied().unwrap_or((None, None));

        let encoding = if entry.compression_method == 8 && !payload.is_empty() {
            // Deflate-compressed entry: inflate with a 128 MiB bomb cap so we can delta-compress & semantically diff.
            const MAX_ZIP_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
            let decoder = DeflateDecoder::new(payload);
            let mut uncompressed = Vec::new();
            let inflated_ok = decoder
                .take(MAX_ZIP_ENTRY_BYTES + 1)
                .read_to_end(&mut uncompressed)
                .is_ok()
                && (uncompressed.len() as u64) <= MAX_ZIP_ENTRY_BYTES;
            if inflated_ok {
                let uncompressed_id = store.put_blob(&uncompressed, uncomp_hint)?;

                // Test whether standard flate2 levels reproduce the exact compressed bytes.
                // Checking default (6), fast (1), best (9) is very fast and catches zip/LibreOffice/flate2.
                let mut matched_level = None;
                for level in [6u32, 1, 9] {
                    if let Ok(recompressed) = deflate_raw(&uncompressed, level)
                        && recompressed == payload {
                            matched_level = Some(level);
                            break;
                        }
                }

                if let Some(level) = matched_level {
                    SegmentEncoding::DeflateReproducible {
                        uncompressed_id,
                        level,
                    }
                } else {
                    // Proprietary deflate stream: store exact compressed bytes for bit-exactness,
                    // plus keep uncompressed_id for instant semantic diffing.
                    let raw_id = store.put_blob(payload, raw_hint)?;
                    SegmentEncoding::DeflateExact {
                        raw_id,
                        uncompressed_id: Some(uncompressed_id),
                    }
                }
            } else {
                let blob_id = store.put_blob(payload, raw_hint)?;
                SegmentEncoding::Raw { blob_id }
            }
        } else {
            let blob_id = store.put_blob(payload, raw_hint)?;
            SegmentEncoding::Raw { blob_id }
        };

        segments.push(DocumentSegment {
            key: entry_key,
            raw_len: payload.len() as u64,
            encoding,
        });
        cursor = entry.data_end;
    }

    // Store trailing bytes (final data descriptor, Central Directory, EOCD, comments).
    if cursor < data.len() {
        let tail = &data[cursor..];
        let tail_key = "zip:tail".to_string();
        let hint = prev_hints.get(&tail_key).and_then(|(r, _)| *r);
        let blob_id = store.put_blob(tail, hint)?;
        segments.push(DocumentSegment {
            key: tail_key,
            raw_len: tail.len() as u64,
            encoding: SegmentEncoding::Raw { blob_id },
        });
    }

    let mut metadata = BTreeMap::new();
    metadata.insert("zip_entries".into(), entries.len().to_string());

    Ok(DocumentSnapshot {
        format,
        original_hash: ObjectId::from_bytes(data),
        original_size: data.len() as u64,
        segments,
        metadata,
    })
}

/// Extract all logical ZIP entries as a map of `archive_path -> uncompressed_bytes`.
pub fn load_zip_entries(
    snapshot: &DocumentSnapshot,
    store: &ObjectStore,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut map = BTreeMap::new();
    for seg in &snapshot.segments {
        if let Some(name) = seg.key.strip_prefix("zip:entry:") {
            let bytes = match &seg.encoding {
                SegmentEncoding::Raw { blob_id } => store.get_blob(*blob_id)?,
                SegmentEncoding::DeflateReproducible {
                    uncompressed_id, ..
                } => store.get_blob(*uncompressed_id)?,
                SegmentEncoding::DeflateExact {
                    raw_id,
                    uncompressed_id,
                } => {
                    if let Some(uid) = uncompressed_id {
                        store.get_blob(*uid)?
                    } else {
                        let raw = store.get_blob(*raw_id)?;
                        let mut decoder = DeflateDecoder::new(&raw[..]);
                        let mut out = Vec::new();
                        if decoder.read_to_end(&mut out).is_ok() {
                            out
                        } else {
                            raw
                        }
                    }
                }
            };
            map.insert(name.to_string(), bytes);
        }
    }
    Ok(map)
}

fn deflate_raw(uncompressed: &[u8], level: u32) -> Result<Vec<u8>> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(level));
    encoder.write_all(uncompressed)?;
    Ok(encoder.finish()?)
}
