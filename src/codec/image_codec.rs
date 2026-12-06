use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use image::GenericImageView;

use crate::codec::binary::BinaryCodec;
use crate::codec::{previous_segment_hints, reconstruct_default, DocumentCodec};
use crate::diff::{ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

const TILE_SIZE: u32 = 64;

/// Bit-exact image codec for PNG, JPEG, and WebP with structural container splitting
/// (metadata vs. pixel bitstream deduplication) and 64x64 pixel-tile semantic diffing.
pub struct ImageCodec;

impl DocumentCodec for ImageCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Png
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(
            format,
            DocumentFormat::Png | DocumentFormat::Jpeg | DocumentFormat::Webp
        )
    }

    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot> {
        let ranges = match format {
            DocumentFormat::Png => split_png_chunks(data),
            DocumentFormat::Jpeg => split_jpeg_segments(data),
            DocumentFormat::Webp => split_webp_chunks(data),
            _ => None,
        };

        let Some(ranges) = ranges else {
            return BinaryCodec.decompose(format, data, store, previous);
        };

        let prev_hints = previous_segment_hints(previous);
        let mut segments = Vec::with_capacity(ranges.len());
        for (key, start, end) in ranges {
            let slice = &data[start..end];
            let hint = prev_hints.get(&key).and_then(|(r, _)| *r);
            let blob_id = store.put_blob(slice, hint)?;
            segments.push(DocumentSegment {
                key,
                raw_len: slice.len() as u64,
                encoding: SegmentEncoding::Raw { blob_id },
            });
        }

        let mut metadata = BTreeMap::new();
        if let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
            && let Ok((w, h)) = reader.into_dimensions()
        {
            metadata.insert("width".into(), w.to_string());
            metadata.insert("height".into(), h.to_string());
        }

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

        // 1. Container/metadata segment-level diff (e.g. EXIF, XMP, ICC, PNG tEXt/iTXt)
        let old_segs = segment_map(old);
        let new_segs = segment_map(new);
        let all_keys: BTreeSet<&String> = old_segs.keys().chain(new_segs.keys()).collect();
        for key in all_keys {
            if is_metadata_segment(key) {
                match (old_segs.get(key), new_segs.get(key)) {
                    (None, Some(ns)) => changes.push(SemanticChange::new(
                        format!("metadata:{key}"),
                        ChangeKind::Added,
                        ChangeCategory::Metadata,
                        format!("Added image metadata chunk '{key}' ({} bytes)", ns.raw_len),
                        Vec::new(),
                    )),
                    (Some(os), None) => changes.push(SemanticChange::new(
                        format!("metadata:{key}"),
                        ChangeKind::Removed,
                        ChangeCategory::Metadata,
                        format!("Removed image metadata chunk '{key}' ({} bytes)", os.raw_len),
                        Vec::new(),
                    )),
                    (Some(os), Some(ns)) if os.encoding != ns.encoding => {
                        changes.push(SemanticChange::new(
                            format!("metadata:{key}"),
                            ChangeKind::Modified,
                            ChangeCategory::Metadata,
                            format!(
                                "Modified image metadata chunk '{key}' ({} -> {} bytes)",
                                os.raw_len, ns.raw_len
                            ),
                            Vec::new(),
                        ));
                    }
                    _ => {}
                }
            }
        }

        // 2. Decode both images and perform 64x64 pixel-tile diffing + edit-region clustering
        let old_bytes = reconstruct_default(old, store)?;
        let new_bytes = reconstruct_default(new, store)?;

        if let (Ok(old_img), Ok(new_img)) = (
            decode_image_bounded(&old_bytes),
            decode_image_bounded(&new_bytes),
        ) {
            let (ow, oh) = old_img.dimensions();
            let (nw, nh) = new_img.dimensions();

            if (ow, oh) != (nw, nh) {
                changes.push(SemanticChange::new(
                    "image:dimensions",
                    ChangeKind::Modified,
                    ChangeCategory::Image,
                    format!("Dimensions changed: {ow}x{oh} -> {nw}x{nh}"),
                    Vec::new(),
                ));
            }

            let old_rgba = old_img.to_rgba8();
            let new_rgba = new_img.to_rgba8();
            let cmp_w = ow.min(nw);
            let cmp_h = oh.min(nh);

            let cols = cmp_w.div_ceil(TILE_SIZE);
            let rows = cmp_h.div_ceil(TILE_SIZE);

            let mut total_changed_pixels: u64 = 0;
            let mut changed_tiles = Vec::new();
            let mut bbox: Option<(u32, u32, u32, u32)> = None;

            for ty in 0..rows {
                for tx in 0..cols {
                    let x0 = tx * TILE_SIZE;
                    let y0 = ty * TILE_SIZE;
                    let x1 = (x0 + TILE_SIZE).min(cmp_w);
                    let y1 = (y0 + TILE_SIZE).min(cmp_h);

                    let mut tile_changed = 0u64;
                    let mut tile_delta_sum = 0u64;

                    for y in y0..y1 {
                        for x in x0..x1 {
                            let p1 = old_rgba.get_pixel(x, y).0;
                            let p2 = new_rgba.get_pixel(x, y).0;
                            if p1 != p2 {
                                tile_changed += 1;
                                tile_delta_sum += (p1[0].abs_diff(p2[0]) as u64)
                                    + (p1[1].abs_diff(p2[1]) as u64)
                                    + (p1[2].abs_diff(p2[2]) as u64)
                                    + (p1[3].abs_diff(p2[3]) as u64);
                                bbox = Some(match bbox {
                                    None => (x, y, x, y),
                                    Some((bx0, by0, bx1, by1)) => {
                                        (bx0.min(x), by0.min(y), bx1.max(x), by1.max(y))
                                    }
                                });
                            }
                        }
                    }

                    if tile_changed > 0 {
                        total_changed_pixels += tile_changed;
                        let mean_diff = (tile_delta_sum as f64) / (tile_changed as f64 * 4.0);
                        changed_tiles.push((tx, ty, x0, y0, x1, y1, tile_changed, mean_diff));
                    }
                }
            }

            if total_changed_pixels > 0 {
                let total_pixels = (cmp_w as u64 * cmp_h as u64).max(1);
                let pct = (total_changed_pixels as f64 / total_pixels as f64) * 100.0;
                let bbox_str = match bbox {
                    Some((x0, y0, x1, y1)) => format!("bbox [{x0},{y0}]..[{x1},{y1}]"),
                    None => String::new(),
                };

                // Cluster 8-connected changed tiles into distinct spatial edit regions.
                let regions = cluster_changed_regions(&changed_tiles, cmp_w, cmp_h);

                changes.push(SemanticChange::new(
                    "image:pixels",
                    ChangeKind::Modified,
                    ChangeCategory::Image,
                    format!(
                        "{total_changed_pixels}/{total_pixels} pixels changed ({pct:.2}%) across {} edit region(s) ({}/{} tile(s)), {bbox_str}",
                        regions.len(),
                        changed_tiles.len(),
                        cols * rows
                    ),
                    Vec::new(),
                ));

                for (idx, reg) in regions.iter().enumerate() {
                    let rnum = idx + 1;
                    changes.push(
                        SemanticChange::new(
                            format!("region:{rnum}"),
                            ChangeKind::Modified,
                            ChangeCategory::Region,
                            format!(
                                "Edited region #{rnum} ({}): [{},{}]..[{},{}] ({} tile(s), {} px changed)",
                                reg.quadrant,
                                reg.x0,
                                reg.y0,
                                reg.x1,
                                reg.y1,
                                reg.tile_count,
                                reg.changed_pixels
                            ),
                            Vec::new(),
                        )
                        .with_section(Some(reg.quadrant.clone())),
                    );
                }

                // Emit per-tile entries (cap at 64 entries so giant full-frame edits stay concise)
                for (tx, ty, x0, y0, x1, y1, count, mean_diff) in changed_tiles.into_iter().take(64)
                {
                    changes.push(SemanticChange::new(
                        format!("tile:{tx},{ty}"),
                        ChangeKind::Modified,
                        ChangeCategory::Region,
                        format!(
                            "Tile ({tx},{ty}) [{x0}..{x1}, {y0}..{y1}]: {count} px changed (mean channel delta {mean_diff:.1})"
                        ),
                        Vec::new(),
                    ));
                }
            } else if (ow, oh) == (nw, nh) && changes.is_empty() {
                changes.push(SemanticChange::new(
                    "image:encoding",
                    ChangeKind::Modified,
                    ChangeCategory::Container,
                    format!(
                        "Pixels are visually identical; container/re-encoding changed ({} -> {} bytes)",
                        old.original_size, new.original_size
                    ),
                    Vec::new(),
                ));
            }
        } else if changes.is_empty() {
            changes.push(SemanticChange::new(
                "image:data",
                ChangeKind::Modified,
                ChangeCategory::Image,
                format!(
                    "Image bytes modified ({} -> {} bytes)",
                    old.original_size, new.original_size
                ),
                Vec::new(),
            ));
        }

        Ok(DocumentDiff {
            format: new.format.clone(),
            identical: false,
            old_size: old.original_size,
            new_size: new.original_size,
            changes,
        })
    }
}

