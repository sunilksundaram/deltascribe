use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

use crate::codec::{previous_segment_hints, DocumentCodec};
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

/// Codec for Portable Document Format (`.pdf`) documents.
///
/// Splits the raw PDF at exact indirect-object (`N G obj ... endobj`) and binary
/// stream (`stream ... endstream`) boundaries:
/// - **100% Bit-Exact Lossless**: concatenating segments reproduces the exact original
///   PDF bytes (preserving digital signatures, xref tables, incremental updates, etc.).
/// - **High Deduplication**: unchanged images, fonts, and page streams hash to the exact
///   same `ObjectId` across versions even when byte offsets or object numbers shift.
/// - **Semantic Diff**: compares PDF version, metadata, object/image inventory, and
///   extracted text from content streams (including `FlateDecode` streams).
pub struct PdfCodec;

impl DocumentCodec for PdfCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Pdf
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(format, DocumentFormat::Pdf)
    }

    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot> {
        let objects = scan_pdf_objects(data);
        let prev_hints = previous_segment_hints(previous);
        let mut segments = Vec::with_capacity(objects.len() * 3 + 2);
        let mut cursor = 0usize;
        let mut frame_idx = 0usize;
        let mut seen_keys: BTreeMap<String, usize> = BTreeMap::new();

        let mut push_raw = |key: String, slice: &[u8]| -> Result<()> {
            if slice.is_empty() {
                return Ok(());
            }
            // Handle duplicate object IDs in PDFs with incremental updates.
            let count = seen_keys.entry(key.clone()).or_insert(0);
            let unique_key = if *count == 0 {
                key
            } else {
                format!("{key}#{}", *count)
            };
            *count += 1;

            let hint = prev_hints.get(&unique_key).and_then(|(r, _)| *r);
            let blob_id = store.put_blob(slice, hint)?;
            segments.push(DocumentSegment {
                key: unique_key,
                raw_len: slice.len() as u64,
                encoding: SegmentEncoding::Raw { blob_id },
            });
            Ok(())
        };

        for obj in &objects {
            if obj.start > cursor {
                push_raw(format!("pdf:frame:{frame_idx}"), &data[cursor..obj.start])?;
                frame_idx += 1;
            }

            let base_key = format!("pdf:obj:{}:{}", obj.obj_num, obj.gen_num);
            if let Some((stream_start, stream_end)) = obj.stream_range {
                push_raw(format!("{base_key}:head"), &data[obj.start..stream_start])?;
                push_raw(format!("{base_key}:stream"), &data[stream_start..stream_end])?;
                push_raw(format!("{base_key}:tail"), &data[stream_end..obj.end])?;
            } else {
                push_raw(base_key, &data[obj.start..obj.end])?;
            }

            cursor = obj.end;
        }

        if cursor < data.len() {
            push_raw(format!("pdf:frame:{frame_idx}"), &data[cursor..])?;
        }

        let mut metadata = BTreeMap::new();
        if let Some(ver) = extract_pdf_version(data) {
            metadata.insert("pdf_version".into(), ver);
        }
        metadata.insert("pdf_objects".into(), objects.len().to_string());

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

        // 1. Compare PDF version
        if old.metadata.get("pdf_version") != new.metadata.get("pdf_version") {
            changes.push(SemanticChange::new(
                "pdf:header",
                ChangeKind::Modified,
                ChangeCategory::Metadata,
                format!(
                    "PDF version changed: {:?} -> {:?}",
                    old.metadata.get("pdf_version"),
                    new.metadata.get("pdf_version")
                ),
                Vec::new(),
            ));
        }

        // 2. Load logical objects (header + optional stream) for both snapshots
        let old_objs = load_pdf_logical_objects(old, store)?;
        let new_objs = load_pdf_logical_objects(new, store)?;
        let old_page_map = build_pdf_page_map(&old_objs);
        let new_page_map = build_pdf_page_map(&new_objs);

        // 3. Compare Info metadata fields across objects
        let old_meta = extract_pdf_info_metadata(&old_objs);
        let new_meta = extract_pdf_info_metadata(&new_objs);
        let all_meta_keys: BTreeSet<&String> = old_meta.keys().chain(new_meta.keys()).collect();
        for k in all_meta_keys {
            match (old_meta.get(k), new_meta.get(k)) {
                (None, Some(nv)) => changes.push(SemanticChange::new(
                    format!("metadata:{k}"),
                    ChangeKind::Added,
                    ChangeCategory::Metadata,
                    format!("PDF metadata '{k}' added: '{nv}'"),
                    Vec::new(),
                )),
                (Some(ov), None) => changes.push(SemanticChange::new(
                    format!("metadata:{k}"),
                    ChangeKind::Removed,
                    ChangeCategory::Metadata,
                    format!("PDF metadata '{k}' removed (was '{ov}')"),
                    Vec::new(),
                )),
                (Some(ov), Some(nv)) if ov != nv => changes.push(SemanticChange::new(
                    format!("metadata:{k}"),
                    ChangeKind::Modified,
                    ChangeCategory::Metadata,
                    format!("PDF metadata '{k}': '{ov}' -> '{nv}'"),
                    Vec::new(),
                )),
                _ => {}
            }
        }

        // 4. Compare objects (text streams, images, and structural objects)
        let all_keys: BTreeSet<&String> = old_objs.keys().chain(new_objs.keys()).collect();
        for key in all_keys {
            let page_num = new_page_map.get(key).or_else(|| old_page_map.get(key)).copied();
            let page_prefix = page_num
                .map(|p| format!("Page {p}: "))
                .unwrap_or_default();

            match (old_objs.get(key), new_objs.get(key)) {
                (None, Some(nobj)) => {
                    let kind_label = classify_pdf_object(&nobj.header);
                    let cat = pdf_category_for(kind_label);
                    let text = extract_object_text(nobj);
                    let hunks = if !text.is_empty() {
                        compute_text_hunks("", &text, 0)
                    } else {
                        Vec::new()
                    };
                    changes.push(
                        SemanticChange::new(
                            key.clone(),
                            ChangeKind::Added,
                            cat,
                            format!("{page_prefix}Added PDF {kind_label} ({key})"),
                            hunks,
                        )
                        .with_page(page_num),
                    );
                }
                (Some(oobj), None) => {
                    let kind_label = classify_pdf_object(&oobj.header);
                    let cat = pdf_category_for(kind_label);
                    let text = extract_object_text(oobj);
                    let hunks = if !text.is_empty() {
                        compute_text_hunks(&text, "", 0)
                    } else {
                        Vec::new()
                    };
                    changes.push(
                        SemanticChange::new(
                            key.clone(),
                            ChangeKind::Removed,
                            cat,
                            format!("{page_prefix}Removed PDF {kind_label} ({key})"),
                            hunks,
                        )
                        .with_page(page_num),
                    );
                }
                (Some(oobj), Some(nobj))
                    if oobj.header != nobj.header || oobj.stream != nobj.stream =>
                {
                    let kind_label = classify_pdf_object(&nobj.header);
                    let old_text = extract_object_text(oobj);
                    let new_text = extract_object_text(nobj);
                    if old_text != new_text && (!old_text.is_empty() || !new_text.is_empty()) {
                        let hunks = compute_text_hunks(&old_text, &new_text, 2);
                        changes.push(
                            SemanticChange::new(
                                key.clone(),
                                ChangeKind::Modified,
                                ChangeCategory::Text,
                                format!(
                                    "{page_prefix}Modified text in PDF {kind_label} ({key}, {} hunk(s))",
                                    hunks.len()
                                ),
                                hunks,
                            )
                            .with_page(page_num),
                        );
                    } else {
                        let cat = pdf_category_for(kind_label);
                        changes.push(
                            SemanticChange::new(
                                key.clone(),
                                ChangeKind::Modified,
                                cat,
                                format!("{page_prefix}Modified PDF {kind_label} ({key})"),
                                Vec::new(),
                            )
                            .with_page(page_num),
                        );
                    }
                }
                _ => {}
            }
        }

        if changes.is_empty() {
            changes.push(SemanticChange::new(
                "pdf:xref",
                ChangeKind::Modified,
                ChangeCategory::Container,
                format!(
                    "PDF container/xref metadata updated ({} -> {} bytes)",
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

#[derive(Debug, Clone)]
struct ScannedPdfObject {
    obj_num: u64,
    gen_num: u64,
    start: usize,
    end: usize,
    stream_range: Option<(usize, usize)>,
}

/// Scan raw PDF bytes for `N G obj ... endobj` spans, respecting `stream ... endstream`.
fn scan_pdf_objects(data: &[u8]) -> Vec<ScannedPdfObject> {
    let mut objects = Vec::new();
    let mut i = 0usize;
    let len = data.len();

    while i < len {
        // Must be at start of file or preceded by PDF whitespace/delimiter.
        if (i == 0 || is_pdf_delim_or_ws(data[i - 1]))
            && let Some((obj_num, gen_num, after_obj_kw)) = parse_obj_header(data, i)
                && let Some((end_pos, stream_range)) = find_endobj(data, after_obj_kw) {
                    objects.push(ScannedPdfObject {
                        obj_num,
                        gen_num,
                        start: i,
                        end: end_pos,
                        stream_range,
                    });
                    i = end_pos;
                    continue;
                }
        i += 1;
    }

    objects
}

#[inline]
fn is_pdf_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00)
}

#[inline]
fn is_pdf_delim_or_ws(b: u8) -> bool {
    is_pdf_ws(b) || matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

/// Match `<digits> <ws>+ <digits> <ws>+ "obj" <delim_or_ws>` at `pos`.
fn parse_obj_header(data: &[u8], pos: usize) -> Option<(u64, u64, usize)> {
    let len = data.len();
    let mut p = pos;

    // Parse obj_num
    let n1_start = p;
    while p < len && data[p].is_ascii_digit() {
        p += 1;
    }
    if p == n1_start || p - n1_start > 10 {
        return None;
    }
    let obj_num: u64 = std::str::from_utf8(&data[n1_start..p]).ok()?.parse().ok()?;

    // Whitespace
    let ws1 = p;
    while p < len && is_pdf_ws(data[p]) {
        p += 1;
    }
    if p == ws1 {
        return None;
    }

    // Parse gen_num
    let n2_start = p;
    while p < len && data[p].is_ascii_digit() {
        p += 1;
    }
    if p == n2_start || p - n2_start > 6 {
        return None;
    }
    let gen_num: u64 = std::str::from_utf8(&data[n2_start..p]).ok()?.parse().ok()?;

    // Whitespace
    let ws2 = p;
    while p < len && is_pdf_ws(data[p]) {
        p += 1;
    }
    if p == ws2 {
        return None;
    }

    // Literal "obj" followed by whitespace or delimiter
    if p + 3 <= len && &data[p..p + 3] == b"obj" {
        let after = p + 3;
        if after == len || is_pdf_delim_or_ws(data[after]) {
            return Some((obj_num, gen_num, after));
        }
    }
    None
}

/// Starting right after `obj`, find the matching `endobj` and optional `(stream_start, stream_end)`.
fn find_endobj(data: &[u8], start: usize) -> Option<(usize, Option<(usize, usize)>)> {
    let len = data.len();
    let mut p = start;
    let mut stream_range = None;

    while p < len {
        // Check for "stream" keyword followed by \r\n or \n
        if stream_range.is_none()
            && p + 6 <= len
            && &data[p..p + 6] == b"stream"
            && (p == start || is_pdf_delim_or_ws(data[p - 1]))
        {
            let after_kw = p + 6;
            let stream_start = if after_kw + 1 < len && &data[after_kw..after_kw + 2] == b"\r\n" {
                Some(after_kw + 2)
            } else if after_kw < len && data[after_kw] == b'\n' {
                Some(after_kw + 1)
            } else {
                None
            };

            if let Some(s_start) = stream_start {
                {
                    let es_pos = find_bytes(data, s_start, b"endstream")?;
                    stream_range = Some((s_start, es_pos));
                    p = es_pos + 9;
                    continue;
                }
            }
        }

        // Check for "endobj" keyword
        if p + 6 <= len
            && &data[p..p + 6] == b"endobj"
            && (p == start || is_pdf_delim_or_ws(data[p - 1]))
            && (p + 6 == len || is_pdf_delim_or_ws(data[p + 6]))
        {
            return Some((p + 6, stream_range));
        }

        p += 1;
    }

    None
}

fn find_bytes(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

fn extract_pdf_version(data: &[u8]) -> Option<String> {
    let head = &data[..data.len().min(32)];
    let s = String::from_utf8_lossy(head);
    let line = s.lines().next()?;
    let ver = line.strip_prefix("%PDF-")?;
    Some(ver.trim().to_string())
}

#[derive(Default)]
struct LogicalPdfObject {
    header: Vec<u8>,
    stream: Option<Vec<u8>>,
}

fn load_pdf_logical_objects(
    snapshot: &DocumentSnapshot,
    store: &ObjectStore,
) -> Result<BTreeMap<String, LogicalPdfObject>> {
    let mut map: BTreeMap<String, LogicalPdfObject> = BTreeMap::new();
    for seg in &snapshot.segments {
        if !seg.key.starts_with("pdf:obj:") {
            continue;
        }
        let SegmentEncoding::Raw { blob_id } = seg.encoding else {
            continue;
        };
        let bytes = store.get_blob(blob_id)?;
        if let Some(base) = seg.key.strip_suffix(":head") {
            map.entry(base.to_string()).or_default().header = bytes;
        } else if let Some(base) = seg.key.strip_suffix(":stream") {
            map.entry(base.to_string()).or_default().stream = Some(bytes);
        } else if seg.key.ends_with(":tail") {
            // Structural closing marker only
        } else {
            map.entry(seg.key.clone()).or_default().header = bytes;
        }
    }
    Ok(map)
}

fn classify_pdf_object(header: &[u8]) -> &'static str {
    let s = String::from_utf8_lossy(header);
    if s.contains("/Subtype /Image") || s.contains("/Subtype/Image") {
        "image"
    } else if s.contains("/Type /Page") && !s.contains("/Type /Pages") {
        "page"
    } else if s.contains("/Type /Font") || s.contains("/Type/Font") {
        "font"
    } else if s.contains("/Type /Annot") || s.contains("/Type/Annot") {
        "annotation"
    } else if s.contains("stream") {
        "content stream"
    } else {
        "object"
    }
}

fn pdf_category_for(kind_label: &str) -> ChangeCategory {
    match kind_label {
        "image" => ChangeCategory::Image,
        "page" => ChangeCategory::Page,
        "content stream" => ChangeCategory::Text,
        _ => ChangeCategory::Container,
    }
}

/// Map PDF object keys (e.g. `"pdf:obj:5:0"`) to their 1-based page numbers by inspecting
/// `/Type /Pages` `/Kids [...]` and each `/Type /Page`'s `/Contents` / `/XObject` references.
fn build_pdf_page_map(objs: &BTreeMap<String, LogicalPdfObject>) -> BTreeMap<String, usize> {
    let mut page_order: Vec<String> = Vec::new();

    // 1. Try `/Type /Pages` `/Kids [...]` order first
    for obj in objs.values() {
        let h = String::from_utf8_lossy(&obj.header);
        if (h.contains("/Type /Pages") || h.contains("/Type/Pages"))
            && let Some(kids_idx) = h.find("/Kids")
            && let Some(lb) = h[kids_idx..].find('[')
            && let Some(rb) = h[kids_idx + lb..].find(']')
        {
            let inside = &h[kids_idx + lb + 1..kids_idx + lb + rb];
            for (n, g) in parse_pdf_obj_refs(inside) {
                let key = format!("pdf:obj:{n}:{g}");
                if !page_order.contains(&key) {
                    page_order.push(key);
                }
            }
        }
    }

    // 2. Fallback: any `/Type /Page` objects in key order
    if page_order.is_empty() {
        for (key, obj) in objs {
            if classify_pdf_object(&obj.header) == "page" {
                page_order.push(key.clone());
            }
        }
    }

    let mut map = BTreeMap::new();
    for (idx, page_key) in page_order.iter().enumerate() {
        let page_num = idx + 1;
        map.insert(page_key.clone(), page_num);
        if let Some(page_obj) = objs.get(page_key) {
            let h = String::from_utf8_lossy(&page_obj.header);
            // Map `/Contents` references
            if let Some(c_idx) = h.find("/Contents") {
                let slice = safe_utf8_slice(&h, c_idx + 9, 256);
                let end = slice.find('/').unwrap_or(slice.len());
                for (n, g) in parse_pdf_obj_refs(&slice[..end]) {
                    map.insert(format!("pdf:obj:{n}:{g}"), page_num);
                }
            }
            // Map `/XObject` image references on this page
            if let Some(x_idx) = h.find("/XObject") {
                let slice = safe_utf8_slice(&h, x_idx + 8, 512);
                let end = slice.find(">>").unwrap_or(slice.len());
                for (n, g) in parse_pdf_obj_refs(&slice[..end]) {
                    map.insert(format!("pdf:obj:{n}:{g}"), page_num);
                }
            }
        }
    }
    map
}

fn safe_utf8_slice(s: &str, start: usize, max_bytes: usize) -> &str {
    if start >= s.len() || !s.is_char_boundary(start) {
        return "";
    }
    let mut end = s.len().min(start.saturating_add(max_bytes));
    while end > start && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[start..end]
}

fn parse_pdf_obj_refs(s: &str) -> Vec<(u64, u64)> {
    let tokens: Vec<&str> = s
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '[' | ']' | '<' | '>'))
        .filter(|t| !t.is_empty())
        .collect();
    let mut refs = Vec::new();
    let mut i = 0;
    while i + 2 < tokens.len() {
        if tokens[i + 2] == "R"
            && let (Ok(n), Ok(g)) = (tokens[i].parse::<u64>(), tokens[i + 1].parse::<u64>())
        {
            refs.push((n, g));
            i += 3;
            continue;
        }
        i += 1;
    }
    refs
}

fn extract_pdf_info_metadata(objs: &BTreeMap<String, LogicalPdfObject>) -> BTreeMap<String, String> {
    let mut meta = BTreeMap::new();
    let keys = ["Title", "Author", "Subject", "Creator", "Producer", "Keywords"];
    for obj in objs.values() {
        let text = String::from_utf8_lossy(&obj.header);
        for key in keys {
            let needle = format!("/{key}");
            if let Some(idx) = text.find(&needle) {
                let rest = text[idx + needle.len()..].trim_start();
                if let Some(val) = parse_pdf_literal_string(rest) {
                    meta.insert(key.to_string(), val);
                }
            }
        }
    }
    meta
}

fn parse_pdf_literal_string(s: &str) -> Option<String> {
    let mut chars = s.chars();
    if chars.next()? != '(' {
        return None;
    }
    let mut out = String::new();
    let mut depth = 1usize;
    let mut escaped = false;
    for ch in chars {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '(' {
            depth += 1;
            out.push(ch);
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(out);
            }
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    None
}

/// Extract readable text from a PDF content stream (decompressing `FlateDecode` if needed).
fn extract_object_text(obj: &LogicalPdfObject) -> String {
    let Some(raw_stream) = &obj.stream else {
        return String::new();
    };
    let header_str = String::from_utf8_lossy(&obj.header);
    // Skip binary images/fonts
    if header_str.contains("/Image") || header_str.contains("/FontFile") {
        return String::new();
    }

    let decoded_owned;
    let stream_bytes: &[u8] = if header_str.contains("FlateDecode") {
        // Trim trailing \r\n before endstream if present; cap decompressed stream at 64 MiB (bomb guard).
        const MAX_PDF_STREAM_BYTES: u64 = 64 * 1024 * 1024;
        let trimmed = trim_stream_trailing_eol(raw_stream);
        let zlib = ZlibDecoder::new(trimmed);
        let mut buf = Vec::new();
        if zlib
            .take(MAX_PDF_STREAM_BYTES + 1)
            .read_to_end(&mut buf)
            .is_ok()
            && (buf.len() as u64) <= MAX_PDF_STREAM_BYTES
        {
            decoded_owned = buf;
            &decoded_owned
        } else {
            let raw_dec = DeflateDecoder::new(trimmed);
            buf.clear();
            if raw_dec
                .take(MAX_PDF_STREAM_BYTES + 1)
                .read_to_end(&mut buf)
                .is_ok()
                && (buf.len() as u64) <= MAX_PDF_STREAM_BYTES
            {
                decoded_owned = buf;
                &decoded_owned
            } else {
                raw_stream
            }
        }
    } else {
        raw_stream
    };

    extract_text_operators(stream_bytes)
}

fn trim_stream_trailing_eol(s: &[u8]) -> &[u8] {
    if s.ends_with(b"\r\n") {
        &s[..s.len() - 2]
    } else if s.ends_with(b"\n") || s.ends_with(b"\r") {
        &s[..s.len() - 1]
    } else {
        s
    }
}

/// Extract strings from PDF text-showing operators (`Tj`, `TJ`, `'`, `"`).
fn extract_text_operators(stream: &[u8]) -> String {
    let text = String::from_utf8_lossy(stream);
    let mut lines = Vec::new();
    let mut current_line = String::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'(' {
            if let Some((s, next_i)) = read_pdf_paren_str(&text, i) {
                // Check if followed shortly by Tj, TJ, ', or "
                let lookahead = safe_utf8_slice(&text, next_i, 16).trim_start();
                if lookahead.starts_with("Tj")
                    || lookahead.starts_with('\'')
                    || lookahead.starts_with('"')
                {
                    if !current_line.is_empty() {
                        current_line.push(' ');
                    }
                    current_line.push_str(&s);
                    if lookahead.starts_with("Tj") {
                        lines.push(std::mem::take(&mut current_line));
                    }
                }
                i = next_i;
                continue;
            }
        } else if bytes[i] == b'[' {
            // Check for TJ array: [(Hello) -20 (World)] TJ
            if let Some(close_rel) = text[i..].find(']') {
                let close = i + close_rel;
                let lookahead = safe_utf8_slice(&text, close + 1, 16).trim_start();
                if lookahead.starts_with("TJ") {
                    let inner = &text[i + 1..close];
                    let mut j = 0;
                    let mut combined = String::new();
                    while j < inner.len() {
                        if inner.as_bytes()[j] == b'('
                            && let Some((s, nj)) = read_pdf_paren_str(inner, j) {
                                combined.push_str(&s);
                                j = nj;
                                continue;
                            }
                        j += 1;
                    }
                    if !combined.is_empty() {
                        lines.push(combined);
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        i += 1;
    }

    if !current_line.is_empty() {
        lines.push(current_line);
    }

    lines.join("\n")
}

fn read_pdf_paren_str(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'(') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(other as char),
            }
            i += 2;
            continue;
        }
        if b == b'(' {
            depth += 1;
            out.push('(');
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some((out, i + 1));
            }
            out.push(')');
        } else {
            out.push(b as char);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_helpers_parse_version_strings_and_tj_arrays() {
        assert_eq!(extract_pdf_version(b"%PDF-1.7\n"), Some("1.7".into()));
        assert_eq!(extract_pdf_version(b"not-a-pdf"), None);

        assert_eq!(
            parse_pdf_literal_string(r"(Hello \(World\)\nLine2) rest"),
            Some("Hello (World)\nLine2".into())
        );
        assert_eq!(classify_pdf_object(b"<< /Subtype /Image >>"), "image");
        assert_eq!(classify_pdf_object(b"<< /Type /Font >>"), "font");
        assert_eq!(classify_pdf_object(b"<< /Type /Page >>"), "page");
        assert_eq!(classify_pdf_object(b"<< /Type /Annot >>"), "annotation");

        let stream = b"BT [(Hello ) -20 (PDF)] TJ (World) Tj ET";
        let extracted = extract_text_operators(stream);
        assert!(extracted.contains("Hello PDF"));
        assert!(extracted.contains("World"));
    }
}