fn segment_map(snap: &DocumentSnapshot) -> BTreeMap<String, &DocumentSegment> {
    snap.segments.iter().map(|s| (s.key.clone(), s)).collect()
}

struct EditRegion {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    tile_count: usize,
    changed_pixels: u64,
    quadrant: String,
}

type ChangedTile = (u32, u32, u32, u32, u32, u32, u64, f64);

fn cluster_changed_regions(tiles: &[ChangedTile], img_w: u32, img_h: u32) -> Vec<EditRegion> {
    let tile_map: BTreeMap<(u32, u32), &ChangedTile> =
        tiles.iter().map(|t| ((t.0, t.1), t)).collect();
    let mut visited: HashSet<(u32, u32)> = HashSet::new();
    let mut regions = Vec::new();

    for &(tx, ty, _, _, _, _, _, _) in tiles {
        if !visited.insert((tx, ty)) {
            continue;
        }
        let mut queue = VecDeque::new();
        queue.push_back((tx, ty));
        let mut rx0 = u32::MAX;
        let mut ry0 = u32::MAX;
        let mut rx1 = 0u32;
        let mut ry1 = 0u32;
        let mut tile_count = 0usize;
        let mut changed_pixels = 0u64;

        while let Some((cx, cy)) = queue.pop_front() {
            if let Some(t) = tile_map.get(&(cx, cy)) {
                rx0 = rx0.min(t.2);
                ry0 = ry0.min(t.3);
                rx1 = rx1.max(t.4);
                ry1 = ry1.max(t.5);
                tile_count += 1;
                changed_pixels += t.6;
            }
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = cx as i32 + dx;
                    let ny = cy as i32 + dy;
                    if nx >= 0 && ny >= 0 {
                        let key = (nx as u32, ny as u32);
                        if tile_map.contains_key(&key) && visited.insert(key) {
                            queue.push_back(key);
                        }
                    }
                }
            }
        }

        let center_x = (rx0 + rx1) / 2;
        let center_y = (ry0 + ry1) / 2;
        let horiz = if center_x * 3 < img_w {
            "left"
        } else if center_x * 3 > img_w * 2 {
            "right"
        } else {
            "center"
        };
        let vert = if center_y * 3 < img_h {
            "top"
        } else if center_y * 3 > img_h * 2 {
            "bottom"
        } else {
            "middle"
        };
        let quadrant = if vert == "middle" && horiz == "center" {
            "center".to_string()
        } else {
            format!("{vert}-{horiz}")
        };

        regions.push(EditRegion {
            x0: rx0,
            y0: ry0,
            x1: rx1,
            y1: ry1,
            tile_count,
            changed_pixels,
            quadrant,
        });
    }

    regions
}

fn is_metadata_segment(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("TEXT")
        || upper.contains("ITXT")
        || upper.contains("ZTXT")
        || upper.contains("EXIF")
        || upper.contains("ICCP")
        || upper.contains("XMP")
        || upper.contains("APP")
        || upper.contains("COM")
}

/// Split a PNG into `[signature, chunk0, chunk1, ...]` covering `0..data.len()`.
fn split_png_chunks(data: &[u8]) -> Option<Vec<(String, usize, usize)>> {
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if data.len() < 8 || data[..8] != PNG_SIG {
        return None;
    }

    let mut out = vec![("png:sig".to_string(), 0, 8)];
    let mut pos = 8usize;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let chunk_type = String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned();
        let end = pos.checked_add(12)?.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        let idx = counts.entry(chunk_type.clone()).or_insert(0);
        let key = format!("png:{chunk_type}:{}", *idx);
        *idx += 1;
        out.push((key, pos, end));
        pos = end;
        if chunk_type == "IEND" {
            break;
        }
    }

    if pos < data.len() {
        out.push(("png:tail".to_string(), pos, data.len()));
    }
    Some(out)
}

/// Decode an image with strict dimension and memory allocation limits (prevents pixel decompression bombs).
fn decode_image_bounded(
    bytes: &[u8],
) -> std::result::Result<image::DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024); // 128 MiB cap
    reader.limits(limits);
    reader.decode()
}

/// Split a JPEG into marker segments (`SOI`, `APPn`, `DQT`, `DHT`, `SOFn`, `SOS+scan`, `EOI`).
fn split_jpeg_segments(data: &[u8]) -> Option<Vec<(String, usize, usize)>> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut out = vec![("jpeg:SOI".to_string(), 0, 2)];
    let mut pos = 2usize;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    while pos + 1 < data.len() {
        if data[pos] != 0xFF {
            // Trailing/entropy data
            out.push(("jpeg:tail".to_string(), pos, data.len()));
            return Some(out);
        }

        // Skip fill 0xFF bytes
        let seg_start = pos;
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            out.push(("jpeg:tail".to_string(), seg_start, data.len()));
            return Some(out);
        }
        let marker = data[pos];
        pos += 1;

        if marker == 0xD9 {
            // EOI
            out.push(("jpeg:EOI".to_string(), seg_start, pos));
            if pos < data.len() {
                out.push(("jpeg:tail".to_string(), pos, data.len()));
            }
            return Some(out);
        }

        // Standalone markers without length (RST0..RST7, TEM)
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            out.push((format!("jpeg:M{marker:02X}"), seg_start, pos));
            continue;
        }

        if pos + 2 > data.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > data.len() {
            return None;
        }

        let label = match marker {
            0xE0..=0xEF => format!("APP{}", marker - 0xE0),
            0xFE => "COM".to_string(),
            0xDB => "DQT".to_string(),
            0xC4 => "DHT".to_string(),
            0xDA => "SOS".to_string(),
            0xC0..=0xCF => format!("SOF{}", marker - 0xC0),
            other => format!("M{other:02X}"),
        };

        let idx = counts.entry(label.clone()).or_insert(0);
        let key = format!("jpeg:{label}:{}", *idx);
        *idx += 1;

        let header_end = pos + seg_len;
        if marker == 0xDA {
            // SOS header followed by entropy-coded scan until EOI (0xFF 0xD9) or next non-RST marker.
            out.push((key, seg_start, header_end));
            let scan_start = header_end;
            let mut scan_pos = scan_start;
            while scan_pos + 1 < data.len() {
                if data[scan_pos] == 0xFF {
                    let next = data[scan_pos + 1];
                    if next != 0x00 && !(0xD0..=0xD7).contains(&next) && next != 0xFF {
                        break;
                    }
                    scan_pos += 2;
                    continue;
                }
                scan_pos += 1;
            }
            if scan_pos > scan_start {
                out.push((format!("jpeg:scan:{}", *idx - 1), scan_start, scan_pos));
            }
            pos = scan_pos;
        } else {
            out.push((key, seg_start, header_end));
            pos = header_end;
        }
    }

    if pos < data.len() {
        out.push(("jpeg:tail".to_string(), pos, data.len()));
    }
    Some(out)
}

/// Split a WebP RIFF container into `[RIFF header, chunk0, chunk1, ...]`.
fn split_webp_chunks(data: &[u8]) -> Option<Vec<(String, usize, usize)>> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }

    let mut out = vec![("webp:riff_header".to_string(), 0, 12)];
    let mut pos = 12usize;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    while pos + 8 <= data.len() {
        let fourcc = String::from_utf8_lossy(&data[pos..pos + 4]).trim().to_string();
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
        // RIFF chunks are padded to even byte boundaries.
        let padded = size.checked_add(size & 1)?;
        let end = pos.checked_add(8)?.checked_add(padded)?;
        if end > data.len() {
            return None;
        }
        let idx = counts.entry(fourcc.clone()).or_insert(0);
        let key = format!("webp:{fourcc}:{}", *idx);
        *idx += 1;
        out.push((key, pos, end));
        pos = end;
    }

    if pos < data.len() {
        out.push(("webp:tail".to_string(), pos, data.len()));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_splitters_reject_invalid_headers_and_detect_metadata() {
        assert!(split_png_chunks(b"not-png").is_none());
        assert!(split_jpeg_segments(b"not-jpg").is_none());
        assert!(split_webp_chunks(b"not-webp").is_none());

        assert!(is_metadata_segment("png:tEXt:0"));
        assert!(is_metadata_segment("jpeg:APP1:0"));
        assert!(is_metadata_segment("webp:EXIF:0"));
        assert!(!is_metadata_segment("png:IDAT:0"));
    }
}
